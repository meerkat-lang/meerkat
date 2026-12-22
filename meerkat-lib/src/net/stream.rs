//! In-tree libp2p stream behaviour for `MEERKAT_PROTOCOL`.
//!
//! Replaces `libp2p-stream` (`0.5.0-alpha`), whose `Control::accept` backed
//! inbound streams with a zero-buffer `mpsc::channel(0)` and dropped
//! concurrent inbound streams via `try_send` (#320). Every negotiated inbound
//! stream is queued in a `VecDeque` and delivered as a `SwarmEvent::Behaviour`
//! event, so concurrent arrivals never drop.

use super::protocol::MEERKAT_PROTOCOL;
use libp2p::core::transport::PortUse;
use libp2p::core::upgrade::ReadyUpgrade;
use libp2p::core::Endpoint;
use libp2p::swarm::handler::{
    ConnectionEvent, DialUpgradeError, FullyNegotiatedInbound, FullyNegotiatedOutbound,
};
use libp2p::swarm::{
    ConnectionDenied, ConnectionHandler, ConnectionHandlerEvent, ConnectionId, FromSwarm,
    NetworkBehaviour, NotifyHandler, Stream, StreamProtocol, SubstreamProtocol, THandler,
    THandlerInEvent, THandlerOutEvent, ToSwarm,
};
use libp2p::{Multiaddr, PeerId};
use std::collections::VecDeque;
use std::task::{Context, Poll, Waker};
use tokio::sync::oneshot;

type OutboundSender = oneshot::Sender<Result<Stream, String>>;

/// Emitted to the swarm when a peer opens an inbound `MEERKAT_PROTOCOL` stream.
#[derive(Debug)]
pub(super) struct InboundStream {
    pub(super) peer: PeerId,
    pub(super) stream: Stream,
}

/// Stream behaviour for `MEERKAT_PROTOCOL`.
#[derive(Default)]
pub(super) struct Behaviour {
    events: VecDeque<ToSwarm<InboundStream, OutboundSender>>,
    waker: Option<Waker>,
}

impl Behaviour {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Ask an established connection to `peer` to open a `MEERKAT_PROTOCOL`
    /// substream. If the peer disconnects before negotiation completes, the
    /// sender is dropped and the receiver yields `Err(RecvError)`.
    pub(super) fn open_stream(
        &mut self,
        peer: PeerId,
    ) -> oneshot::Receiver<Result<Stream, String>> {
        let (tx, rx) = oneshot::channel();
        self.events.push_back(ToSwarm::NotifyHandler {
            peer_id: peer,
            handler: NotifyHandler::Any,
            event: tx,
        });
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
        rx
    }
}

impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = Handler;
    type ToSwarm = InboundStream;

    fn handle_established_inbound_connection(
        &mut self,
        _: ConnectionId,
        _: PeerId,
        _: &Multiaddr,
        _: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        Ok(Handler::default())
    }

    fn handle_established_outbound_connection(
        &mut self,
        _: ConnectionId,
        _: PeerId,
        _: &Multiaddr,
        _: Endpoint,
        _: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        Ok(Handler::default())
    }

    fn on_swarm_event(&mut self, _: FromSwarm) {}

    fn on_connection_handler_event(
        &mut self,
        peer: PeerId,
        _: ConnectionId,
        stream: THandlerOutEvent<Self>,
    ) {
        self.events
            .push_back(ToSwarm::GenerateEvent(InboundStream { peer, stream }));
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        match self.events.pop_front() {
            Some(event) => Poll::Ready(event),
            None => {
                match &mut self.waker {
                    Some(waker) => waker.clone_from(cx.waker()),
                    None => self.waker = Some(cx.waker().clone()),
                }
                Poll::Pending
            }
        }
    }
}

enum Pending {
    Inbound(Stream),
    Outbound(OutboundSender),
}

#[derive(Default)]
pub(super) struct Handler {
    pending: VecDeque<Pending>,
}

impl ConnectionHandler for Handler {
    type FromBehaviour = OutboundSender;
    type ToBehaviour = Stream;
    type InboundProtocol = ReadyUpgrade<StreamProtocol>;
    type OutboundProtocol = ReadyUpgrade<StreamProtocol>;
    type InboundOpenInfo = ();
    type OutboundOpenInfo = OutboundSender;

    fn listen_protocol(&self) -> SubstreamProtocol<Self::InboundProtocol, Self::InboundOpenInfo> {
        SubstreamProtocol::new(ReadyUpgrade::new(MEERKAT_PROTOCOL), ())
    }

    fn on_behaviour_event(&mut self, sender: Self::FromBehaviour) {
        self.pending.push_back(Pending::Outbound(sender));
    }

    fn on_connection_event(
        &mut self,
        event: ConnectionEvent<
            Self::InboundProtocol,
            Self::OutboundProtocol,
            Self::InboundOpenInfo,
            Self::OutboundOpenInfo,
        >,
    ) {
        match event {
            ConnectionEvent::FullyNegotiatedInbound(FullyNegotiatedInbound {
                protocol: stream,
                info: (),
            }) => {
                self.pending.push_back(Pending::Inbound(stream));
            }
            ConnectionEvent::FullyNegotiatedOutbound(FullyNegotiatedOutbound {
                protocol: stream,
                info: sender,
            }) => {
                let _ = sender.send(Ok(stream));
            }
            ConnectionEvent::DialUpgradeError(DialUpgradeError {
                error,
                info: sender,
            }) => {
                let _ = sender.send(Err(error.to_string()));
            }
            _ => {}
        }
    }

    fn poll(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<
        ConnectionHandlerEvent<Self::OutboundProtocol, Self::OutboundOpenInfo, Self::ToBehaviour>,
    > {
        match self.pending.pop_front() {
            Some(Pending::Inbound(stream)) => {
                Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(stream))
            }
            Some(Pending::Outbound(sender)) => {
                Poll::Ready(ConnectionHandlerEvent::OutboundSubstreamRequest {
                    protocol: SubstreamProtocol::new(ReadyUpgrade::new(MEERKAT_PROTOCOL), sender),
                })
            }
            None => Poll::Pending,
        }
    }

    fn poll_close(&mut self, _: &mut Context<'_>) -> Poll<Option<Self::ToBehaviour>> {
        while let Some(event) = self.pending.pop_front() {
            if let Pending::Inbound(stream) = event {
                return Poll::Ready(Some(stream));
            }
        }
        Poll::Ready(None)
    }
}
