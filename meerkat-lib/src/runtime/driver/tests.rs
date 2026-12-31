use super::*;
use crate::net::ast::NetValue;
use crate::net::{
    Address, ClockEntry, LockGroup, MeerkatMessage, NetworkActor, NetworkCommand, NetworkReply,
    NodeType,
};
use crate::runtime::ast::Expr;
use crate::runtime::html::Html;
use crate::runtime::limits::{FIRST_VALUE_TIMEOUT, KEEPALIVE_INTERVAL};
use crate::runtime::parser::parse_string;
use crate::runtime::testing::parse_resolved;
use crate::runtime::txn::{Transaction, TxnEntry, TxnId, Want};
use crate::runtime::Node;
use std::collections::HashSet;
use std::time::Duration;

async fn listening(ws: bool) -> (NetworkActor, Address) {
    let mut net = NetworkActor::new(NodeType::Server).await.unwrap();
    let addr = if ws {
        "/ip4/127.0.0.1/tcp/0/ws"
    } else {
        "/ip4/127.0.0.1/tcp/0"
    };
    let NetworkReply::ListenSuccess { addr } = net
        .handle_command(NetworkCommand::Listen {
            addr: Address::new(addr),
        })
        .await
    else {
        panic!("listen")
    };
    let address = Address::new(format!("{}/p2p/{}", addr.0, net.local_peer_id()));
    (net, address)
}

/// A runtime whose node runs `service s { var x = 0; }`, on `network`
async fn runtime_on(network: Option<NetworkActor>) -> Runtime {
    let mut node = Node::new();
    node.unified_ast = parse_string("service s { var x = 0; }", &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let ast = node.unified_ast.clone();
    node.on_runtime_startup(true, network, HashMap::new(), &ast)
        .await
        .unwrap()
}

async fn runtime() -> Runtime {
    runtime_on(None).await
}

fn symbol(runtime: &mut Runtime, name: &str) -> Symbol {
    runtime.with(|m| m.interner.insert(name))
}

/// Submit `command` and serve until it is answered
async fn execute(runtime: &mut Runtime, session: u64, command: Command) -> CommandResult {
    let reply = runtime.handle().submit(session, command).unwrap();
    runtime
        .serve_until(reply)
        .await
        .expect("the runtime answers every command")
}

fn literal(n: i32) -> Expr {
    Expr::Literal {
        val: Value::Int { val: n },
    }
}
fn expression(n: i32) -> Command {
    Command::Statements {
        service: Symbol::empty(),
        statements: vec![ActionStmt::Expr(literal(n))],
    }
}
fn message(msg: MeerkatMessage) -> NetworkEvent {
    NetworkEvent::MessageReceived {
        peer: "script".into(),
        msg,
    }
}
async fn receive(net: &mut NetworkActor) -> MeerkatMessage {
    loop {
        match net.recv_event().await {
            Some(NetworkEvent::MessageReceived { msg, .. }) => return msg,
            Some(_) => continue,
            None => panic!("network event stream closed before a message arrived"),
        }
    }
}
/// The next message `net` receives other than a `WaitParked` keepalive,
/// which a node sends for a request it is still serving, such as an abort
/// it is forwarding
async fn receive_reply(net: &mut NetworkActor) -> MeerkatMessage {
    loop {
        match receive(net).await {
            MeerkatMessage::WaitParked { .. } => {}
            reply => return reply,
        }
    }
}
async fn send(net: &mut NetworkActor, to: &str, msg: MeerkatMessage) {
    let reply = net
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(to),
            msg,
        })
        .await;
    assert!(matches!(reply, NetworkReply::MessageSent { .. }));
}

// Embedding uses the caller's current-thread executor. Session state survives
// separate commands, and stop is ordered with them.
#[tokio::test]
async fn embedding_preserves_sessions_and_stops_between_commands() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut runtime = runtime().await;
            let x = symbol(&mut runtime, "x");
            let service = symbol(&mut runtime, "s");
            let handle = runtime.handle();
            let driver = tokio::task::spawn_local(runtime.run());
            let first = Command::Statements {
                service: Symbol::empty(),
                statements: vec![
                    ActionStmt::Let {
                        name: x,
                        ty: None,
                        expr: literal(42),
                    },
                    ActionStmt::Assert(
                        Expr::Literal {
                            val: Value::Bool { val: false },
                        },
                        "false".into(),
                    ),
                ],
            };
            assert!(handle.submit(1, first).unwrap().await.unwrap().is_err());
            let read = || Command::Statements {
                service: Symbol::empty(),
                statements: vec![ActionStmt::Expr(Expr::Variable { name: x })],
            };
            assert_eq!(
                handle.submit(1, read()).unwrap().await.unwrap().unwrap(),
                vec![Value::Int { val: 42 }]
            );
            assert!(handle.submit(2, read()).unwrap().await.unwrap().is_err());
            // Losing interest in a result must not cancel committed work. An
            // action runs beside the session's commands, so read until it
            // has committed
            drop(
                handle
                    .submit(
                        0,
                        Command::Action {
                            service,
                            statements: vec![ActionStmt::Assign {
                                name: x,
                                expr: literal(7),
                            }],
                            env: vec![],
                        },
                    )
                    .unwrap(),
            );
            let read_var = || Command::Statements {
                service,
                statements: vec![ActionStmt::Expr(Expr::ServiceAccess { service, member: x })],
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                while handle
                    .submit(0, read_var())
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap()
                    != vec![Value::Int { val: 7 }]
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("dropping the action's reply cancelled it");
            handle.stop().unwrap();
            let queued = handle.submit(1, expression(99)).unwrap();
            driver.await.unwrap();
            assert!(queued.await.unwrap().is_err());
            assert!(handle.submit(1, expression(100)).is_err());
        })
        .await;
}

// While a command waits on an RPC, the node keeps serving: another session's
// command runs and a commit is answered at once. An abort of the suspended
// transaction wakes the waiting read with an error, without waiting for the
// owner's reply; the reply arriving later is dropped. Its participant, the
// owner, is sent the abort, and the node acknowledges once the owner has.
#[tokio::test]
async fn rpc_wait_blocks_no_command_or_commit_and_an_abort_wakes_it() {
    let (net, _) = listening(false).await;
    let (mut owner, owner_addr) = listening(false).await;
    let mut runtime = runtime_on(Some(net)).await;
    let s = symbol(&mut runtime, "s");
    let r = symbol(&mut runtime, "r");
    let x = symbol(&mut runtime, "x");
    runtime.with(|m| {
        m.remote_services
            .insert(r, Address::new(format!("{}/r", owner_addr.0)))
    });
    let handle = runtime.handle();
    let request = handle
        .submit(
            0,
            Command::Statements {
                service: s,
                statements: vec![ActionStmt::Expr(Expr::ServiceAccess {
                    service: r,
                    member: x,
                })],
            },
        )
        .unwrap();
    let script = async {
        let MeerkatMessage::LookupRequest {
            request_id,
            txn_id: Some(tid),
            reply_to,
            ..
        } = receive(&mut owner).await
        else {
            panic!("lookup")
        };
        assert_eq!(
            handle
                .submit(1, expression(1))
                .unwrap()
                .await
                .unwrap()
                .unwrap(),
            vec![Value::Int { val: 1 }],
            "a command waited behind the RPC"
        );
        handle
            .deliver(message(MeerkatMessage::Commit {
                request_id: 900,
                txn_id: TxnId::new(999),
                clock: vec![],
                reply_to: owner_addr.0.clone(),
            }))
            .unwrap();
        assert!(matches!(
            receive(&mut owner).await,
            MeerkatMessage::CommitResponse {
                request_id: 900,
                success: true,
                ..
            }
        ));
        handle
            .deliver(message(MeerkatMessage::Abort {
                request_id: 901,
                txn_id: tid.clone(),
                reply_to: owner_addr.0.clone(),
            }))
            .unwrap();
        // The abort is forwarded to the owner, and waking the read does not
        // wait for the owner's acknowledgement; the node's own does
        let MeerkatMessage::Abort {
            request_id: request_id_forwarded,
            txn_id,
            ..
        } = receive_reply(&mut owner).await
        else {
            panic!("forwarded abort")
        };
        assert_eq!(txn_id, tid);
        let result = request.await.unwrap();
        assert!(result.is_err(), "{result:?}");
        send(
            &mut owner,
            &reply_to,
            MeerkatMessage::AbortResponse {
                request_id: request_id_forwarded,
                error: None,
            },
        )
        .await;
        assert!(matches!(
            receive_reply(&mut owner).await,
            MeerkatMessage::AbortResponse {
                request_id: 901,
                error: None,
                ..
            }
        ));
        // The owner's late reply is dropped, and the session goes on
        handle
            .deliver(message(MeerkatMessage::LookupError {
                request_id,
                error: "too late".into(),
            }))
            .unwrap();
        assert_eq!(
            handle
                .submit(0, expression(2))
                .unwrap()
                .await
                .unwrap()
                .unwrap(),
            vec![Value::Int { val: 2 }]
        );
        tid
    };
    let tid = tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(script))
        .await
        .expect("the abort did not wake the waiting read");
    // Settle the forwarding task's acknowledgement
    let mut probe = runtime.fork();
    tokio::time::timeout(
        Duration::from_secs(5),
        runtime.serve_until(async {
            while probe.with(|m| m.txns.contains_key(&tid)) {
                tokio::task::yield_now().await;
            }
        }),
    )
    .await
    .expect("the aborted transaction was never cleaned up");
    assert!(runtime.with(|m| m.pending_replies.is_empty()));
}

