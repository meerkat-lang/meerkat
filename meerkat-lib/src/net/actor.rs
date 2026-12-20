use super::{messages::*, protocol::*, stream, types::*};
use futures::StreamExt;
use futures::{AsyncReadExt, AsyncWriteExt};
use kameo::Actor;
use libp2p::core::multiaddr::Protocol;
use libp2p::core::transport::ListenerId;
use libp2p::Stream;
use libp2p::{Multiaddr, PeerId};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot::Sender;
use tokio::sync::{mpsc, oneshot};

/// The connection timeout for idle swarm connections
#[cfg(not(target_arch = "wasm32"))]
const IDLE_CONNECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The maximum duration to wait for a relay reservation response
const RELAY_RESERVATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(libp2p::swarm::NetworkBehaviour)]
struct MeerkatBehaviour {
    stream: stream::Behaviour,
    relay: libp2p::relay::Behaviour,
    relay_client: libp2p::relay::client::Behaviour,
    identify: libp2p::identify::Behaviour,
}

/// State of a pending relay reservation attempt
enum PendingRelayState {
    /// Actively dialing the relay server before calling `swarm.listen_on`
    Dialing(Address, Sender<Result<Address, String>>),
    /// Dial completed and currently listening on the circuit relay address
    Listening(Address, Sender<Result<Address, String>>, ListenerId),
}

// Command payloads intentionally carry a full MeerkatMessage; boxing buys
// nothing for these short-lived channel messages.
#[allow(clippy::large_enum_variant)]
enum SwarmCommand {
    Send {
        id: MessageId,
        addr: Address,
        msg: MeerkatMessage,
    },
    Listen {
        addr: Address,
        reply_tx: Sender<Result<Address, String>>,
    },
    ListenViaRelay {
        relay_addr: Address,
        reply_tx: Sender<Result<Address, String>>,
    },
}

// Streams belong to the swarm loop: shutdown drops even a stalled stream,
// and no detached reader or writer can keep the listener/event channel alive.
#[cfg(not(target_arch = "wasm32"))]
type Streams = futures::stream::FuturesUnordered<futures::future::BoxFuture<'static, ()>>;
#[cfg(target_arch = "wasm32")]
type Streams = futures::stream::FuturesUnordered<futures::future::LocalBoxFuture<'static, ()>>;

#[derive(Actor)]
pub struct NetworkActor {
    next_message_id: AtomicU64,
    local_peer_id: PeerId,
    local_addrs: Vec<Address>,
    node_type: NodeType,
    command_tx: mpsc::UnboundedSender<SwarmCommand>,
    pub event_rx: mpsc::UnboundedReceiver<NetworkEvent>,
    /// Events a previous consumer received but did not handle, handed to the
    /// next one ahead of `event_rx`, in order
    requeued: VecDeque<NetworkEvent>,
}