// Both transports route replies to their waiters while a peer's lock request
// cascades: the node's own RPC gets its reply, delivered with a keepalive
// first, while the cascaded request's reply traverses the real transport and
// runtime ingress, and the peer's lock request is granted.
#[tokio::test]
async fn tcp_and_websocket_route_replies_while_a_lock_request_cascades() {
    for ws in [false, true] {
        let (net, _) = listening(ws).await;
        let (mut owner, owner_addr) = listening(ws).await;
        let (mut child, child_addr) = listening(ws).await;
        let mut runtime = runtime_on(Some(net)).await;
        let c = symbol(&mut runtime, "c");
        runtime.with(|m| {
            m.remote_services
                .insert(c, Address::new(format!("{}/c", child_addr.0)))
        });
        let handle = runtime.handle();
        let outer = Manager::next_request_id();
        let tid = runtime.with(|m| TxnId::new(m.node_id));
        let lock = Manager::next_request_id();
        handle
            .deliver(message(MeerkatMessage::LockRequest {
                request_id: lock,
                txn_id: tid.clone(),
                services: HashMap::from([(
                    "c".into(),
                    LockGroup {
                        service_level_lock: false,
                        reads: HashSet::new(),
                        writes: HashSet::from(["x".into()]),
                    },
                )]),
                reply_to: owner_addr.0.clone(),
            }))
            .unwrap();
        let mut task = runtime.fork();
        let request = MeerkatMessage::LookupRequest {
            request_id: outer,
            service: "r".into(),
            member: "x".into(),
            txn_id: None,
            reply_to: String::new(),
        };
        let rpc = task.rpc(owner_addr.clone(), request, outer, "timeout".into(), None);
        let script = async {
            let MeerkatMessage::LockRequest {
                request_id,
                reply_to,
                ..
            } = receive(&mut child).await
            else {
                panic!("cascaded request")
            };
            // Only the node's own replies need controlled inbox order. The
            // cascade's reply traverses the real transport and ingress
            for msg in [
                MeerkatMessage::WaitParked { request_id: outer },
                MeerkatMessage::LookupError {
                    request_id: outer,
                    error: "outer reply".into(),
                },
            ] {
                handle.deliver(message(msg)).unwrap();
            }
            send(
                &mut child,
                &reply_to,
                MeerkatMessage::LockResponse {
                    request_id,
                    txn_id: tid.clone(),
                    success: true,
                    error: None,
                },
            )
            .await;
            loop {
                match receive_reply(&mut owner).await {
                    MeerkatMessage::LockResponse {
                        request_id,
                        success,
                        ..
                    } if request_id == lock => break success,
                    // The node's own lookup
                    MeerkatMessage::LookupRequest { .. } => {}
                    other => panic!("unexpected message: {other:?}"),
                }
            }
        };
        let (reply, granted) = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.serve_until(async { tokio::join!(rpc, script) }),
        )
        .await
        .unwrap();
        assert!(
            matches!(reply.unwrap(), MeerkatMessage::LookupError { request_id, .. } if request_id == outer)
        );
        assert!(granted, "the cascaded lock request failed");
        assert!(runtime.with(|m| m.pending_replies.is_empty()));
    }
}

// The runtime takes bootstrap's returned events before any fresh ingress, and
// the actor left behind cannot compete for the transferred receiver.
#[tokio::test]
async fn attachment_preserves_bootstrap_events() {
    let (mut net, address) = listening(false).await;
    net.requeue([NetworkEvent::MessageReceived {
        peer: "bootstrap".into(),
        msg: MeerkatMessage::LookupError {
            request_id: 12,
            error: "returned".into(),
        },
    }]);
    let mut manager = Manager::default();
    manager.network = Some(net);
    // A request awaiting its reply as bootstrap ends
    let ping = MeerkatMessage::Ping {
        content: "bootstrap".into(),
    };
    let mut wait = manager
        .send_request(address, ping, 12, "timeout".into(), None)
        .unwrap();
    let mut runtime = Runtime::new(manager);
    let mut net = runtime.with(|m| m.network.take()).unwrap();
    assert!(net.recv_event().await.is_none());
    runtime.with(|m| m.network = Some(net));
    let reply = tokio::time::timeout(Duration::from_secs(2), runtime.serve_until(wait.reply()))
        .await
        .expect("the returned event was lost");
    assert!(matches!(
        reply,
        Ok(MeerkatMessage::LookupError { request_id: 12, .. })
    ));
}

#[tokio::test]
async fn stopping_runtime_releases_ingress_tasks() {
    let (net, _) = listening(false).await;
    let runtime = runtime_on(Some(net)).await;
    let handle = runtime.handle();
    let ingress = handle.0.downgrade();
    handle.stop().unwrap();
    drop(handle);
    runtime.run().await;
    // No sleeps or assumptions about the order in which the executor polls them.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if ingress.upgrade().is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime left an ingress task alive");
}

// A dropped sender's swarm finishes its queued sends before it closes. In
// particular the #244 test's temporary sender must deliver its Commit after
// its handle is dropped.
#[tokio::test]
async fn standalone_sender_delivers_after_its_handle_is_dropped() {
    let (mut receiver, address) = listening(false).await;
    let mut sender = NetworkActor::new(NodeType::Server).await.unwrap();
    send(
        &mut sender,
        &address.0,
        MeerkatMessage::Ping {
            content: "queued".into(),
        },
    )
    .await;
    drop(sender);
    let reply = tokio::time::timeout(Duration::from_secs(2), receive(&mut receiver))
        .await
        .unwrap();
    assert!(matches!(reply, MeerkatMessage::Ping { content } if content == "queued"));
}

// Commit dispatch and Stop can run without yielding to the swarm. The reply
// must survive stopping the command driver, including a fresh outbound dial.
#[tokio::test]
async fn stopping_runtime_preserves_queued_commit_reply() {
    let (net, _) = listening(false).await;
    let (mut originator, address) = listening(false).await;
    let runtime = runtime_on(Some(net)).await;
    let handle = runtime.handle();
    handle
        .deliver(message(MeerkatMessage::Commit {
            request_id: 902,
            txn_id: TxnId::new(999),
            clock: vec![],
            reply_to: address.0,
        }))
        .unwrap();
    handle.stop().unwrap();
    runtime.run().await;
    let reply = tokio::time::timeout(Duration::from_secs(2), receive_reply(&mut originator))
        .await
        .expect("stopping the driver lost its queued commit acknowledgement");
    assert!(matches!(
        reply,
        MeerkatMessage::CommitResponse {
            request_id: 902,
            ..
        }
    ));
}

// Abandon the result only after initialization reaches an RPC. The owning
// driver must finish it and serve a later command against the initialized value.
#[tokio::test]
async fn dropping_pending_declaration_reply_does_not_cancel_initialization() {
    let (net, _) = listening(false).await;
    let (mut owner, address) = listening(false).await;
    let mut runtime = runtime_on(Some(net)).await;
    let (declaration, service, member, value) = runtime.with(|m| {
        let r = m.interner.insert("r");
        m.remote_services
            .insert(r, Address::new(format!("{}/r", address.0)));
        let declaration = parse_resolved(m, "service fresh { var x = r.x; }")
            .unwrap()
            .remove(0);
        let service = m.interner.insert("fresh");
        let member = m.interner.insert("x");
        let value = crate::net::codec::encode_value(&Value::Int { val: 42 }, &m.interner).unwrap();
        (declaration, service, member, value)
    });
    let handle = runtime.handle();
    let result = handle.submit(0, Command::Declaration(declaration)).unwrap();
    let script = async {
        let MeerkatMessage::LookupRequest {
            request_id,
            reply_to,
            ..
        } = receive(&mut owner).await
        else {
            panic!("initializer lookup")
        };
        drop(result);
        send(
            &mut owner,
            &reply_to,
            MeerkatMessage::LookupResponse {
                request_id,
                value,
                clock: Some(vec![]),
                sources: Some(vec![("r".into(), "x".into())]),
            },
        )
        .await;
        let MeerkatMessage::Commit {
            request_id,
            reply_to,
            ..
        } = receive(&mut owner).await
        else {
            panic!("initializer commit")
        };
        send(
            &mut owner,
            &reply_to,
            MeerkatMessage::CommitResponse {
                request_id,
                success: true,
                error: None,
            },
        )
        .await;
        let value = handle
            .submit(
                0,
                Command::Statements {
                    service,
                    statements: vec![ActionStmt::Expr(Expr::ServiceAccess { service, member })],
                },
            )
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(value, vec![Value::Int { val: 42 }]);
        handle.stop().unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(runtime.run(), script);
    })
    .await
    .expect("abandoning the result interrupted initialization");
}

// A peer's lock request whose cascade to `c` waits on an RPC does not hold up
// the node's commands: three submitted while the cascade waits all run, in
// order, before its reply arrives. The cascade then completes.
#[tokio::test]
async fn commands_run_while_a_peer_lock_request_awaits_its_cascade() {
    let (net, _) = listening(false).await;
    let (mut owner, owner_addr) = listening(false).await;
    let (mut child, child_addr) = listening(false).await;
    let mut runtime = runtime_on(Some(net)).await;
    let c = symbol(&mut runtime, "c");
    let k = symbol(&mut runtime, "k");
    runtime.with(|m| {
        m.remote_services
            .insert(c, Address::new(format!("{}/c", child_addr.0)))
    });
    let handle = runtime.handle();
    let tid = runtime.with(|m| TxnId::new(m.node_id));
    handle
        .deliver(message(MeerkatMessage::LockRequest {
            request_id: 903,
            txn_id: tid.clone(),
            services: HashMap::from([(
                "c".into(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::new(),
                    writes: HashSet::from(["x".into()]),
                },
            )]),
            reply_to: owner_addr.0.clone(),
        }))
        .unwrap();
    let script = async {
        let MeerkatMessage::LockRequest { request_id, .. } = receive(&mut child).await else {
            panic!("cascaded request")
        };
        // Each depends on the one before, so they must run in order
        let statement = |stmt| Command::Statements {
            service: Symbol::empty(),
            statements: vec![stmt],
        };
        let k_plus_one = Expr::Binop {
            op: crate::runtime::ast::BinOp::Add,
            expr1: Box::new(Expr::Variable { name: k }),
            expr2: Box::new(literal(1)),
        };
        let commands = [
            statement(ActionStmt::Let {
                name: k,
                ty: None,
                expr: literal(1),
            }),
            statement(ActionStmt::Let {
                name: k,
                ty: None,
                expr: k_plus_one,
            }),
            statement(ActionStmt::Expr(Expr::Variable { name: k })),
        ];
        let replies: Vec<_> = commands
            .into_iter()
            .map(|command| handle.submit(1, command).unwrap())
            .collect();
        let mut results = Vec::new();
        for reply in replies {
            results.push(reply.await.unwrap().unwrap());
        }
        assert_eq!(results, [vec![], vec![], vec![Value::Int { val: 2 }]]);
        handle
            .deliver(message(MeerkatMessage::LockResponse {
                request_id,
                txn_id: tid,
                success: true,
                error: None,
            }))
            .unwrap();
        receive_reply(&mut owner).await
    };
    let granted = tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(script))
        .await
        .unwrap();
    assert!(
        matches!(
            granted,
            MeerkatMessage::LockResponse {
                request_id: 903,
                success: true,
                ..
            }
        ),
        "{granted:?}"
    );
}

// Due maintenance comes before queued work: the loop sends keepalives before
// it takes the next command. An idle node, serving no request, has no
// maintenance due at all.
#[tokio::test(start_paused = true)]
async fn due_maintenance_precedes_queued_commands() {
    let mut runtime = runtime().await;
    let reply = runtime.handle().submit(1, expression(1)).unwrap();
    tokio::time::advance(KEEPALIVE_INTERVAL).await;
    assert!(
        runtime.with(|m| m.maintenance_due()).is_none(),
        "nothing to keep alive"
    );
    runtime.with(|m| m.start_serving("", 1));
    let due = runtime.with(|m| m.maintenance_due());
    assert!(due.is_some_and(|at| at <= TimerInstant::now()));
    let event = runtime.state.next().await;
    assert!(
        matches!(event, Event::Maintenance),
        "the queued command came first"
    );
    runtime.state.handle(event);
    let due = runtime.with(|m| m.maintenance_due());
    assert!(due.is_some_and(|at| at > TimerInstant::now()), "not done");
    assert_eq!(
        runtime.serve_until(reply).await.unwrap().unwrap(),
        vec![Value::Int { val: 1 }]
    );
}

/// A runtime whose service `s` gets a def of `remote.current` from `update`.
/// The returned peer owns `remote`, so the def has no first value until the
/// peer answers its subscription
async fn awaiting_first_value() -> (Runtime, NetworkActor, Stmt) {
    let (net, _) = listening(false).await;
    let (peer, peer_addr) = listening(false).await;
    let mut node = Node::new();
    node.unified_ast = parse_string(
        "service remote { var input = 20; pub def current = input; }
        service s { var x = 0; }",
        &mut node.interner,
    )
    .unwrap();
    node.static_checks().unwrap();
    let s = node.interner.insert("s");
    let local: Vec<_> = node
        .unified_ast
        .iter()
        .filter(|stmt| matches!(stmt, Stmt::Service { name, .. } if *name == s))
        .cloned()
        .collect();
    let remote = format!("{}/remote", peer_addr.0);
    let remote = HashMap::from([("remote".to_string(), remote)]);
    let mut runtime = node
        .on_runtime_startup(true, Some(net), remote, &local)
        .await
        .unwrap();
    let source = "update s { pub def d = remote.current; }";
    let mut update = runtime.with(|m| parse_string(source, &mut m.interner).unwrap());
    (runtime, peer, update.remove(0))
}