#[cfg(not(target_arch = "wasm32"))]
async fn build_swarm(
    identity: Option<libp2p::identity::Keypair>,
) -> anyhow::Result<(libp2p::Swarm<MeerkatBehaviour>, PeerId)> {
    use libp2p::identify;

    // #151: use a caller-provided keypair when present (stable Peer ID across
    // restarts); otherwise fall back to a fresh random identity.
    let builder = match identity {
        Some(keypair) => libp2p::SwarmBuilder::with_existing_identity(keypair),
        None => libp2p::SwarmBuilder::with_new_identity(),
    };
    let swarm = builder
        .with_tokio()
        .with_tcp(
            libp2p::tcp::Config::default(),
            libp2p::noise::Config::new,
            libp2p::yamux::Config::default,
        )?
        .with_websocket(libp2p::noise::Config::new, libp2p::yamux::Config::default)
        .await?
        .with_relay_client(libp2p::noise::Config::new, libp2p::yamux::Config::default)?
        .with_behaviour(|keypair, relay_client| {
            let relay_config = libp2p::relay::Config {
                max_reservations: 1000,
                max_circuits: 1000,
                max_circuits_per_peer: 100,
                ..Default::default()
            };

            Ok(MeerkatBehaviour {
                stream: stream::Behaviour::new(),
                relay: libp2p::relay::Behaviour::new(keypair.public().to_peer_id(), relay_config),
                relay_client,
                identify: identify::Behaviour::new(identify::Config::new(
                    "/meerkat/1.0.0".to_string(),
                    keypair.public(),
                )),
            })
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(IDLE_CONNECTION_TIMEOUT))
        .build();

    let peer_id = *swarm.local_peer_id();
    Ok((swarm, peer_id))
}

#[cfg(target_arch = "wasm32")]
async fn build_swarm(
    identity_keypair: Option<libp2p::identity::Keypair>,
) -> anyhow::Result<(libp2p::Swarm<MeerkatBehaviour>, PeerId)> {
    use libp2p::{core::upgrade, identity, Transport};

    // #151: browser clients are ephemeral; a persistent identity is a server
    // concern. If one is provided here it is a likely misuse (e.g. the server
    // path being wired into a wasm build), so warn to the JS console but keep
    // going with a fresh ephemeral identity rather than failing.
    if identity_keypair.is_some() {
        web_sys::console::warn_1(&wasm_bindgen::JsValue::from_str(
            "meerkat: a persistent identity was provided to a browser (wasm) \
             client, which always uses an ephemeral identity; the keypair is \
             ignored.",
        ));
    }

    let id_keys = identity::Keypair::generate_ed25519();
    let local_peer_id = PeerId::from(id_keys.public());

    let (relay_transport, relay_client) = libp2p::relay::client::new(local_peer_id);

    let transport = libp2p::websocket_websys::Transport::default()
        .or_transport(relay_transport)
        .upgrade(upgrade::Version::V1)
        .authenticate(libp2p::noise::Config::new(&id_keys)?)
        .multiplex(libp2p::yamux::Config::default())
        .boxed();

    let relay_config = libp2p::relay::Config {
        max_reservations: 1000,
        max_circuits: 1000,
        max_circuits_per_peer: 100,
        ..Default::default()
    };

    let behaviour = MeerkatBehaviour {
        stream: stream::Behaviour::new(),
        relay: libp2p::relay::Behaviour::new(local_peer_id, relay_config),
        relay_client,
        identify: libp2p::identify::Behaviour::new(libp2p::identify::Config::new(
            "/meerkat/1.0.0".to_string(),
            id_keys.public(),
        )),
    };

    let swarm = libp2p::Swarm::new(
        transport,
        behaviour,
        local_peer_id,
        libp2p::swarm::Config::with_wasm_executor(),
    );

    Ok((swarm, local_peer_id))
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_event_loop(fut: impl std::future::Future<Output = ()> + Send + 'static) {
    tokio::spawn(fut);
}

#[cfg(target_arch = "wasm32")]
fn spawn_event_loop(fut: impl std::future::Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(fut);
}

/// Report a TCP listen address whose port another socket already holds
///
/// libp2p binds every TCP listener with `SO_REUSEPORT`, so listening on a port
/// a stale node still holds succeeds without error. The kernel then splits
/// incoming connections between the two, and because libp2p also dials out
/// from its own listen port, a given peer reaches the same one every time:
/// either always this node or always the stale one, which fails the handshake
/// on its peer id (#204). Binding a socket first with libp2p's listener options
/// except `SO_REUSEPORT` turns that into an error at startup.
///
/// This only asks the OS whether the port is free; it carries no traffic, and
/// every connection still goes through libp2p, which offers no way to listen
/// without `SO_REUSEPORT`.
///
/// One window remains: the probe socket is closed before libp2p binds, so two
/// nodes starting on the same port at the same moment can both pass. It can't
/// be closed here. libp2p-tcp always listens with `SO_REUSEPORT`, and keeping
/// the probe open would make libp2p's own bind fail. Ports chosen by the OS
/// remove the collision instead (#233).
///
/// Port 0 asks for any free port and cannot conflict, and an address that is
/// not plain TCP over IP is left for libp2p to judge.
#[cfg(not(target_arch = "wasm32"))]
fn port_in_use(addr: &Address) -> Option<String> {
    let multiaddr = addr.0.parse::<Multiaddr>().ok()?;
    let mut protocols = multiaddr.iter();
    let ip: std::net::IpAddr = match protocols.next()? {
        Protocol::Ip4(ip) => ip.into(),
        Protocol::Ip6(ip) => ip.into(),
        _ => return None,
    };
    let port = match protocols.next()? {
        Protocol::Tcp(port) if port != 0 => port,
        _ => return None,
    };
    let socket_addr = std::net::SocketAddr::new(ip, port);
    let probe = || -> std::io::Result<()> {
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(socket_addr),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        // As libp2p does: an IPv6 listener is IPv6-only, so it can share a
        // port with an IPv4 one. A dual-stack probe would report that as a
        // conflict
        if socket_addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        // So that old connections on the port in TIME_WAIT don't count. Not
        // on Windows, where SO_REUSEADDR would let the probe bind over an
        // active listener too
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        socket.bind(&socket_addr.into())?;
        socket.listen(1)
    };
    match probe() {
        Ok(()) => None,
        Err(e) => Some(format!(
            "cannot listen on {}: {} (is another node still running on this port?)",
            addr.0, e
        )),
    }
}

#[cfg(target_arch = "wasm32")]
fn port_in_use(_addr: &Address) -> Option<String> {
    None
}

impl NetworkActor {
    pub async fn new(node_type: NodeType) -> anyhow::Result<Self> {
        Self::new_with_identity(node_type, None).await
    }

    // #151: like `new`, but uses a caller-provided keypair when present so the
    // node keeps a stable Peer ID across restarts. A `None` identity yields a
    // fresh random one, matching `new`.
    pub async fn new_with_identity(
        node_type: NodeType,
        identity: Option<libp2p::identity::Keypair>,
    ) -> anyhow::Result<Self> {
        let (swarm, local_peer_id) = build_swarm(identity).await?;

        let (command_tx, command_rx) = mpsc::unbounded_channel::<SwarmCommand>();
        let (event_tx, event_rx) = mpsc::unbounded_channel::<NetworkEvent>();

        spawn_event_loop(Self::event_loop(swarm, command_rx, event_tx));

        Ok(Self::from_channels(
            node_type,
            local_peer_id,
            command_tx,
            event_rx,
        ))
    }

    /// An actor that sends commands to, and receives events from, an event
    /// loop through the given channels
    fn from_channels(
        node_type: NodeType,
        local_peer_id: PeerId,
        command_tx: mpsc::UnboundedSender<SwarmCommand>,
        event_rx: mpsc::UnboundedReceiver<NetworkEvent>,
    ) -> Self {
        Self {
            next_message_id: AtomicU64::new(1),
            local_peer_id,
            local_addrs: Vec::new(),
            node_type,
            command_tx,
            event_rx,
            requeued: VecDeque::new(),
        }
    }

    /// Transfer reception to the library runtime, including events returned by
    /// bootstrap. The actor's receive methods are closed after this handoff.
    /// Dropping the receiver must not discard queued sends: the swarm lives
    /// until the actor is dropped and its sends have finished, and the
    /// receiver then reports the network closed.
    pub(crate) fn take_events(
        &mut self,
    ) -> (
        VecDeque<NetworkEvent>,
        mpsc::UnboundedReceiver<NetworkEvent>,
    ) {
        let (_, closed) = mpsc::unbounded_channel();
        (
            std::mem::take(&mut self.requeued),
            std::mem::replace(&mut self.event_rx, closed),
        )
    }

    pub fn local_peer_id(&self) -> String {
        self.local_peer_id.to_string()
    }

    /// Hand `events` back, to be received again in order, ahead of anything
    /// still queued: how a consumer such as bootstrap import resolution
    /// passes the next one what it received but does not handle
    pub fn requeue(&mut self, events: impl IntoIterator<Item = NetworkEvent>) {
        let events: Vec<_> = events.into_iter().collect();
        for event in events.into_iter().rev() {
            self.requeued.push_front(event);
        }
    }

    /// The next event, waiting for one; `None` once the network has shut
    /// down. Safe to cancel: an event is only ever taken when returned
    pub async fn recv_event(&mut self) -> Option<NetworkEvent> {
        match self.requeued.pop_front() {
            Some(event) => Some(event),
            None => self.event_rx.recv().await,
        }
    }

    /// Enqueue `msg` for delivery to `addr` without awaiting transport I/O.
    pub fn send_message(&self, addr: Address, msg: MeerkatMessage) -> Result<MessageId, String> {
        let msg_id = MessageId(self.next_message_id.fetch_add(1, Ordering::SeqCst));
        let local_addr = self.translate_address(&addr).map_err(|e| e.to_string())?;
        self.command_tx
            .send(SwarmCommand::Send {
                id: msg_id,
                addr: local_addr,
                msg,
            })
            .map_err(|_| "Event loop dropped".to_string())?;
        Ok(msg_id)
    }

    /// Return the local listen addresses recorded by this actor.
    pub fn local_addresses(&self) -> &[Address] {
        &self.local_addrs
    }

    pub async fn handle_command(&mut self, cmd: NetworkCommand) -> NetworkReply {
        match cmd {
            NetworkCommand::SendMessage { addr, msg } => match self.send_message(addr, msg) {
                Ok(msg_id) => NetworkReply::MessageSent { msg_id },
                Err(e) => NetworkReply::Failure(e),
            },
            NetworkCommand::Listen { addr } => {
                if let Some(error) = port_in_use(&addr) {
                    return NetworkReply::Failure(error);
                }
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let _ = self
                    .command_tx
                    .send(SwarmCommand::Listen { addr, reply_tx });
                match reply_rx.await {
                    Ok(Ok(actual_addr)) => {
                        self.local_addrs.push(actual_addr.clone());
                        NetworkReply::ListenSuccess { addr: actual_addr }
                    }
                    Ok(Err(e)) => NetworkReply::Failure(e),
                    Err(_) => NetworkReply::Failure("Event loop dropped".to_string()),
                }
            }
            NetworkCommand::GetLocalAddresses => NetworkReply::LocalAddresses {
                addrs: self.local_addresses().to_vec(),
            },
            NetworkCommand::ListenViaRelay { relay_addr } => {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let _ = self.command_tx.send(SwarmCommand::ListenViaRelay {
                    relay_addr,
                    reply_tx,
                });
                match tokio::time::timeout(RELAY_RESERVATION_TIMEOUT, reply_rx).await {
                    Ok(Ok(Ok(addr))) => {
                        self.local_addrs.push(addr.clone());
                        NetworkReply::ListenSuccess { addr }
                    }
                    Ok(Ok(Err(e))) => NetworkReply::Failure(e),
                    Ok(Err(_)) => NetworkReply::Failure("Event loop dropped".to_string()),
                    Err(_) => {
                        NetworkReply::Failure("Timeout waiting for relay reservation".to_string())
                    }
                }
            }
        }
    }

    fn translate_address(&self, canonical: &Address) -> anyhow::Result<Address> {
        match &self.node_type {
            NodeType::Server => Ok(canonical.clone()),
            NodeType::BrowserClient { relay_server } => {
                // Check if address already goes through OUR relay
                if canonical.0.starts_with(&relay_server.0) && canonical.0.contains("/p2p-circuit")
                {
                    // Already using our relay, no translation needed
                    Ok(canonical.clone())
                } else if canonical.0.starts_with("/ip4/") || canonical.0.starts_with("/ip6/") {
                    // Regular IP address or circuit through different relay, add our relay hop
                    Ok(Address::new(format!(
                        "{}/p2p-circuit/{}",
                        relay_server.0, canonical.0
                    )))
                } else {
                    Ok(canonical.clone())
                }
            }
        }
    }

    pub fn translate_address_pub(&self, canonical: &Address) -> Address {
        self.translate_address(canonical).unwrap()
    }
}

impl NetworkActor {
    async fn event_loop(
        mut swarm: libp2p::Swarm<MeerkatBehaviour>,
        mut command_rx: mpsc::UnboundedReceiver<SwarmCommand>,
        event_tx: mpsc::UnboundedSender<NetworkEvent>,
    ) {
        let mut pending_sends: HashMap<PeerId, Vec<(MessageId, MeerkatMessage)>> = HashMap::new();
        let mut pending_listen: Option<(ListenerId, Sender<Result<Address, String>>)> = None;
        let mut pending_relay: Option<PendingRelayState> = None;
        let mut streams = Streams::new();
        let mut closing = None;
        use crate::runtime::manager::{sleep_until, TimerInstant};

        loop {
            if closing.is_some_and(|at| TimerInstant::now() >= at) {
                return;
            }
            if closing.is_some() && pending_sends.is_empty() && streams.is_empty() {
                let peers: Vec<_> = swarm.connected_peers().copied().collect();
                if peers.is_empty() {
                    return;
                }
                // Stream close queues transport output. Gracefully close the
                // connections and keep polling until their buffers are flushed.
                for peer in peers {
                    let _ = swarm.disconnect_peer_id(peer);
                }
            }
            tokio::select! {
                cmd = command_rx.recv(), if closing.is_none() => {
                    let Some(cmd) = cmd else {
                        closing = Some(TimerInstant::now() + crate::runtime::limits::REPLY_TIMEOUT);
                        continue;
                    };
                    match cmd {
                        SwarmCommand::Send { id, addr, msg } => {
                            Self::do_send(
                                &mut swarm,
                                &mut pending_sends,
                                &event_tx,
                                &mut streams,
                                id,
                                addr,
                                msg,
                            );
                        }
                        SwarmCommand::Listen { addr, reply_tx } => {
                            match addr.0.parse::<Multiaddr>() {
                                Ok(multiaddr) => {
                                    match swarm.listen_on(multiaddr) {
                                        Ok(listener_id) => {
                                            pending_listen = Some((listener_id, reply_tx));
                                        }
                                        Err(e) => {
                                            let _ = reply_tx.send(Err(format!("{:?}", e)));
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = reply_tx.send(Err(format!("Invalid address: {}", e)));
                                }
                            }
                        }
                        SwarmCommand::ListenViaRelay { relay_addr, reply_tx } => {
                            //println!("ListenViaRelay command received for relay: {}", relay_addr.0);
                            match relay_addr.0.parse::<Multiaddr>() {
                                Ok(relay_multiaddr) => {
                                    if let Some(relay_peer) = Self::extract_peer_id(&relay_multiaddr) {
                                        if swarm.is_connected(&relay_peer) {
                                            // Already connected listen via relay immediately
                                            let circuit_listen_addr = relay_multiaddr.with(Protocol::P2pCircuit);
                                            match swarm.listen_on(circuit_listen_addr) {
                                                Ok(listener_id) => {
                                                    pending_relay = Some(PendingRelayState::Listening(
                                                        relay_addr,
                                                        reply_tx,
                                                        listener_id,
                                                    ));
                                                }
                                                Err(e) => {
                                                    let _ = reply_tx.send(Err(format!("Failed to listen on relay: {:?}", e)));
                                                }
                                            }
                                        } else {
                                            // Not connected: dial the relay using a fresh ephemeral port
                                            // rather than `libp2p-tcp`'s default `PortUse::Reuse`, which
                                            // binds outbound sockets to `0.0.0.0:<listen_port>` and can
                                            // fail with `EADDRINUSE` on `TIME_WAIT` collisions.
                                            let dial_opts = libp2p::swarm::dial_opts::DialOpts::unknown_peer_id()
                                                .address(relay_multiaddr.clone())
                                                .allocate_new_port()
                                                .build();
                                            if let Err(e) = swarm.dial(dial_opts) {
                                                let _ = reply_tx.send(Err(format!("Failed to dial relay: {:?}", e)));
                                            } else {
                                                pending_relay = Some(PendingRelayState::Dialing(
                                                    relay_addr,
                                                    reply_tx,
                                                ));
                                            }
                                        }
                                    } else {
                                        let _ = reply_tx.send(Err("No peer ID in relay address".to_string()));
                                    }
                                }
                                Err(e) => {
                                    let _ = reply_tx.send(Err(format!("Invalid relay address: {}", e)));
                                }
                            }
                        }
                    }
                }

                event = swarm.next() => {
                    if let Some(event) = event {
                        Self::handle_swarm_event(
                            event,
                            &mut swarm,
                            &mut pending_sends,
                            &event_tx,
                            &mut streams,
                            &mut pending_listen,
                            &mut pending_relay,
                            closing.is_some(),
                        );
                    }
                }

                Some(()) = streams.next(), if !streams.is_empty() => {},
                () = async {
                    match closing {
                        Some(at) => sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => return,
            }
        }
    }

    /// Write concurrently with swarm dispatch, with the stream owned by the loop.
    fn spawn_send(
        swarm: &mut libp2p::Swarm<MeerkatBehaviour>,
        peer: PeerId,
        msg_id: MessageId,
        msg: MeerkatMessage,
        event_tx: &mpsc::UnboundedSender<NetworkEvent>,
        streams: &mut Streams,
    ) {
        let stream_rx = swarm.behaviour_mut().stream.open_stream(peer);
        let event_tx = event_tx.clone();
        streams.push(Box::pin(async move {
            Self::send_to_peer(stream_rx, msg_id, msg, &event_tx).await;
        }));
    }

    fn do_send(
        swarm: &mut libp2p::Swarm<MeerkatBehaviour>,
        pending_sends: &mut HashMap<PeerId, Vec<(MessageId, MeerkatMessage)>>,
        event_tx: &mpsc::UnboundedSender<NetworkEvent>,
        streams: &mut Streams,
        msg_id: MessageId,
        addr: Address,
        msg: MeerkatMessage,
    ) {
        let multiaddr = match addr.0.parse::<Multiaddr>() {
            Ok(m) => m,
            Err(_) => {
                let mut parsed = None;
                if let Some(pos) = addr.0.rfind("/p2p/") {
                    let after_p2p = &addr.0[pos + 5..];
                    if let Some(slash_idx) = after_p2p.find('/') {
                        let trimmed = &addr.0[..pos + 5 + slash_idx];
                        if let Ok(m) = trimmed.parse::<Multiaddr>() {
                            parsed = Some(m);
                        }
                    }
                }
                match parsed {
                    Some(m) => m,
                    None => {
                        let _ = event_tx.send(NetworkEvent::SendFailed {
                            msg_id,
                            error: SendError::UnreachableAddress(addr),
                        });
                        return;
                    }
                }
            }
        };

        let peer_id = match Self::extract_peer_id(&multiaddr) {
            Some(id) => id,
            None => {
                let _ = event_tx.send(NetworkEvent::SendFailed {
                    msg_id,
                    error: SendError::ProtocolError("No peer ID in address".to_string()),
                });
                return;
            }
        };

        if swarm.is_connected(&peer_id) {
            // Poll negotiation alongside swarm dispatch; never await it inline.
            Self::spawn_send(swarm, peer_id, msg_id, msg, event_tx, streams);
        } else {
            // Track if we are already dialing this `peer_id` inside `pending_sends` to prevent duplicate dials
            let is_dialing = pending_sends.contains_key(&peer_id);
            pending_sends
                .entry(peer_id)
                .or_default()
                .push((msg_id, msg));

            if !is_dialing {
                // Call `swarm.dial` with explicit DialOpts to inject the `peer_id`.
                // If the dial fails asynchronously, this guarantees the OutgoingConnectionError
                // will include the peer_id so we can clean up `pending_sends` and emit SendFailed.
                // Request a fresh ephemeral port (`allocate_new_port`): `DialOpts` defaults to
                // `PortUse::Reuse`, which makes `libp2p-tcp` bind outbound sockets to
                // `0.0.0.0:<listen_port>` and fail with `EADDRINUSE` (without falling back)
                // whenever that port collides with a `TIME_WAIT` socket.
                let dial_opts = libp2p::swarm::dial_opts::DialOpts::peer_id(peer_id)
                    .addresses(vec![multiaddr])
                    .allocate_new_port()
                    .build();
                if let Err(e) = swarm.dial(dial_opts) {
                    let _ = event_tx.send(NetworkEvent::SendFailed {
                        msg_id,
                        error: SendError::ProtocolError(format!("Dial failed: {:?}", e)),
                    });
                    pending_sends.remove(&peer_id);
                }
            }
        }
    }

    async fn send_to_peer(
        stream_rx: oneshot::Receiver<Result<Stream, String>>,
        msg_id: MessageId,
        msg: MeerkatMessage,
        event_tx: &mpsc::UnboundedSender<NetworkEvent>,
    ) {
        let mut stream = match stream_rx.await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                let _ = event_tx.send(NetworkEvent::SendFailed {
                    msg_id,
                    error: SendError::ProtocolError(format!("Stream open: {}", e)),
                });
                return;
            }
            Err(_) => {
                let _ = event_tx.send(NetworkEvent::SendFailed {
                    msg_id,
                    error: SendError::ProtocolError("Stream open: connection closed".to_string()),
                });
                return;
            }
        };
        if let Err(e) = send_message(&mut stream, &msg).await {
            let _ = event_tx.send(NetworkEvent::SendFailed {
                msg_id,
                error: SendError::ProtocolError(format!("Send failed: {}", e)),
            });
        }
        let _ = stream.close().await;
        // The receiver closes its side once it has read the message.
        // Until then a closing swarm must keep the connection open,
        // or the message can be lost with it.
        use crate::runtime::manager::{sleep_until, TimerInstant};
        let deadline = TimerInstant::now() + crate::runtime::limits::REPLY_TIMEOUT;
        let mut byte = [0u8; 1];
        tokio::select! {
            _ = stream.read(&mut byte) => {}
            () = sleep_until(deadline) => {}
        }
    }

    async fn handle_incoming(
        peer: PeerId,
        stream: &mut Stream,
        event_tx: mpsc::UnboundedSender<NetworkEvent>,
    ) {
        match recv_message(stream).await {
            Ok(msg) => {
                let _ = event_tx.send(NetworkEvent::MessageReceived {
                    peer: peer.to_string(),
                    msg,
                });
            }
            Err(e) => {
                eprintln!("Failed to receive message from {}: {}", peer, e);
            }
        }
        let _ = stream.close().await;
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_swarm_event(
        event: libp2p::swarm::SwarmEvent<MeerkatBehaviourEvent>,
        swarm: &mut libp2p::Swarm<MeerkatBehaviour>,
        pending_sends: &mut HashMap<PeerId, Vec<(MessageId, MeerkatMessage)>>,
        event_tx: &mpsc::UnboundedSender<NetworkEvent>,
        streams: &mut Streams,
        pending_listen: &mut Option<(ListenerId, Sender<Result<Address, String>>)>,
        pending_relay: &mut Option<PendingRelayState>,
        closing: bool,
    ) {
        match event {
            libp2p::swarm::SwarmEvent::NewListenAddr {
                listener_id,
                address,
            } => {
                swarm.add_external_address(address.clone());
                let addr = Address(address.to_string());

                // Check if this `NewListenAddr` belongs to our `pending_relay` reservation
                let mut matched_relay = false;
                if let Some(PendingRelayState::Listening(_, _, expected_id)) = pending_relay {
                    if *expected_id == listener_id {
                        matched_relay = true;
                    }
                }

                // If matched resolve the `pending_relay` oneshot channel and clear the state
                if matched_relay {
                    if let Some(PendingRelayState::Listening(_, reply_tx, _)) = pending_relay.take()
                    {
                        let _ = reply_tx.send(Ok(addr));
                        return;
                    }
                }

                // Check if this address belongs to a `pending_listen` attempt
                let mut matched_listen = false;
                if let Some((expected_id, _)) = pending_listen {
                    if *expected_id == listener_id {
                        matched_listen = true;
                    }
                }

                // If matched resolve the `pending_listen` oneshot channel
                if matched_listen {
                    if let Some((_, tx)) = pending_listen.take() {
                        let _ = tx.send(Ok(addr));
                    }
                }
            }
            libp2p::swarm::SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                let _ = event_tx.send(NetworkEvent::PeerConnected {
                    peer: peer_id.to_string(),
                });

                // Check if we were actively dialing the relay server and the dial completed
                let mut to_listen = None;
                if let Some(PendingRelayState::Dialing(relay_addr, _)) = pending_relay {
                    if let Ok(relay_multiaddr) = relay_addr.0.parse::<Multiaddr>() {
                        if let Some(relay_peer) = Self::extract_peer_id(&relay_multiaddr) {
                            if relay_peer == peer_id {
                                let circuit_listen_addr =
                                    relay_multiaddr.with(Protocol::P2pCircuit);
                                to_listen = Some(circuit_listen_addr);
                            }
                        }
                    }
                }

                // If dialing completed start listening on the relay circuit immediately
                if let Some(circuit_listen_addr) = to_listen {
                    match swarm.listen_on(circuit_listen_addr) {
                        Ok(listener_id) => {
                            // Transition `pending_relay` from `Dialing` to `Listening` with the `ListenerId`
                            if let Some(PendingRelayState::Dialing(relay_addr, reply_tx)) =
                                pending_relay.take()
                            {
                                *pending_relay = Some(PendingRelayState::Listening(
                                    relay_addr,
                                    reply_tx,
                                    listener_id,
                                ));
                            }
                        }
                        Err(e) => {
                            // If `swarm.listen_on` failed synchronously resolve the channel with an error
                            if let Some(PendingRelayState::Dialing(_, reply_tx)) =
                                pending_relay.take()
                            {
                                let _ = reply_tx
                                    .send(Err(format!("Failed to listen on relay: {:?}", e)));
                            }
                        }
                    }
                }

                // Send any queued messages in `pending_sends` waiting for connection establishment.
                // Each message is multiplexed concurrently in its own background task to avoid
                // blocking the event loop on stream negotiation.
                if let Some(messages) = pending_sends.remove(&peer_id) {
                    for (msg_id, msg) in messages {
                        Self::spawn_send(swarm, peer_id, msg_id, msg, event_tx, streams);
                    }
                }
            }
            libp2p::swarm::SwarmEvent::ConnectionClosed { peer_id, .. } => {
                let _ = event_tx.send(NetworkEvent::PeerDisconnected {
                    peer: peer_id.to_string(),
                });

                // If connection to the expected relay closed fail the `pending_relay` attempt
                if Self::get_pending_relay_peer(pending_relay) == Some(peer_id) {
                    if let Some(state) = pending_relay.take() {
                        let tx = match state {
                            PendingRelayState::Dialing(_, tx) => tx,
                            PendingRelayState::Listening(_, tx, _) => tx,
                        };
                        let _ = tx.send(Err("Relay connection closed".to_string()));
                    }
                }
            }
            libp2p::swarm::SwarmEvent::Behaviour(MeerkatBehaviourEvent::Stream(
                stream::InboundStream { peer, mut stream },
            )) => {
                if !closing {
                    let event_tx = event_tx.clone();
                    streams.push(Box::pin(async move {
                        Self::handle_incoming(peer, &mut stream, event_tx).await;
                    }));
                }
            }
            libp2p::swarm::SwarmEvent::Behaviour(MeerkatBehaviourEvent::RelayClient(event)) => {
                log::debug!("Relay client event: {:?}", event);
            }
            libp2p::swarm::SwarmEvent::Behaviour(MeerkatBehaviourEvent::Relay(_event)) => {
                //println!("Relay server event: {:?}", event);
            }
            libp2p::swarm::SwarmEvent::Behaviour(MeerkatBehaviourEvent::Identify(
                libp2p::identify::Event::Received { info, .. },
            )) => {
                swarm.add_external_address(info.observed_addr.clone());
            }
            libp2p::swarm::SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                // Check if this `OutgoingConnectionError` matches our `pending_relay` peer
                let matches_relay = Self::get_pending_relay_peer(pending_relay)
                    .is_some_and(|relay_peer| peer_id == Some(relay_peer));

                // Fail the `pending_relay` reservation if it matches the dial error
                if matches_relay {
                    if let Some(state) = pending_relay.take() {
                        let tx = match state {
                            PendingRelayState::Dialing(_, tx) => tx,
                            PendingRelayState::Listening(_, tx, _) => tx,
                        };
                        let _ = tx.send(Err(format!("Relay dial failed: {:?}", error)));
                    }
                }

                // Fail any message sends in `pending_sends` that were queued up waiting for this connection
                if let Some(peer_id) = peer_id {
                    if let Some(messages) = pending_sends.remove(&peer_id) {
                        for (msg_id, _) in messages {
                            let _ = event_tx.send(NetworkEvent::SendFailed {
                                msg_id,
                                error: SendError::ProtocolError(format!(
                                    "Outgoing connection failed: {:?}",
                                    error
                                )),
                            });
                        }
                    }
                }
            }
            libp2p::swarm::SwarmEvent::ListenerError {
                listener_id, error, ..
            } => {
                // Check if this error belongs to our `pending_listen` attempt
                let mut matched_listen = false;
                if let Some((expected_id, _)) = pending_listen {
                    if *expected_id == listener_id {
                        matched_listen = true;
                    }
                }
                if matched_listen {
                    if let Some((_, tx)) = pending_listen.take() {
                        let _ = tx.send(Err(format!("Listener error: {:?}", error)));
                    }
                }

                // Check if this error belongs to our `pending_relay` listener
                let mut matched_relay = false;
                if let Some(PendingRelayState::Listening(_, _, expected_id)) = pending_relay {
                    if *expected_id == listener_id {
                        matched_relay = true;
                    }
                }
                if matched_relay {
                    if let Some(PendingRelayState::Listening(_, tx, _)) = pending_relay.take() {
                        let _ = tx.send(Err(format!("Relay listener error: {:?}", error)));
                    }
                }
            }
            libp2p::swarm::SwarmEvent::ListenerClosed {
                listener_id,
                reason,
                ..
            } => {
                // Check if this closed listener belongs to our `pending_relay` listener
                let mut matched_relay = false;
                if let Some(PendingRelayState::Listening(_, _, expected_id)) = pending_relay {
                    if *expected_id == listener_id {
                        matched_relay = true;
                    }
                }
                if matched_relay {
                    if let Some(PendingRelayState::Listening(_, tx, _)) = pending_relay.take() {
                        let _ = tx.send(Err(format!("Relay listener closed: {:?}", reason)));
                    }
                }
            }
            _ => {}
        }
    }

    fn extract_peer_id(addr: &Multiaddr) -> Option<PeerId> {
        // For circuit relay addresses we need the last `PeerId` which is the destination
        // Format: /ip4/.../p2p/RELAY/p2p-circuit/p2p/DEST
        let mut peer_ids: Vec<PeerId> = addr
            .iter()
            .filter_map(|proto| {
                if let Protocol::P2p(peer_id) = proto {
                    Some(peer_id)
                } else {
                    None
                }
            })
            .collect();

        // Return the last `PeerId` found for circuits as the destination
        peer_ids.pop()
    }

    /// Extracts the `PeerId` of the expected relay server from a `PendingRelayState`
    fn get_pending_relay_peer(pending_relay: &Option<PendingRelayState>) -> Option<PeerId> {
        let relay_addr = match pending_relay.as_ref()? {
            PendingRelayState::Dialing(addr, _) => addr,
            PendingRelayState::Listening(addr, _, _) => addr,
        };
        let multiaddr = relay_addr.0.parse::<Multiaddr>().ok()?;
        Self::extract_peer_id(&multiaddr)
    }
}

impl super::network_layer::NetworkLayer for NetworkActor {
    async fn handle_command(&mut self, cmd: NetworkCommand) -> NetworkReply {
        self.handle_command(cmd).await
    }

    fn local_peer_id(&self) -> String {
        self.local_peer_id()
    }

    fn try_recv_event(&mut self) -> Option<NetworkEvent> {
        self.requeued
            .pop_front()
            .or_else(|| self.event_rx.try_recv().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::limits::REPLY_TIMEOUT;

    /// A peer that opens a stream and never finishes a message must not keep
    /// the swarm or its event channel alive after the shutdown limit.
    #[tokio::test]
    async fn shutdown_drops_stalled_incoming_streams() {
        let mut node = NetworkActor::new(NodeType::Server).await.unwrap();
        let NetworkReply::ListenSuccess { addr } = node
            .handle_command(NetworkCommand::Listen {
                addr: Address::new("/ip4/127.0.0.1/tcp/0"),
            })
            .await
        else {
            panic!("listen");
        };
        let peer = node.local_peer_id;
        let (mut swarm, _) = build_swarm(None).await.unwrap();
        swarm
            .dial(
                addr.0
                    .parse::<Multiaddr>()
                    .unwrap()
                    .with(Protocol::P2p(peer)),
            )
            .unwrap();
        while !matches!(
            swarm.next().await,
            Some(libp2p::swarm::SwarmEvent::ConnectionEstablished { .. })
        ) {}
        let stalled_rx = swarm.behaviour_mut().stream.open_stream(peer);
        let complete_rx = swarm.behaviour_mut().stream.open_stream(peer);
        let pump = tokio::spawn(async move { while swarm.next().await.is_some() {} });
        let mut stalled = stalled_rx.await.unwrap().unwrap();
        stalled.write_all(&[0]).await.unwrap();
        // A full message ensures the receiver is running before we shut it down.
        let mut complete = complete_rx.await.unwrap().unwrap();
        send_message(
            &mut complete,
            &MeerkatMessage::Ping {
                content: "ready".into(),
            },
        )
        .await
        .unwrap();
        complete.close().await.unwrap();
        while !matches!(
            node.recv_event().await,
            Some(NetworkEvent::MessageReceived { .. })
        ) {}
        let (_, mut events) = node.take_events();
        drop(node);
        tokio::time::timeout(REPLY_TIMEOUT + std::time::Duration::from_secs(2), async {
            while events.recv().await.is_some() {}
        })
        .await
        .expect("stalled reader outlived shutdown");
        drop(stalled);
        pump.abort();
        let _ = pump.await;
    }

    #[tokio::test]
    async fn send_message_reports_error_when_event_loop_dropped() {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (_event_tx, event_rx) = mpsc::unbounded_channel();
        drop(command_rx);
        let mut actor =
            NetworkActor::from_channels(NodeType::Server, PeerId::random(), command_tx, event_rx);
        let addr = Address::new("/ip4/127.0.0.1/tcp/9000");
        let msg = MeerkatMessage::Ping {
            content: "hi".into(),
        };
        assert_eq!(
            actor.send_message(addr.clone(), msg.clone()),
            Err("Event loop dropped".to_string())
        );
        assert!(matches!(
            actor
                .handle_command(NetworkCommand::SendMessage { addr, msg })
                .await,
            NetworkReply::Failure(ref err) if err == "Event loop dropped"
        ));
    }

    /// Concurrent bursts from multiple peers to one server must not drop
    /// inbound streams (#320, #73). With `libp2p-stream`'s zero-buffer
    /// `mpsc::channel(0)`, simultaneous negotiations on one server overflowed
    /// the single slot and reset streams with yamux RST.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_inbound_streams_from_multiple_peers_are_never_dropped() {
        const CLIENTS: usize = 4;
        const PER_CLIENT: usize = 20;
        const TOTAL: usize = CLIENTS * PER_CLIENT;

        let mut server = NetworkActor::new(NodeType::Server).await.unwrap();
        let NetworkReply::ListenSuccess { addr } = server
            .handle_command(NetworkCommand::Listen {
                addr: Address::new("/ip4/127.0.0.1/tcp/0"),
            })
            .await
        else {
            panic!("listen");
        };
        let target = Address::new(format!("{}/p2p/{}", addr.0, server.local_peer_id()));

        let mut clients = Vec::with_capacity(CLIENTS);
        for _ in 0..CLIENTS {
            clients.push(NetworkActor::new(NodeType::Server).await.unwrap());
        }

        for (c, client) in clients.iter().enumerate() {
            for m in 0..PER_CLIENT {
                client
                    .send_message(
                        target.clone(),
                        MeerkatMessage::Ping {
                            content: format!("{c}:{m}"),
                        },
                    )
                    .unwrap();
            }
        }

        let mut seen = std::collections::HashSet::with_capacity(TOTAL);
        let receive = async {
            while seen.len() < TOTAL {
                match server.recv_event().await {
                    Some(NetworkEvent::MessageReceived {
                        msg: MeerkatMessage::Ping { content },
                        ..
                    }) => {
                        seen.insert(content);
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), receive)
            .await
            .unwrap_or_else(|_| panic!("received only {}/{TOTAL} messages", seen.len()));
        assert_eq!(seen.len(), TOTAL);
    }

    fn tcp_port(addr: &Multiaddr) -> u16 {
        addr.iter()
            .find_map(|p| match p {
                Protocol::Tcp(port) => Some(port),
                _ => None,
            })
            .expect("multiaddr has tcp port")
    }

    /// Outbound dials must allocate a fresh ephemeral source port rather than
    /// reusing the node's own listening port (`PortUse::Reuse`), which makes
    /// `libp2p-tcp` bind to `0.0.0.0:<listen_port>` and fail with `EADDRINUSE`
    /// on `TIME_WAIT` collisions.
    #[tokio::test]
    async fn outbound_dials_do_not_reuse_local_listen_port() {
        use libp2p::core::ConnectedPoint;
        use libp2p::swarm::SwarmEvent;

        let (mut server, server_peer) = build_swarm(None).await.unwrap();
        server
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
        let server_listen = loop {
            if let Some(SwarmEvent::NewListenAddr { address, .. }) = server.next().await {
                break address;
            }
        };
        let target = Address::new(format!("{}/p2p/{server_peer}", server_listen));

        // 1. Peer send path (`handle_send`)
        let mut sender = NetworkActor::new(NodeType::Server).await.unwrap();
        let NetworkReply::ListenSuccess { addr: sender_addr } = sender
            .handle_command(NetworkCommand::Listen {
                addr: Address::new("/ip4/127.0.0.1/tcp/0"),
            })
            .await
        else {
            panic!("sender listen");
        };
        let sender_listen_port = tcp_port(&sender_addr.0.parse().unwrap());
        sender
            .send_message(
                target.clone(),
                MeerkatMessage::Ping {
                    content: "port-check".into(),
                },
            )
            .unwrap();

        let sender_source_port = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(SwarmEvent::ConnectionEstablished {
                    peer_id,
                    endpoint: ConnectedPoint::Listener { send_back_addr, .. },
                    ..
                }) = server.next().await
                {
                    if peer_id == sender.local_peer_id {
                        break tcp_port(&send_back_addr);
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for sender connection");
        assert_ne!(
            sender_source_port, sender_listen_port,
            "handle_send reused the local listening port"
        );

        // 2. Relay dial path (`ListenViaRelay`)
        let mut relay_client = NetworkActor::new(NodeType::Server).await.unwrap();
        let NetworkReply::ListenSuccess {
            addr: relay_client_addr,
        } = relay_client
            .handle_command(NetworkCommand::Listen {
                addr: Address::new("/ip4/127.0.0.1/tcp/0"),
            })
            .await
        else {
            panic!("relay_client listen");
        };
        let relay_client_listen_port = tcp_port(&relay_client_addr.0.parse().unwrap());
        let relay_client_peer = relay_client.local_peer_id;
        let relay_task = tokio::spawn(async move {
            let _ = relay_client
                .handle_command(NetworkCommand::ListenViaRelay { relay_addr: target })
                .await;
        });

        let relay_source_port = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(SwarmEvent::ConnectionEstablished {
                    peer_id,
                    endpoint: ConnectedPoint::Listener { send_back_addr, .. },
                    ..
                }) = server.next().await
                {
                    if peer_id == relay_client_peer {
                        break tcp_port(&send_back_addr);
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for relay dial connection");
        relay_task.abort();
        let _ = relay_task.await;
        assert_ne!(
            relay_source_port, relay_client_listen_port,
            "ListenViaRelay reused the local listening port"
        );
    }
}