/// The subscription an applied update sends for its new def: its listener
/// service and def, and where to deliver
async fn subscription(peer: &mut NetworkActor) -> (String, String, String) {
    let subscribed = async {
        loop {
            if let MeerkatMessage::RequestUpdates {
                listener_service,
                listener_def,
                reply_to,
                ..
            } = receive(peer).await
            {
                return (listener_service, listener_def, reply_to);
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), subscribed)
        .await
        .expect("an applied update subscribes its new def")
}

fn uninitialized(result: CommandResult) -> bool {
    let Err(EvalError::RuntimeError(error)) = result else {
        return false;
    };
    error.contains("'s.d' has not received consistent inputs yet")
}

/// Hold service `s`'s lock under a transaction of its own, idle as a
/// participant awaiting its decision, returning it and a transaction older
/// than it, which waits for that lock
fn held_service(m: &mut Manager) -> (TxnId, TxnId) {
    let s = m.interner.insert("s");
    let waiter = TxnId::new(m.node_id);
    let holder = TxnId::new(m.node_id);
    let _execution = m.enter_txn(&holder);
    m.lock(&holder, Want::Service(s)).unwrap();
    (holder, waiter)
}

// An update releases its locks before awaiting first values. A request
// waiting for those locks is served while the update waits, without waiting
// for a keepalive tick or another event.
#[tokio::test(start_paused = true)]
async fn first_value_wait_wakes_released_lock_before_sleeping() {
    let mut runtime = runtime().await;
    let [s, x, missing] = runtime.with(|m| ["s", "x", "missing"].map(|n| m.interner.insert(n)));
    let (holder, waiter) = runtime.with(held_service);
    let mut reader = runtime.fork();
    let read_under = waiter.clone();
    runtime.spawn(async move {
        let _ = reader.remote_read_participant(s, x, read_under).await;
    });
    let mut update = runtime.fork();
    let mut probe = runtime.fork();
    let served = runtime
        .serve_until(async move {
            while !update.with(|m| m.waits_for_lock(&waiter)) {
                tokio::task::yield_now().await;
            }
            // As a committed update does: release its locks, then wait
            update.with(|m| {
                m.release_all_locks(&holder);
                m.txns.remove(&holder);
            });
            let wait = update.await_first_values(vec![(s, missing)]);
            tokio::select! {
                _ = wait => panic!("the first value of a missing def arrived"),
                () = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            probe.with(|m| m.services[&s].vars[&x].lock.is_held_by(&waiter))
        })
        .await;
    assert!(
        served,
        "the first-value wait slept without serving the request whose lock was released"
    );
}

/// Connect the runtime's node to `peer`, which owns `remote`, and let the
/// connection's events settle, so later sends to it bring no traffic back
async fn connect(runtime: &mut Runtime, peer: &mut NetworkActor) {
    runtime.with(|m| {
        let remote = m.interner.insert("remote");
        let addr = m.remote_addr(remote).unwrap();
        let ping = MeerkatMessage::Ping {
            content: "connect".into(),
        };
        m.send_oneway(addr, ping);
    });
    tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(receive(peer)))
        .await
        .expect("connect to the peer");
    runtime
        .serve_until(tokio::time::sleep(Duration::from_millis(300)))
        .await;
}

// A missing first value times out with no traffic at all: the wait sleeps
// until its deadline rather than needing an event or a poll to notice it.
// The node is already connected to the peer, so the update's subscription
// brings no connection events back, and the clock is paused only once the
// update's network sends are done.
#[tokio::test]
async fn first_value_wait_times_out_without_traffic() {
    let (mut runtime, mut peer, update) = awaiting_first_value().await;
    connect(&mut runtime, &mut peer).await;
    let handle = runtime.handle();
    let script = async {
        let start = tokio::time::Instant::now();
        let reply = handle.submit(1, Command::Declaration(update)).unwrap();
        subscription(&mut peer).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        tokio::time::pause();
        let result = tokio::time::timeout(2 * FIRST_VALUE_TIMEOUT, reply)
            .await
            .expect("the first-value deadline passed unnoticed")
            .unwrap();
        handle.stop().unwrap();
        (start, result)
    };
    let ((), (start, result)) = tokio::join!(runtime.run(), script);
    assert!(uninitialized(result));
    assert!(start.elapsed() >= FIRST_VALUE_TIMEOUT);
}

// A delivery for the new def completes the update's wait.
#[tokio::test]
async fn first_value_wait_completes_on_delivery() {
    let (runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let script = async {
        let reply = handle.submit(1, Command::Declaration(update)).unwrap();
        let (listener_service, listener_def, reply_to) = subscription(&mut peer).await;
        let delivery = delivery(listener_service, listener_def);
        send(&mut peer, &reply_to, delivery).await;
        let result = reply.await.unwrap();
        handle.stop().unwrap();
        result
    };
    let ((), result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(runtime.run(), script)
    })
    .await
    .expect("the delivery completes the wait");
    assert_eq!(result.unwrap(), Vec::new());
}

/// The peer's delivery of `remote.current` to the subscribed def
fn delivery(listener_service: String, listener_def: String) -> MeerkatMessage {
    MeerkatMessage::Update {
        listener_service,
        listener_def,
        source_service: "remote".into(),
        member: "current".into(),
        value: NetValue::Int { val: 20 },
        clock: vec![ClockEntry {
            service: "remote".into(),
            member: "input".into(),
            counter: 1,
        }],
        sources: Some(vec![("remote".into(), "input".into())]),
    }
}

// A value delivered just before the deadline still counts: the wait
// completes as it arrives, with the clock paused, rather than timing out.
#[tokio::test]
async fn first_value_delivered_just_before_the_deadline_completes_the_wait() {
    let (runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let script = async {
        let mut reply = handle.submit(1, Command::Declaration(update)).unwrap();
        let (listener_service, listener_def, _) = subscription(&mut peer).await;
        tokio::time::pause();
        // Real time passed since the deadline was set, before the pause
        tokio::time::advance(FIRST_VALUE_TIMEOUT - Duration::from_secs(2)).await;
        assert!(reply.try_recv().is_err(), "the wait ended early");
        let delivery = delivery(listener_service, listener_def);
        handle.deliver(message(delivery)).unwrap();
        let result = reply.await.unwrap();
        handle.stop().unwrap();
        result
    };
    let ((), result) = tokio::join!(runtime.run(), script);
    assert_eq!(result.unwrap(), Vec::new());
}

// A value already queued when the deadline passes still counts: the held
// update takes the events queued then, in one bounded pass, before it is
// answered as timed out. The runtime is not driven while the delivery is
// queued and the deadline passes, so both are there when it next runs.
#[tokio::test]
async fn first_value_queued_at_deadline_completes_the_wait() {
    let (mut runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let reply = handle.submit(1, Command::Declaration(update)).unwrap();
    let (listener_service, listener_def, _) = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.serve_until(subscription(&mut peer)),
    )
    .await
    .unwrap();
    let mut view = runtime.fork();
    let held = async {
        while view.with(|m| m.admitted_updates.is_empty()) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(held))
        .await
        .unwrap();
    tokio::time::pause();
    handle
        .deliver(message(delivery(listener_service, listener_def)))
        .unwrap();
    tokio::time::advance(FIRST_VALUE_TIMEOUT).await;
    let result = runtime.serve_until(reply).await.unwrap();
    assert_eq!(result.unwrap(), Vec::new());
}

// A continuously refilled inbox cannot postpone a local first-value deadline:
// a command arrives every simulated second, from another session, and runs
// beside the wait. Each is answered, in order. Shutdown rejects a sessionful
// command still queued behind its session's running one, so their replies
// are awaited before stopping.
#[tokio::test]
async fn refilled_inbox_cannot_postpone_first_value_deadline() {
    let (runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let script = async {
        let mut reply = handle.submit(1, Command::Declaration(update)).unwrap();
        subscription(&mut peer).await;
        tokio::time::pause();
        let mut queued = Vec::new();
        let result = loop {
            if let Ok(result) = reply.try_recv() {
                break result;
            }
            assert!(
                queued.len() < 2 * FIRST_VALUE_TIMEOUT.as_secs() as usize,
                "a refilled inbox postponed the deadline"
            );
            let n = queued.len() as i32;
            queued.push(handle.submit(2, expression(n)).unwrap());
            tokio::time::advance(Duration::from_secs(1)).await;
        };
        let mut values = Vec::new();
        for reply in queued {
            values.push(reply.await.unwrap());
        }
        handle.stop().unwrap();
        (result, values)
    };
    let ((), (result, values)) = tokio::join!(runtime.run(), script);
    assert!(uninitialized(result));
    for (n, value) in values.into_iter().enumerate() {
        let val = n as i32;
        assert_eq!(value.unwrap(), vec![Value::Int { val }]);
    }
}

// The runtime parses REPL input with its own interner and runs it statement by
// statement, each committing separately; a failure does not stop the rest.
// Results come back in order, then the prompt.
#[tokio::test]
async fn repl_input_commits_each_statement_in_order() {
    let input = r"
        service s {
            var n = 0;
            var unrelated = 0;
            var x = 0;
            pub def bump = action { x = x + 1; };
        }
        @test(s) { n = 3; unrelated = 4; }
        watch s.unrelated;
        let t = s.n; do s.bump;
        for i in 0..2 {
            do s.bump;
            assert(i == 0);
        }
        t + s.x;
    ";
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    let result = execute(&mut runtime, 0, Command::Input(input.into())).await;
    assert_eq!(result.unwrap(), Vec::new());
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    loop {
        match outputs
            .try_recv()
            .expect("a prompt ends the input's outputs")
        {
            Output::Line(line) => lines.push(line),
            Output::Error(error) => errors.push(error),
            Output::Prompt { incomplete } => {
                assert!(!incomplete);
                break;
            }
        }
    }
    assert_eq!(errors, ["Error: Assertion failed: i == 0"]);
    assert_eq!(lines.last().map(String::as_str), Some("4"));

    // The first bump inherited the let's read. The separate @test block
    // and watch did not add unrelated to its clock.
    runtime.with(|manager| {
        let s = manager.interner.insert("s");
        let n = manager.interner.insert("n");
        let x = manager.interner.insert("x");
        assert_eq!(
            manager.services[&s].vars[&x].vector_clock,
            VClock::from([((s, n), 1), ((s, x), 1)])
        );
    });
}

// An incomplete statement runs nothing; its frontend resubmits it whole with
// the next line, and only then does it run.
#[tokio::test]
async fn incomplete_input_runs_once_completed() {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    let partial = "service t {\n";
    execute(&mut runtime, 0, Command::Input(partial.into()))
        .await
        .unwrap();
    assert_eq!(
        outputs.try_recv().unwrap(),
        Output::Prompt { incomplete: true }
    );
    let t = symbol(&mut runtime, "t");
    assert!(!runtime.with(|m| m.services.contains_key(&t)));
    let whole = format!("{partial}var x = 1; }}\n");
    execute(&mut runtime, 0, Command::Input(whole))
        .await
        .unwrap();
    assert_eq!(
        outputs.try_recv().unwrap(),
        Output::Line("Service 't' loaded.".into())
    );
    assert_eq!(
        outputs.try_recv().unwrap(),
        Output::Prompt { incomplete: false }
    );
}

// A watch shows each change as it happens, with no further input from its
// session; shutdown closes the session's output.
#[tokio::test]
async fn watches_update_without_input_until_shutdown() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut runtime = runtime().await;
            let s = symbol(&mut runtime, "s");
            let x = symbol(&mut runtime, "x");
            let mut outputs = runtime.attach(0);
            let handle = runtime.handle();
            let driver = tokio::task::spawn_local(runtime.run());
            let watch = Command::Input("watch s.x;\n".into());
            handle.submit(0, watch).unwrap().await.unwrap().unwrap();
            assert_eq!(
                outputs.recv().await,
                Some(Output::Line("Watching: s.x (current value: 0)".into()))
            );
            assert_eq!(
                outputs.recv().await,
                Some(Output::Prompt { incomplete: false })
            );
            let assign = Command::Action {
                service: s,
                statements: vec![ActionStmt::Assign {
                    name: x,
                    expr: literal(7),
                }],
                env: vec![],
            };
            handle.submit(1, assign).unwrap().await.unwrap().unwrap();
            assert_eq!(
                outputs.recv().await,
                Some(Output::Line("[watch] s.x: 0 => 7".into()))
            );
            handle.stop().unwrap();
            driver.await.unwrap();
            assert_eq!(outputs.recv().await, None);
        })
        .await;
}

// Shutdown starts no command, but first answers the decision a participant
// transaction is waiting for. Then the network finishes that reply and closes:
// its listener is gone once `run` returns.
#[tokio::test]
async fn shutdown_drains_participants_then_closes_the_network() {
    let (net, address) = listening(false).await;
    let (mut originator, originator_addr) = listening(false).await;
    let mut runtime = runtime_on(Some(net)).await;
    let tid = TxnId::new(999);
    runtime.with(|m| {
        m.txns
            .insert(tid.clone(), TxnEntry::new(Transaction::new(tid.clone())))
    });
    let handle = runtime.handle();
    handle.stop().unwrap();
    let rejected = handle.submit(1, expression(1)).unwrap();
    handle
        .deliver(message(MeerkatMessage::Commit {
            request_id: 903,
            txn_id: tid,
            clock: vec![],
            reply_to: originator_addr.0,
        }))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), runtime.run())
        .await
        .expect("shutdown did not finish");
    assert!(rejected.await.unwrap().is_err());
    let reply = tokio::time::timeout(Duration::from_secs(2), receive_reply(&mut originator))
        .await
        .expect("the participant's decision went unanswered");
    assert!(matches!(
        reply,
        MeerkatMessage::CommitResponse {
            request_id: 903,
            success: true,
            ..
        }
    ));
    let port = address
        .0
        .split("/tcp/")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let socket = format!("127.0.0.1:{port}").parse().unwrap();
    let error = std::net::TcpStream::connect_timeout(&socket, Duration::from_secs(1))
        .expect_err("the shut-down node still listens");
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
}

// A running command waiting for a lock that is never released, as a
// participant's whose originator never decides, does not keep shutdown from
// finishing: past the commands' deadline its wait ends with an error.
#[tokio::test]
async fn shutdown_ends_a_command_waiting_for_a_lock() {
    let mut runtime = runtime().await;
    let [s, x] = runtime.with(|m| ["s", "x"].map(|n| m.interner.insert(n)));
    let holder = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    runtime.with(|m| {
        let _execution = m.enter_txn(&holder);
        m.lock(&holder, Want::Write(s, x, false)).unwrap();
    });
    let handle = runtime.handle();
    let read = Command::Statements {
        service: s,
        statements: vec![ActionStmt::Expr(Expr::Variable { name: x })],
    };
    let reply = handle.submit(1, read).unwrap();
    handle.stop().unwrap();
    tokio::time::pause();
    let mut run = Box::pin(runtime.run());
    while futures::poll!(run.as_mut()).is_pending() {
        tokio::time::advance(REPLY_TIMEOUT).await;
    }
    tokio::time::resume();
    assert!(reply.await.unwrap().is_err());
}

// A request still waiting for its lock when shutdown gives up waiting is
// refused rather than left to time out at its originator.
#[tokio::test]
async fn shutdown_refuses_requests_still_waiting() {
    let (net, _) = listening(false).await;
    let (mut originator, originator_addr) = listening(false).await;
    let mut runtime = runtime_on(Some(net)).await;
    let (_, waiter) = runtime.with(held_service);
    let handle = runtime.handle();
    handle
        .deliver(message(MeerkatMessage::LookupRequest {
            request_id: 77,
            service: "s".into(),
            member: "x".into(),
            reply_to: originator_addr.0,
            txn_id: Some(waiter),
        }))
        .unwrap();
    handle.stop().unwrap();
    tokio::time::pause();
    let mut run = Box::pin(runtime.run());
    assert!(futures::poll!(run.as_mut()).is_pending());
    tokio::time::advance(REPLY_TIMEOUT).await;
    tokio::time::resume();
    run.await;
    let reply = tokio::time::timeout(Duration::from_secs(2), receive_reply(&mut originator))
        .await
        .expect("the waiting request went unanswered");
    assert!(matches!(
        reply,
        MeerkatMessage::LookupError { request_id: 77, .. }
    ));
}

// Shutdown drains what peers are owed but starts nothing new. A participant
// awaiting its decision keeps the drain open; a fresh lookup arriving then is
// refused instead of served.
#[tokio::test]
async fn shutdown_refuses_new_work_while_draining() {
    let (net, _) = listening(false).await;
    let (mut originator, originator_addr) = listening(false).await;
    let mut runtime = runtime_on(Some(net)).await;
    let write = runtime.with(|m| {
        held_service(m);
        let x = m.interner.insert("x");
        crate::net::codec::encode_action_stmt(
            &ActionStmt::Assign {
                name: x,
                expr: literal(5),
            },
            &m.interner,
        )
        .unwrap()
    });
    let handle = runtime.handle();
    handle.stop().unwrap();
    handle
        .deliver(message(MeerkatMessage::LookupRequest {
            request_id: 78,
            service: "s".into(),
            member: "x".into(),
            reply_to: originator_addr.0.clone(),
            txn_id: None,
        }))
        .unwrap();
    // The case the review raised: a standalone action would commit a write
    handle
        .deliver(message(MeerkatMessage::ActionRequest {
            request_id: 79,
            service: "s".into(),
            stmts: vec![write],
            env: vec![],
            reply_to: originator_addr.0,
            txn_id: None,
        }))
        .unwrap();
    tokio::time::pause();
    let mut run = Box::pin(runtime.run());
    assert!(futures::poll!(run.as_mut()).is_pending());
    tokio::time::advance(REPLY_TIMEOUT).await;
    tokio::time::resume();
    run.await;
    // The refusals travel on separate streams, so either may arrive first
    let mut lookup = None;
    let mut action = None;
    while lookup.is_none() || action.is_none() {
        let reply = tokio::time::timeout(Duration::from_secs(2), receive_reply(&mut originator))
            .await
            .expect("a new request went unanswered");
        match reply {
            MeerkatMessage::LookupError {
                request_id: 78,
                error,
            } => lookup = Some(error),
            MeerkatMessage::ActionResponse {
                request_id: 79,
                success: false,
                error,
                ..
            } => action = error,
            other => panic!("unexpected reply: {other:?}"),
        }
    }
    assert!(lookup.unwrap().contains("shutting down"));
    assert!(action.unwrap().contains("shutting down"));
}

// A file-backed session activates only the -i services its program reaches.
// An unused URL stays configured for a later `import` and cannot claim a
// service name the session goes on to declare.
#[tokio::test]
async fn file_session_leaves_unused_urls_inactive() {
    let mut manager = Manager::default();
    let ast = parse_string("service a { var y = 1; }", &mut manager.interner).unwrap();
    let mut runtime = Runtime::new(manager)
        .bootstrap(
            0,
            Command::Imports {
                ast: ast.clone(),
                imports: Vec::new(),
                program: ast,
                remotes: HashMap::from([("s".into(), "/ip4/127.0.0.1/tcp/1/s".into())]),
            },
        )
        .await
        .unwrap();
    let s = symbol(&mut runtime, "s");
    assert!(!runtime.with(|m| m.remote_services.contains_key(&s)));
    let mut outputs = runtime.attach(0);
    execute(
        &mut runtime,
        0,
        Command::Input("service s { var x = 1; } s.x;".into()),
    )
    .await
    .unwrap();
    assert_eq!(
        outputs.try_recv().unwrap(),
        Output::Line("Service 's' loaded.".into())
    );
    assert_eq!(outputs.try_recv().unwrap(), Output::Line("1".into()));
}

// Embedded `Statements` commit one by one, so watches see each change, as
// they do for REPL input.
#[tokio::test]
async fn watch_reports_each_embedded_statement() {
    let mut runtime = runtime().await;
    let mut outputs = runtime.attach(0);
    let s = symbol(&mut runtime, "s");
    let x = symbol(&mut runtime, "x");
    execute(
        &mut runtime,
        0,
        Command::Watch(Expr::ServiceAccess {
            service: s,
            member: x,
        }),
    )
    .await
    .unwrap();
    while outputs.try_recv().is_ok() {}
    let set = |n| ActionStmt::Assign {
        name: x,
        expr: literal(n),
    };
    execute(
        &mut runtime,
        0,
        Command::Statements {
            service: s,
            statements: vec![set(1), set(0)],
        },
    )
    .await
    .unwrap();
    let mut shown = Vec::new();
    while let Ok(output) = outputs.try_recv() {
        shown.push(output);
    }
    assert!(
        shown.contains(&Output::Line("[watch] s.x: 0 => 1".into())),
        "{shown:?}"
    );
    assert!(
        shown.contains(&Output::Line("[watch] s.x: 1 => 0".into())),
        "{shown:?}"
    );
}

#[tokio::test]
async fn duplicate_service_preserves_original_and_unused_url_does_not_shadow_it() {
    let mut runtime = Runtime::new(Manager::default()).with_import_urls(HashMap::from([(
        "s".into(),
        "/ip4/127.0.0.1/tcp/1/s".into(),
    )]));
    let mut outputs = runtime.attach(0);
    execute(
        &mut runtime,
        0,
        Command::Input("service s { var x = 7; } service s { var x = 99; } s.x;".into()),
    )
    .await
    .unwrap();
    let s = symbol(&mut runtime, "s");
    let x = symbol(&mut runtime, "x");
    assert!(!runtime.with(|m| m.remote_services.contains_key(&s)));
    assert_eq!(
        runtime.with(|m| m.services[&s].vars[&x].value.clone()),
        Value::Int { val: 7 }
    );
    assert!(matches!(outputs.try_recv().unwrap(), Output::Line(_)));
    assert!(
        matches!(outputs.try_recv().unwrap(), Output::Error(e) if e.contains("already exists"))
    );
    assert_eq!(outputs.try_recv().unwrap(), Output::Line("7".into()));
}

#[tokio::test]
async fn watch_recovery_reports_the_same_value_and_later_errors() {
    let mut runtime = runtime().await;
    let mut outputs = runtime.attach(0);
    let s = symbol(&mut runtime, "s");
    let x = symbol(&mut runtime, "x");
    execute(
        &mut runtime,
        0,
        Command::Watch(Expr::ServiceAccess {
            service: s,
            member: x,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(outputs.try_recv().unwrap(), Output::Line(_)));
    for _ in 0..2 {
        let value = runtime.with(|m| m.services.get_mut(&s).unwrap().vars.remove(&x).unwrap());
        runtime.state.check_watches();
        assert!(matches!(outputs.try_recv().unwrap(), Output::Error(_)));
        runtime.state.check_watches();
        assert!(
            outputs.try_recv().is_err(),
            "unchanged errors are suppressed"
        );
        runtime.with(|m| m.services.get_mut(&s).unwrap().vars.insert(x, value));
        runtime.state.check_watches();
        assert!(
            matches!(outputs.try_recv().unwrap(), Output::Line(_)),
            "same value recovered"
        );
        runtime.state.check_watches();
        assert!(outputs.try_recv().is_err());
    }
}

#[tokio::test]
async fn direct_remote_watch_is_rejected_before_lookup() {
    let mut runtime = Runtime::new(Manager::default()).with_import_urls(HashMap::from([(
        "remote".into(),
        "/ip4/127.0.0.1/tcp/1/remote".into(),
    )]));
    let mut outputs = runtime.attach(0);
    execute(
        &mut runtime,
        0,
        Command::Input("import remote watch remote.x;".into()),
    )
    .await
    .unwrap();
    assert!(matches!(outputs.try_recv().unwrap(), Output::Line(s) if s.contains("registered")));
    assert!(
        matches!(outputs.try_recv().unwrap(), Output::Error(s) if s.contains("not supported yet (#317)"))
    );
    assert!(runtime.state.sessions[&0].watches.is_empty());
    // A function the watch calls reads the remote value: refused the same
    // way, before any lookup (the remote address is unreachable)
    let f = symbol(&mut runtime, "f");
    let remote = symbol(&mut runtime, "remote");
    let x = symbol(&mut runtime, "x");
    runtime.state.sessions.get_mut(&0).unwrap().env.push((
        f,
        Value::Closure {
            params: vec![],
            body: Box::new(Expr::ServiceAccess {
                service: remote,
                member: x,
            }),
            env: vec![],
            service_name: Symbol::empty(),
            return_ty: None,
        },
    ));
    let call = Expr::Call {
        func: Box::new(Expr::Variable { name: f }),
        args: vec![],
    };
    let refused = runtime.state.watch(0, call);
    assert!(matches!(refused, Err(EvalError::RuntimeError(m)) if m.contains("#317")));
    assert!(runtime.state.sessions[&0].watches.is_empty());
    // A lexical record with the same name is not a remote service read: name
    // resolution makes `remote.x` a field of it.
    runtime.state.sessions.get_mut(&0).unwrap().env.push((
        remote,
        Value::Record {
            fields: vec![(x, Value::Int { val: 7 })],
        },
    ));
    assert!(runtime
        .state
        .watch(
            0,
            Expr::FieldAccess {
                record: Box::new(Expr::Variable { name: remote }),
                field: x,
            }
        )
        .unwrap()
        .contains("current value: 7"));
}

// Statements on one input line commit separately, so a watch shows each
// change, even one the next statement undoes.
#[tokio::test]
async fn watch_reports_each_statement_of_one_input() {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    execute(
        &mut runtime,
        0,
        Command::Input(
            "service s { var x = 0; pub def up = action { x = 1; }; pub def down = action { x = 0; }; } watch s.x;"
                .into(),
        ),
    )
    .await
    .unwrap();
    while outputs.try_recv().is_ok() {}
    execute(
        &mut runtime,
        0,
        Command::Input("do s.up; do s.down;".into()),
    )
    .await
    .unwrap();
    let mut shown = Vec::new();
    while let Ok(output) = outputs.try_recv() {
        shown.push(output);
    }
    assert!(
        shown.contains(&Output::Line("[watch] s.x: 0 => 1".into())),
        "{shown:?}"
    );
    assert!(
        shown.contains(&Output::Line("[watch] s.x: 1 => 0".into())),
        "{shown:?}"
    );
}

// #125: watching a local def reports its recomputation, not just incoming Updates.
#[tokio::test]
async fn watch_reports_local_def_recomputed_by_peer_action() {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    execute(&mut runtime, 0, Command::Input(
        "service s { var x = 0; pub def twice = x * 2; pub def bump = action { x = x + 1; }; } watch s.twice;".into()
    )).await.unwrap();
    while outputs.try_recv().is_ok() {}
    let stmt = runtime.with(|m| {
        crate::net::codec::encode_action_stmt(
            &ActionStmt::Assign {
                name: m.interner.insert("x"),
                expr: literal(1),
            },
            &m.interner,
        )
        .unwrap()
    });
    runtime
        .handle()
        .deliver(message(MeerkatMessage::ActionRequest {
            request_id: 1,
            service: "s".into(),
            stmts: vec![stmt],
            env: vec![],
            reply_to: String::new(),
            txn_id: None,
        }))
        .unwrap();
    let shown = tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(outputs.recv()))
        .await
        .expect("the peer's action changed no watch");
    assert_eq!(shown, Some(Output::Line("[watch] s.twice: 0 => 2".into())));
}

fn int(n: i32) -> Observed {
    Ok(Value::Int { val: n })
}

// An observer is sent the current value, then each change as the commit that
// makes it is handled, with nothing polling: an action's, a peer's, and a
// recompute's. An unchanged value sends nothing; shutdown closes it.
#[tokio::test]
async fn observer_receives_each_change_until_shutdown() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut runtime = Runtime::new(Manager::default());
            execute(
                &mut runtime,
                0,
                Command::Input("service s { var x = 0; pub def twice = x * 2; }".into()),
            )
            .await
            .unwrap();
            let s = symbol(&mut runtime, "s");
            let x = symbol(&mut runtime, "x");
            let twice = symbol(&mut runtime, "twice");
            let mut observed = runtime
                .observe(Expr::ServiceAccess {
                    service: s,
                    member: twice,
                })
                .unwrap();
            assert_eq!(observed.next().now_or_never(), Some(Some(int(0))));
            let handle = runtime.handle();
            let driver = tokio::task::spawn_local(runtime.run());
            let assign = |n| Command::Action {
                service: s,
                statements: vec![ActionStmt::Assign {
                    name: x,
                    expr: literal(n),
                }],
                env: vec![],
            };
            handle.submit(1, assign(3)).unwrap().await.unwrap().unwrap();
            assert_eq!(observed.next().await, Some(int(6)));
            // The same value again sends nothing; the next change does. The
            // channel keeps only the newest value, so look before the next
            // change could replace a spurious one
            handle.submit(1, assign(3)).unwrap().await.unwrap().unwrap();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(observed.next().now_or_never(), None);
            handle.submit(1, assign(4)).unwrap().await.unwrap().unwrap();
            assert_eq!(observed.next().await, Some(int(8)));
            handle.stop().unwrap();
            driver.await.unwrap();
            assert_eq!(observed.next().await, None);
        })
        .await;
}

// A peer's action changes what is observed, as for a watch (#125)
#[tokio::test]
async fn observer_receives_a_change_a_peer_makes() {
    let mut runtime = Runtime::new(Manager::default());
    execute(
        &mut runtime,
        0,
        Command::Input("service s { var x = 0; pub def twice = x * 2; }".into()),
    )
    .await
    .unwrap();
    let s = symbol(&mut runtime, "s");
    let twice = symbol(&mut runtime, "twice");
    let mut observed = runtime
        .observe(Expr::ServiceAccess {
            service: s,
            member: twice,
        })
        .unwrap();
    assert_eq!(observed.next().now_or_never(), Some(Some(int(0))));
    let stmt = runtime.with(|m| {
        crate::net::codec::encode_action_stmt(
            &ActionStmt::Assign {
                name: m.interner.insert("x"),
                expr: literal(1),
            },
            &m.interner,
        )
        .unwrap()
    });
    runtime
        .handle()
        .deliver(message(MeerkatMessage::ActionRequest {
            request_id: 1,
            service: "s".into(),
            stmts: vec![stmt],
            env: vec![],
            reply_to: String::new(),
            txn_id: None,
        }))
        .unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(observed.next()))
        .await
        .expect("the peer's action sent the observer nothing");
    assert_eq!(seen, Some(int(2)));
}

// An expression that cannot be evaluated yet is sent its error, then its value
// once it has one. Reading a remote service is refused, as for a watch, and a
// dropped receiver stops being checked.
#[tokio::test]
async fn observer_reports_errors_refuses_remote_reads_and_stops_when_dropped() {
    let mut runtime = Runtime::new(Manager::default()).with_import_urls(HashMap::from([(
        "remote".into(),
        "/ip4/127.0.0.1/tcp/1/remote".into(),
    )]));
    let s = symbol(&mut runtime, "s");
    let x = symbol(&mut runtime, "x");
    let read_x = Expr::ServiceAccess {
        service: s,
        member: x,
    };
    let mut observed = runtime.observe(read_x.clone()).unwrap();
    assert!(matches!(observed.next().now_or_never(), Some(Some(Err(_)))));
    execute(
        &mut runtime,
        0,
        Command::Input("service s { var x = 5; }".into()),
    )
    .await
    .unwrap();
    assert_eq!(observed.next().now_or_never(), Some(Some(int(5))));
    // Nothing newer: the reader waits
    assert_eq!(observed.next().now_or_never(), None);
    // Values not yet read are replaced by newer ones: the reader sees only
    // the latest
    for n in [6, 7, 8] {
        let assign = Command::Action {
            service: s,
            statements: vec![ActionStmt::Assign {
                name: x,
                expr: literal(n),
            }],
            env: vec![],
        };
        execute(&mut runtime, 1, assign).await.unwrap();
    }
    assert_eq!(observed.next().now_or_never(), Some(Some(int(8))));

    execute(&mut runtime, 0, Command::Input("import remote".into()))
        .await
        .unwrap();
    let remote = symbol(&mut runtime, "remote");
    let refused = runtime.observe(Expr::ServiceAccess {
        service: remote,
        member: x,
    });
    assert!(matches!(refused, Err(EvalError::RuntimeError(m)) if m.contains("#317")));
    assert_eq!(runtime.state.observers.len(), 1);

    // A dropped receiver is not evaluated again: an observer whose
    // expression is now an error would otherwise be evaluated to find that
    drop(observed);
    runtime.state.observers[0].expr = Expr::Variable {
        name: symbol(&mut runtime, "unbound"),
    };
    let last = runtime.state.observers[0].sink.borrow().clone();
    assert!(!runtime.state.observers[0].check(&Manager::default()));
    assert_eq!(
        *runtime.state.observers[0].sink.borrow(),
        last,
        "evaluated after drop"
    );
    runtime.state.check_watches();
    assert!(runtime.state.observers.is_empty());
}

// Observing one def shows only values its glitch-free evaluation committed:
// while a var is ahead of the defs computed from it, the def keeps its last
// consistent value, though an observer of the var alone sees it move. A
// frontend renders one def for this reason (see `Runtime::observe`)
#[tokio::test]
async fn observing_a_def_sees_only_its_consistent_values() {
    let mut runtime = Runtime::new(Manager::default());
    execute(
        &mut runtime,
        0,
        Command::Input(
            "service s { var x = 1; pub def twice = x * 2; pub def html = (<p>{x}:{twice}</p>); }"
                .into(),
        ),
    )
    .await
    .unwrap();
    let [s, x, html] = ["s", "x", "html"].map(|name| symbol(&mut runtime, name));
    let page = |text: &str| Some(Some(Ok(Value::Html(Html::from_rendered(text.into())))));
    let mut observed_html = runtime
        .observe(Expr::ServiceAccess {
            service: s,
            member: html,
        })
        .unwrap();
    let mut observed_x = runtime
        .observe(Expr::ServiceAccess {
            service: s,
            member: x,
        })
        .unwrap();
    assert_eq!(observed_html.next().now_or_never(), page("<p>1:2</p>"));
    assert_eq!(observed_x.next().now_or_never(), Some(Some(int(1))));

    // As between a distributed commit's local install and its propagation:
    // x moves ahead, with a newer clock, and nothing is recomputed yet
    runtime.with(|m| {
        let var = m.services.get_mut(&s).unwrap().vars.get_mut(&x).unwrap();
        var.value = Value::Int { val: 2 };
        *var.vector_clock.entry((s, x)).or_default() += 1;
    });
    runtime.state.check_watches();
    assert_eq!(observed_x.next().now_or_never(), Some(Some(int(2))));
    assert_eq!(
        observed_html.next().now_or_never(),
        None,
        "the page keeps its stored value, not one mixing x = 2 with twice = 2"
    );

    // A committed change propagates, and the page moves to a consistent value
    let assign = Command::Action {
        service: s,
        statements: vec![ActionStmt::Assign {
            name: x,
            expr: literal(3),
        }],
        env: vec![],
    };
    execute(&mut runtime, 1, assign).await.unwrap();
    assert_eq!(observed_html.next().now_or_never(), page("<p>3:6</p>"));
}

#[tokio::test]
async fn repl_and_watch_resolve_record_field_names() {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    execute(
        &mut runtime,
        0,
        Command::Input(
            concat!(
                "service b { table t { id: int, title: string, }; ",
                "pub def open = map (m in t where true) { id: m.id, title: m.title }; ",
                "pub def add = action { insert {1, \"fix lamp\"} into t }; }\n",
                "watch b.open;\n",
                "@test(b) { do add; }\n",
                "b.open;\n",
            )
            .into(),
        ),
    )
    .await
    .unwrap();

    let mut lines = Vec::new();
    while let Ok(output) = outputs.try_recv() {
        if let Output::Line(line) = output {
            lines.push(line);
        }
    }

    assert!(
        lines.contains(&"Watching: b.open (current value: [])".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"[watch] b.open: [] => [{id: 1, title: \"fix lamp\"}]".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"[{id: 1, title: \"fix lamp\"}]".to_string()),
        "{lines:?}"
    );
}

#[tokio::test]
async fn watch_is_nonblocking_local_and_rejects_remote_in_helpers() {
    let mut runtime = Runtime::new(Manager::default()).with_import_urls(HashMap::from([(
        "remote".into(),
        "/ip4/127.0.0.1/tcp/1/remote".into(),
    )]));
    let _outputs = runtime.attach(0);
    execute(
        &mut runtime,
        0,
        Command::Input("import remote\nservice s { var x = 42; }\n".into()),
    )
    .await
    .unwrap();

    // Hold a foreign write lock on s.x: watches observe stored local values
    // without acquiring locks.
    let s = symbol(&mut runtime, "s");
    let x = symbol(&mut runtime, "x");
    let remote = symbol(&mut runtime, "remote");
    let k = symbol(&mut runtime, "k");
    let blocker = crate::runtime::txn::TxnId {
        timestamp: 1,
        node_id: 1,
        iteration: 0,
    };
    runtime.with(|m| {
        m.services
            .get_mut(&s)
            .unwrap()
            .vars
            .get_mut(&x)
            .unwrap()
            .lock = crate::runtime::txn::VarLock::WriteLocked(blocker)
    });

    let line = runtime
        .state
        .watch(
            0,
            Expr::ServiceAccess {
                service: s,
                member: x,
            },
        )
        .unwrap();
    assert!(line.contains("current value: 42"), "{line}");

    // A remote read nested inside a record tuple is rejected synchronously (#317).
    let remote_in_tuple = Expr::Tuple {
        val: vec![Expr::KeyVal {
            name: k,
            value: Box::new(Expr::ServiceAccess {
                service: remote,
                member: x,
            }),
        }],
    };
    let refused = runtime.state.watch(0, remote_in_tuple);
    assert!(matches!(refused, Err(EvalError::RuntimeError(m)) if m.contains("#317")));
    assert_eq!(runtime.state.sessions[&0].watches.len(), 1);

    // A function from another node names services by identity: a service
    // hosted here is watched all the same, another node's is refused
    let own = runtime.with(|m| {
        let mut own = s;
        m.name_service(&mut own).map(|()| own).unwrap()
    });
    let other = runtime.with(|m| m.interner.insert_service("/ip4/127.0.0.1/p2p/other/s"));
    let access = |service| Expr::ServiceAccess { service, member: x };
    let line = runtime.state.watch(0, access(own)).unwrap();
    assert!(line.contains("current value: 42"), "{line}");
    let refused = runtime.state.watch(0, access(other));
    assert!(matches!(refused, Err(EvalError::RuntimeError(m)) if m.contains("#317")));
}

/// A task that panics, perhaps inside `with`, may leave the `Manager`
/// half-mutated: the runtime stops rather than serve it, whether the task is
/// the runtime's own or an embedder's
#[tokio::test]
async fn a_panicking_task_stops_the_runtime() {
    use futures::FutureExt;
    for embedder in [false, true] {
        let mut runtime = runtime().await;
        let mut handle = runtime.fork();
        let task = async move {
            handle.with(|m| {
                m.interner.insert("half-done");
                panic!("a task's mutation failed");
            })
        };
        if embedder {
            runtime.spawn(task);
        } else {
            // As the loop spawns its work: inside the runtime's `LocalSet`
            let Runtime { local_set, state } = &mut runtime;
            local_set
                .run_until(async {
                    state.spawn(async move {
                        task.await;
                        Finished::Work
                    })
                })
                .await;
        }
        let serving = runtime.serve_until(std::future::pending::<()>());
        let stopped = tokio::time::timeout(
            Duration::from_secs(5),
            std::panic::AssertUnwindSafe(serving).catch_unwind(),
        )
        .await
        .expect("the runtime kept serving after the panic");
        assert!(stopped.is_err());
    }
}

/// Once a task has panicked inside `with`, no other task reaches the
/// `Manager` it may have left half-mutated, even one that runs before the
/// loop raises the panic
#[tokio::test]
async fn no_task_reaches_the_manager_after_a_panic_inside_with() {
    use futures::FutureExt;
    let mut runtime = runtime().await;
    let (mut first, mut second) = (runtime.fork(), runtime.fork());
    let reached = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = reached.clone();
    let (panicked, after) = tokio::sync::oneshot::channel();
    runtime.spawn(async move {
        first.with(|m| {
            m.interner.insert("half-done");
            let _ = panicked.send(());
            panic!("a task's mutation failed");
        });
    });
    runtime.spawn(async move {
        after.await.unwrap();
        second.with(|m| {
            m.interner.insert("after the panic");
            observed.set(true);
        });
    });
    let serving = runtime.serve_until(std::future::pending::<()>());
    let stopped = tokio::time::timeout(
        Duration::from_secs(5),
        std::panic::AssertUnwindSafe(serving).catch_unwind(),
    )
    .await
    .expect("the runtime kept serving after the panic");
    assert!(stopped.is_err());
    assert!(!reached.get(), "a task reached the Manager after the panic");
    // Whichever ran first, any handle now refuses the Manager
    let mut later = runtime.fork();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        later.with(|_| reached.set(true))
    }));
    assert!(refused.is_err() && !reached.get());
}

/// A task that completes what `serve_until` awaits and then panics in the
/// same poll stops the runtime there: the result does not escape first
#[tokio::test]
async fn serve_until_does_not_return_past_a_panic() {
    use futures::FutureExt;
    let mut runtime = runtime().await;
    let (done, until) = tokio::sync::oneshot::channel::<()>();
    runtime.spawn(async move {
        let _ = done.send(());
        panic!("after completing what the caller awaits");
    });
    let returned = std::panic::AssertUnwindSafe(runtime.serve_until(until))
        .catch_unwind()
        .await;
    assert!(returned.is_err(), "{returned:?}");
}

/// The bounded pass at a first-value deadline keeps the stop boundary: a
/// command queued behind the stop is rejected, as it would be without the
/// pass
#[tokio::test]
async fn deadline_pass_keeps_the_stop_boundary() {
    let (mut runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let _held = handle.submit(1, Command::Declaration(update)).unwrap();
    let (listener_service, listener_def, _) = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.serve_until(subscription(&mut peer)),
    )
    .await
    .unwrap();
    let mut view = runtime.fork();
    let held = async {
        while view.with(|m| m.admitted_updates.is_empty()) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(held))
        .await
        .unwrap();
    handle.stop().unwrap();
    let late = handle.submit(2, expression(99)).unwrap();
    handle
        .deliver(message(delivery(listener_service, listener_def)))
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(FIRST_VALUE_TIMEOUT).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), runtime.run())
        .await
        .unwrap();
    let result = late.await.unwrap();
    assert!(
        result.is_err(),
        "a command queued behind the stop ran: {result:?}"
    );
}

/// A held update, its first value queued as its deadline passes, ready for
/// the loop to run: the runtime, not driven meanwhile, returned with the
/// update's reply still to come
async fn first_value_queued_past_deadline() -> (Runtime, CommandReply) {
    let (mut runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let reply = handle.submit(1, Command::Declaration(update)).unwrap();
    let (listener_service, listener_def, _) = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.serve_until(subscription(&mut peer)),
    )
    .await
    .unwrap();
    let mut view = runtime.fork();
    let held = async {
        while view.with(|m| m.admitted_updates.is_empty()) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), runtime.serve_until(held))
        .await
        .unwrap();
    tokio::time::pause();
    handle
        .deliver(message(delivery(listener_service, listener_def)))
        .unwrap();
    tokio::time::advance(FIRST_VALUE_TIMEOUT).await;
    (runtime, reply)
}

/// Only the deadline's maintenance times a held update out, after its
/// bounded pass: handling another event first, as when the deadline passes
/// while the loop handles one, does not
#[tokio::test]
async fn another_event_at_the_deadline_does_not_time_out_a_held_update() {
    let (mut runtime, reply) = first_value_queued_past_deadline().await;
    runtime.state.handle(Event::Changed);
    let result = runtime.serve_until(reply).await.unwrap();
    assert_eq!(result.unwrap(), Vec::new());
}

/// Holding another update at the deadline does not time out the one before
#[tokio::test]
async fn holding_another_update_does_not_time_out_a_held_one() {
    let (mut runtime, reply) = first_value_queued_past_deadline().await;
    drop(runtime.with(|m| m.hold_for_first_values(Vec::new())));
    let result = runtime.serve_until(reply).await.unwrap();
    assert_eq!(result.unwrap(), Vec::new());
}

/// A stop refuses commands as soon as the loop takes it, even before `run`
/// shuts down: one still queued behind its session's running command, and
/// one arriving after the stop. The running command is left to finish
#[tokio::test]
async fn stop_refuses_queued_and_later_commands_at_once() {
    let (mut runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let _running = handle.submit(1, Command::Declaration(update)).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        runtime.serve_until(subscription(&mut peer)),
    )
    .await
    .unwrap();
    let queued = handle.submit(1, expression(1)).unwrap();
    handle.stop().unwrap();
    let later = handle.submit(2, expression(2)).unwrap();
    let refused = tokio::time::timeout(Duration::from_secs(5), async {
        let queued = runtime.serve_until(queued).await.unwrap();
        let later = runtime.serve_until(later).await.unwrap();
        (queued, later)
    })
    .await
    .expect("the stop left them waiting");
    assert!(refused.0.is_err() && refused.1.is_err(), "{refused:?}");
}

/// Runs `input` in a fresh REPL session and returns its lines and errors
async fn repl(input: &str) -> (Vec<String>, Vec<String>) {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    execute(&mut runtime, 0, Command::Input(input.into()))
        .await
        .unwrap();
    let (mut lines, mut errors) = (Vec::new(), Vec::new());
    while let Ok(output) = outputs.try_recv() {
        match output {
            Output::Line(line) => lines.push(line),
            Output::Error(error) => errors.push(error),
            Output::Prompt { .. } => {}
        }
    }
    (lines, errors)
}

// The REPL runs what name resolution produced (#280): a record member read
// inside an action, a closure or a test block is a field access
#[tokio::test]
async fn repl_resolves_record_reads_in_actions_closures_and_tests() {
    let (lines, errors) = repl(concat!(
        "service s { var r = {a: 1, b: 2}; var total = 0; ",
        "pub def act = action { total = total + r.a; }; }\n",
        "@test(s) { do act; assert(total == 1); }\n",
        "let p = {a: 3}; let f = fn () => p.a; f();\n",
    ))
    .await;
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(lines, ["Service 's' loaded.", "@test(s) passed.", "3"]);
}

// A session binding shadows a service in the session's statements, but not
// in a service, which initializes without the session's bindings
#[tokio::test]
async fn repl_resolves_services_without_session_bindings() {
    let (lines, errors) = repl(concat!(
        "service s { var x = 1; } let s = {x: 2}; s.x;\n",
        "service t { var y = s.x; } t.y;\n",
    ))
    .await;
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(
        lines,
        ["Service 's' loaded.", "2", "Service 't' loaded.", "1"]
    );
}

// `update` and `atomic` change a service the session declared (#326). A
// watch shows each new value, and what the update reads is resolved without
// the session's bindings
#[tokio::test]
async fn repl_updates_a_local_service() {
    let (lines, errors) = repl(concat!(
        "service s { var x = 1; pub def d = x + 1; } let x = 40;\n",
        "watch s.d;\n",
        "update s { var x = 5; }\n",
        "atomic { update s { var x = 7; } update s { def d = x * 2; } }\n",
        "s.d;\n",
    ))
    .await;
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(
        lines,
        [
            "Service 's' loaded.",
            "Watching: s.d (current value: 2)",
            "Update applied.",
            "[watch] s.d: 2 => 6",
            "Update applied.",
            "[watch] s.d: 6 => 14",
            "14",
        ]
    );
}

// A rejected update changes nothing and keeps no locks: the session goes on
// to write and update the same member
#[tokio::test]
async fn repl_continues_after_a_rejected_update() {
    let (lines, errors) = repl(concat!(
        "service s { var x: int = 1; pub def ready: bool = x > 0; pub def set = action { x = 2; }; }\n",
        "update s { var x: int = 3; def ready: bool = \"yes\"; }\n",
        "s.x; do s.set; s.x;\n",
        "update missing { var x = 1; }\n",
        "update s { var x: int = 4; } s.x;\n",
    ))
    .await;
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors[0].starts_with("Update error: ")
            && errors[0].contains("expected bool, found string"),
        "{errors:?}"
    );
    assert!(
        errors[1].starts_with("Update error: ") && errors[1].contains("'missing'"),
        "{errors:?}"
    );
    assert_eq!(
        lines,
        ["Service 's' loaded.", "1", "2", "Update applied.", "4"]
    );
}

// An unresolved name fails only its own statement
#[tokio::test]
async fn repl_reports_unknown_names_and_keeps_bindings() {
    let (lines, errors) = repl("let p = 1; q; p + 1;").await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("Unknown identifier 'q'"), "{errors:?}");
    assert_eq!(lines, ["2"]);
}

// `import <file>` resolves the file before creating its services. It runs
// none of the file's tests, so a test of a service the file only imports,
// which cannot be resolved here, does not refuse the import
#[tokio::test]
async fn repl_import_resolves_the_file() {
    struct Removed(String);
    impl Drop for Removed {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let name = format!("repl_import_{}", std::process::id());
    let file = Removed(format!("{name}.mkt"));
    std::fs::write(
        &file.0,
        format!(
            "import elsewhere @test(elsewhere) {{ assert(true); }} \
             service {name} {{ var r = {{a: 4}}; var total = 0; \
             pub def act = action {{ total = total + r.a; }}; }}"
        ),
    )
    .unwrap();
    let (lines, errors) = repl(&format!(
        "import {name}\n@test({name}) {{ do act; assert(total == 4); }}\n"
    ))
    .await;
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(
        lines,
        [
            format!("Imported service(s): {name}."),
            format!("@test({name}) passed.")
        ]
    );
}
