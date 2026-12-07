use super::*;
use crate::net::ast::NetValue;
use crate::net::{
    Address, ClockEntry, LockGroup, MeerkatMessage, NetworkActor, NetworkCommand, NetworkReply,
    NodeType,
};
use crate::runtime::ast::Expr;
use crate::runtime::limits::{FIRST_VALUE_TIMEOUT, KEEPALIVE_INTERVAL};
use crate::runtime::manager::ParkedRequest;
use crate::runtime::parser::parse_string;
use crate::runtime::txn::{Transaction, TxnEntry, TxnId, WaitKey};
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

async fn manager() -> Manager {
    let mut node = Node::new();
    node.unified_ast = parse_string("service s { var x = 0; }", &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let ast = node.unified_ast.clone();
    node.on_manager_startup(true, None, HashMap::new(), &ast)
        .await
        .unwrap()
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
fn event(msg: MeerkatMessage) -> Event {
    Event::Network(NetworkEvent::MessageReceived {
        peer: "script".into(),
        msg,
    })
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
async fn send(net: &mut NetworkActor, to: &str, msg: MeerkatMessage) {
    let reply = net
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(to),
            msg,
        })
        .await;
    assert!(matches!(reply, NetworkReply::MessageSent { .. }));
}

// Embedding uses the caller's current-thread executor and the very same step
// function as the background driver. Session state survives separate commands.
#[tokio::test]
async fn embedding_preserves_sessions_and_stops_between_commands() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut manager = manager().await;
            let x = manager.interner.insert("x");
            let service = manager.interner.insert("s");
            let runtime = Runtime::new(manager);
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
            // Losing interest in a result must not cancel committed work.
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
            let read_var = Command::Statements {
                service,
                statements: vec![ActionStmt::Expr(Expr::ServiceAccess { service, member: x })],
            };
            assert_eq!(
                handle.submit(0, read_var).unwrap().await.unwrap().unwrap(),
                vec![Value::Int { val: 7 }]
            );
            handle.stop().unwrap();
            let queued = handle.submit(1, expression(99)).unwrap();
            driver.await.unwrap();
            assert!(queued.await.unwrap().is_err());
            assert!(handle.submit(1, expression(100)).is_err());
        })
        .await;
}

// The remote owner waits for the abort acknowledgement before replying to the
// lookup. A mistakenly served ordinary Commit would be its first response;
// a deferred running Abort would deadlock this handshake.
#[tokio::test]
async fn rpc_defers_commands_and_commits_but_acknowledges_running_abort() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut manager = manager().await;
            let (net, _) = listening(false).await;
            let (mut owner, owner_addr) = listening(false).await;
            manager.network = Some(net);
            let s = manager.interner.insert("s");
            let r = manager.interner.insert("r");
            let x = manager.interner.insert("x");
            manager
                .remote_services
                .insert(r, Address::new(format!("{}/r", owner_addr.0)));
            let mut runtime = Runtime::new(manager);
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
                let before = handle.submit(1, expression(1)).unwrap();
                handle
                    .0
                    .send(event(MeerkatMessage::Commit {
                        request_id: 900,
                        txn_id: TxnId::new(999),
                        clock: vec![],
                        reply_to: owner_addr.0.clone(),
                    }))
                    .unwrap();
                let after = handle.submit(1, expression(2)).unwrap();
                handle
                    .0
                    .send(event(MeerkatMessage::Abort {
                        request_id: 901,
                        txn_id: tid.clone(),
                        reply_to: owner_addr.0.clone(),
                    }))
                    .unwrap();
                assert!(matches!(
                    receive(&mut owner).await,
                    MeerkatMessage::AbortResponse { request_id: 901 }
                ));
                handle
                    .0
                    .send(event(MeerkatMessage::LookupError {
                        request_id,
                        error: "scripted failure".into(),
                    }))
                    .unwrap();
                let MeerkatMessage::Abort { request_id, .. } = receive(&mut owner).await else {
                    panic!("cleanup abort")
                };
                send(
                    &mut owner,
                    &reply_to,
                    MeerkatMessage::AbortResponse { request_id },
                )
                .await;
                (before, after)
            };
            let (_, (mut before, mut after)) =
                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(runtime.step(), script)
                })
                .await
                .unwrap();
            assert!(request.await.unwrap().is_err());
            assert!(matches!(
                before.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                after.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                runtime.manager.deferred_events[0],
                Event::Command(_)
            ));
            assert!(matches!(
                runtime.manager.deferred_events[1],
                Event::Network(NetworkEvent::MessageReceived {
                    msg: MeerkatMessage::Commit { .. },
                    ..
                })
            ));
            assert!(matches!(
                runtime.manager.deferred_events[2],
                Event::Command(_)
            ));
            // New traffic cannot leapfrog the deferred FIFO.
            let mut newest = handle.submit(1, expression(3)).unwrap();
            runtime.step().await;
            assert_eq!(before.await.unwrap().unwrap(), vec![Value::Int { val: 1 }]);
            runtime.step().await;
            assert!(matches!(
                receive(&mut owner).await,
                MeerkatMessage::CommitResponse {
                    request_id: 900,
                    ..
                }
            ));
            runtime.step().await;
            assert_eq!(after.await.unwrap().unwrap(), vec![Value::Int { val: 2 }]);
            let value = loop {
                if let Ok(value) = newest.try_recv() {
                    break value;
                }
                runtime.step().await;
            };
            assert_eq!(value.unwrap(), vec![Value::Int { val: 3 }]);
        })
        .await;
}

// Both transports and nested lock-group RPCs work on the intended native
// executor. The inner pump routes the outer reply before its own response.
#[tokio::test]
async fn localset_tcp_and_websocket_route_replies_during_cascading_callbacks() {
    tokio::task::LocalSet::new()
        .run_until(check_cascading_callbacks())
        .await;
}

async fn check_cascading_callbacks() {
    for ws in [false, true] {
        let (net, _) = listening(ws).await;
        let (_owner, owner_addr) = listening(ws).await;
        let (mut child, child_addr) = listening(ws).await;
        let mut manager = manager().await;
        manager.network = Some(net);
        let c = manager.interner.insert("c");
        manager
            .remote_services
            .insert(c, Address::new(format!("{}/c", child_addr.0)));
        let mut runtime = Runtime::new(manager);
        let handle = runtime.handle();
        let outer = Manager::next_request_id();
        let tid = TxnId::new(runtime.manager.node_id);
        handle
            .0
            .send(event(MeerkatMessage::LockRequest {
                request_id: Manager::next_request_id(),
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
            let MeerkatMessage::LockRequest {
                request_id,
                reply_to,
                ..
            } = receive(&mut child).await
            else {
                panic!("cascaded request")
            };
            // Only the outer replies need controlled inbox order. The inner
            // reply traverses the real transport and runtime ingress forwarder.
            for msg in [
                MeerkatMessage::WaitParked { request_id: outer },
                MeerkatMessage::LookupError {
                    request_id: outer,
                    error: "outer reply".into(),
                },
            ] {
                handle.0.send(event(msg)).unwrap();
            }
            send(
                &mut child,
                &reply_to,
                MeerkatMessage::LockResponse {
                    request_id,
                    txn_id: tid,
                    success: true,
                    error: None,
                },
            )
            .await;
        };
        let request = MeerkatMessage::LookupRequest {
            request_id: outer,
            service: "r".into(),
            member: "x".into(),
            txn_id: None,
            reply_to: String::new(),
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                runtime
                    .manager
                    .send_and_await_reply(owner_addr, request, outer, "timeout".into()),
                script
            )
        })
        .await
        .unwrap();
        assert!(
            matches!(reply.unwrap(), MeerkatMessage::LookupError { request_id, .. } if request_id == outer)
        );
        assert!(runtime.manager.pending_replies.is_empty());
    }
}

// The runtime takes bootstrap's returned events before any fresh ingress, and
// the actor left behind cannot compete for the transferred receiver.
#[tokio::test]
async fn attachment_preserves_bootstrap_events() {
    let (mut net, _) = listening(false).await;
    let mut manager = manager().await;
    let (reply, mut result) = mpsc::unbounded_channel();
    manager.pending_replies.insert(12, reply);
    net.requeue([NetworkEvent::MessageReceived {
        peer: "bootstrap".into(),
        msg: MeerkatMessage::LookupError {
            request_id: 12,
            error: "returned".into(),
        },
    }]);
    manager.network = Some(net);
    let mut runtime = Runtime::new(manager);
    assert!(runtime
        .manager
        .network
        .as_mut()
        .unwrap()
        .recv_event()
        .await
        .is_none());
    runtime.step().await;
    assert!(matches!(
        result.recv().await,
        Some(MeerkatMessage::LookupError { request_id: 12, .. })
    ));
}

#[tokio::test]
async fn stopping_runtime_releases_ingress_tasks() {
    let (net, _) = listening(false).await;
    let mut manager = manager().await;
    manager.network = Some(net);
    let runtime = Runtime::new(manager);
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
    let mut manager = manager().await;
    manager.network = Some(net);
    let runtime = Runtime::new(manager);
    let handle = runtime.handle();
    handle
        .0
        .send(event(MeerkatMessage::Commit {
            request_id: 902,
            txn_id: TxnId::new(999),
            clock: vec![],
            reply_to: address.0,
        }))
        .unwrap();
    handle.stop().unwrap();
    runtime.run().await;
    let reply = tokio::time::timeout(Duration::from_secs(2), receive(&mut originator))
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
    let mut manager = manager().await;
    let (net, _) = listening(false).await;
    let (mut owner, address) = listening(false).await;
    manager.network = Some(net);
    let r = manager.interner.insert("r");
    manager
        .remote_services
        .insert(r, Address::new(format!("{}/r", address.0)));
    let declaration = parse_string("service fresh { var x = r.x; }", &mut manager.interner)
        .unwrap()
        .remove(0);
    let service = manager.interner.insert("fresh");
    let member = manager.interner.insert("x");
    let value =
        crate::net::codec::encode_value(&Value::Int { val: 42 }, &manager.interner).unwrap();
    let runtime = Runtime::new(manager);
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

// A boundary drain (`serve_network_events`, which a first-value wait runs at
// its deadline) has a read budget of the inbox events queued when it starts.
// Here its one event is a lock request whose cascade to `c` waits on an RPC;
// the script queues three commands behind the cascade's reply. The drain must
// leave them for the driver instead of moving every newly submitted command
// into the deferred queue.
#[tokio::test]
async fn boundary_drain_leaves_commands_submitted_while_it_runs() {
    let (net, _) = listening(false).await;
    let (_owner, owner_addr) = listening(false).await;
    let (mut child, child_addr) = listening(false).await;
    let mut manager = manager().await;
    manager.network = Some(net);
    let c = manager.interner.insert("c");
    manager
        .remote_services
        .insert(c, Address::new(format!("{}/c", child_addr.0)));
    let mut runtime = Runtime::new(manager);
    let handle = runtime.handle();
    let tid = TxnId::new(runtime.manager.node_id);
    handle
        .0
        .send(event(MeerkatMessage::LockRequest {
            request_id: Manager::next_request_id(),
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
        handle
            .0
            .send(event(MeerkatMessage::LockResponse {
                request_id,
                txn_id: tid,
                success: true,
                error: None,
            }))
            .unwrap();
        (1..=3)
            .map(|n| handle.submit(1, expression(n)).unwrap())
            .collect::<Vec<_>>()
    };
    let ((), _replies) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(runtime.manager.serve_network_events(), script)
    })
    .await
    .unwrap();
    assert!(runtime.manager.deferred_events.is_empty());
    assert_eq!(runtime.manager.inbox.as_ref().unwrap().rx.len(), 3);
}

// Due maintenance comes before a deferred backlog: the boundary sends
// keepalives first instead of after every deferred command has run. An idle
// node, with nothing parked, has no maintenance due at all.
#[tokio::test(start_paused = true)]
async fn due_maintenance_precedes_deferred_backlog() {
    let mut runtime = Runtime::new(manager().await);
    let handle = runtime.handle();
    let mut result = handle.submit(1, expression(1)).unwrap();
    let Some(command) = runtime.manager.inbox.as_mut().unwrap().rx.recv().await else {
        panic!("submitted command")
    };
    runtime.manager.deferred_events.push_back(command);
    tokio::time::advance(KEEPALIVE_INTERVAL).await;
    assert!(
        !runtime.manager.maintenance_is_due(),
        "nothing to keep alive"
    );
    let s = runtime.manager.interner.insert("s");
    let key = WaitKey::Service(runtime.manager.service_net_id_for_name(s));
    let txn_id = TxnId::new(runtime.manager.node_id);
    runtime.manager.park_request_key(
        key,
        ParkedRequest::Lock {
            request_id: 1,
            reply_to: String::new(),
            txn_id,
            services: HashMap::new(),
        },
    );
    assert!(runtime.manager.maintenance_is_due());
    assert!(runtime.step().await);
    assert_eq!(
        runtime.manager.deferred_events.len(),
        1,
        "backlog ran first"
    );
    assert!(!runtime.manager.maintenance_is_due());
    assert!(runtime.step().await);
    assert_eq!(
        result.try_recv().unwrap().unwrap(),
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
    let mut manager = node
        .on_manager_startup(true, Some(net), remote, &local)
        .await
        .unwrap();
    let source = "update s { pub def d = remote.current; }";
    let mut update = parse_string(source, &mut manager.interner).unwrap();
    (Runtime::new(manager), peer, update.remove(0))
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

// An update releases its locks before awaiting first values. Serve requests
// parked on those locks before sleeping, without waiting for a keepalive tick.
#[tokio::test(start_paused = true)]
async fn first_value_wait_wakes_released_lock_before_sleeping() {
    let mut manager = manager().await;
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    let missing = manager.interner.insert("missing");
    let sid = manager.service_net_id_for_name(s);
    let waiter = TxnId::new(manager.node_id);
    let holder = TxnId::new(manager.node_id);
    let execution = manager.enter_txn(&holder);
    manager.acquire_service_lock(s, &holder).unwrap();
    manager.txn_mut(&holder).service_locked.insert(sid.clone());
    manager.park_request_key(
        WaitKey::Service(sid),
        ParkedRequest::Lookup {
            request_id: 42,
            reply_to: String::new(),
            service: s,
            member: x,
            tid: waiter.clone(),
        },
    );
    manager.release_all_locks(&holder);
    manager.leave_and_remove_txn(&holder, execution);
    let mut runtime = Runtime::new(manager);
    let defs = [(s, missing)];
    let mut wait = Box::pin(runtime.manager.await_first_values(&defs));
    assert!(futures::poll!(wait.as_mut()).is_pending());
    drop(wait);
    assert!(
        runtime.manager.txns.contains_key(&waiter),
        "first-value wait slept without serving the request whose lock was released"
    );
}

// A waiter woken after the shutdown deadline has already left the queue, so
// shutdown's refusal of parked requests would miss it: it is refused as it is
// woken, not served and not dropped.
#[tokio::test]
async fn waiter_woken_after_the_shutdown_deadline_is_refused() {
    let (net, _) = listening(false).await;
    let (mut originator, originator_addr) = listening(false).await;
    let mut manager = manager().await;
    manager.network = Some(net);
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    let sid = manager.service_net_id_for_name(s);
    let waiter = TxnId::new(manager.node_id);
    let holder = TxnId::new(manager.node_id);
    let execution = manager.enter_txn(&holder);
    manager.acquire_service_lock(s, &holder).unwrap();
    manager.txn_mut(&holder).service_locked.insert(sid.clone());
    manager.park_request_key(
        WaitKey::Service(sid),
        ParkedRequest::Lookup {
            request_id: 43,
            reply_to: originator_addr.0,
            service: s,
            member: x,
            tid: waiter.clone(),
        },
    );
    manager.release_all_locks(&holder);
    manager.leave_and_remove_txn(&holder, execution);
    manager.shutdown_deadline = Some(TimerInstant::now());
    manager.wake_freed().await;
    assert!(
        !manager.txns.contains_key(&waiter),
        "served after the deadline"
    );
    let reply = tokio::time::timeout(Duration::from_secs(2), receive(&mut originator))
        .await
        .expect("the woken request went unanswered");
    assert!(
        matches!(&reply, MeerkatMessage::LookupError { request_id: 43, error } if error.contains("shutting down")),
        "{reply:?}"
    );
}

// A missing first value times out with no traffic at all: the wait sleeps
// until its deadline rather than needing an event or a poll to notice it.
// The clock is paused only once the update's network sends are done.
#[tokio::test]
async fn first_value_wait_times_out_without_traffic() {
    let (runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let script = async {
        let start = tokio::time::Instant::now();
        let reply = handle.submit(1, Command::Declaration(update)).unwrap();
        subscription(&mut peer).await;
        tokio::time::pause();
        let result = reply.await.unwrap();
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

// A value queued by the deadline still counts. The delivery is in the inbox
// when the wait next runs, already past its deadline; the wait serves the
// queue once before deciding, instead of reporting a timeout.
#[tokio::test]
async fn first_value_queued_at_deadline_completes_the_wait() {
    let (runtime, mut peer, update) = awaiting_first_value().await;
    let handle = runtime.handle();
    let script = async {
        let reply = handle.submit(1, Command::Declaration(update)).unwrap();
        let (listener_service, listener_def, _) = subscription(&mut peer).await;
        tokio::time::pause();
        // Queue the delivery and pass the deadline before the runtime runs again
        let delivery = delivery(listener_service, listener_def);
        handle.0.send(event(delivery)).unwrap();
        tokio::time::advance(FIRST_VALUE_TIMEOUT).await;
        let result = reply.await.unwrap();
        handle.stop().unwrap();
        result
    };
    let ((), result) = tokio::join!(runtime.run(), script);
    assert_eq!(result.unwrap(), Vec::new());
}

// A continuously refilled inbox cannot postpone a local first-value deadline:
// a command arrives every simulated second, and the wait defers each one, in
// order, for the driver to run after it.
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
        handle.stop().unwrap();
        (result, queued)
    };
    let ((), (result, queued)) = tokio::join!(runtime.run(), script);
    assert!(uninitialized(result));
    for (n, reply) in queued.into_iter().enumerate() {
        let val = n as i32;
        assert_eq!(reply.await.unwrap().unwrap(), vec![Value::Int { val }]);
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
    let result = runtime.execute(0, Command::Input(input.into())).await;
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
    let manager = &mut runtime.manager;
    let s = manager.interner.insert("s");
    let n = manager.interner.insert("n");
    let x = manager.interner.insert("x");
    assert_eq!(
        manager.services[&s].vars[&x].vector_clock,
        VClock::from([((s, n), 1), ((s, x), 1)])
    );
}

// An incomplete statement runs nothing; its frontend resubmits it whole with
// the next line, and only then does it run.
#[tokio::test]
async fn incomplete_input_runs_once_completed() {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    let partial = "service t {\n";
    runtime
        .execute(0, Command::Input(partial.into()))
        .await
        .unwrap();
    assert_eq!(
        outputs.try_recv().unwrap(),
        Output::Prompt { incomplete: true }
    );
    let t = runtime.manager.interner.insert("t");
    assert!(!runtime.manager.services.contains_key(&t));
    let whole = format!("{partial}var x = 1; }}\n");
    runtime.execute(0, Command::Input(whole)).await.unwrap();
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
            let mut manager = manager().await;
            let s = manager.interner.insert("s");
            let x = manager.interner.insert("x");
            let mut runtime = Runtime::new(manager);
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
    let mut manager = manager().await;
    manager.network = Some(net);
    let tid = TxnId::new(999);
    manager
        .txns
        .insert(tid.clone(), TxnEntry::new(Transaction::new(tid.clone())));
    let runtime = Runtime::new(manager);
    let handle = runtime.handle();
    handle.stop().unwrap();
    let rejected = handle.submit(1, expression(1)).unwrap();
    handle
        .0
        .send(event(MeerkatMessage::Commit {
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
    let reply = tokio::time::timeout(Duration::from_secs(2), receive(&mut originator))
        .await
        .expect("the participant's decision went unanswered");
    assert!(matches!(
        reply,
        MeerkatMessage::CommitResponse {
            request_id: 903,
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

// A request still parked when shutdown gives up waiting is refused rather
// than left to time out at its originator.
#[tokio::test]
async fn shutdown_refuses_requests_still_parked() {
    let (net, _) = listening(false).await;
    let (mut originator, originator_addr) = listening(false).await;
    let mut manager = manager().await;
    manager.network = Some(net);
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    manager.park_request(
        s,
        x,
        ParkedRequest::Lookup {
            request_id: 77,
            reply_to: originator_addr.0,
            service: s,
            member: x,
            tid: TxnId::new(999),
        },
    );
    let runtime = Runtime::new(manager);
    runtime.handle().stop().unwrap();
    tokio::time::pause();
    let mut run = Box::pin(runtime.run());
    assert!(futures::poll!(run.as_mut()).is_pending());
    tokio::time::advance(REPLY_TIMEOUT).await;
    tokio::time::resume();
    run.await;
    let reply = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let reply = receive(&mut originator).await;
            if !matches!(reply, MeerkatMessage::WaitParked { .. }) {
                break reply;
            }
        }
    })
    .await
    .expect("the parked request went unanswered");
    assert!(matches!(
        reply,
        MeerkatMessage::LookupError { request_id: 77, .. }
    ));
}

// Shutdown drains what peers are owed but starts nothing new. A parked
// request keeps the drain open; a fresh lookup arriving then is refused
// instead of served.
#[tokio::test]
async fn shutdown_refuses_new_work_while_draining() {
    let (net, _) = listening(false).await;
    let (mut originator, originator_addr) = listening(false).await;
    let mut manager = manager().await;
    manager.network = Some(net);
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    manager.park_request(
        s,
        x,
        ParkedRequest::Lookup {
            request_id: 77,
            reply_to: String::new(),
            service: s,
            member: x,
            tid: TxnId::new(999),
        },
    );
    let write = crate::net::codec::encode_action_stmt(
        &ActionStmt::Assign {
            name: x,
            expr: literal(5),
        },
        &manager.interner,
    )
    .unwrap();
    let runtime = Runtime::new(manager);
    let handle = runtime.handle();
    handle.stop().unwrap();
    handle
        .0
        .send(event(MeerkatMessage::LookupRequest {
            request_id: 78,
            service: "s".into(),
            member: "x".into(),
            reply_to: originator_addr.0.clone(),
            txn_id: None,
        }))
        .unwrap();
    // The case the review raised: a standalone action would commit a write
    handle
        .0
        .send(event(MeerkatMessage::ActionRequest {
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
        let reply = tokio::time::timeout(Duration::from_secs(2), receive(&mut originator))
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
    let s = runtime.manager.interner.insert("s");
    assert!(!runtime.manager.remote_services.contains_key(&s));
    let mut outputs = runtime.attach(0);
    runtime
        .execute(0, Command::Input("service s { var x = 1; } s.x;".into()))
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
    let mut runtime = Runtime::new(manager().await);
    let mut outputs = runtime.attach(0);
    let s = runtime.manager.interner.insert("s");
    let x = runtime.manager.interner.insert("x");
    runtime
        .execute(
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
    runtime
        .execute(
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
    runtime
        .execute(
            0,
            Command::Input("service s { var x = 7; } service s { var x = 99; } s.x;".into()),
        )
        .await
        .unwrap();
    let s = runtime.manager.interner.insert("s");
    let x = runtime.manager.interner.insert("x");
    assert!(!runtime.manager.remote_services.contains_key(&s));
    assert_eq!(
        runtime.manager.services[&s].vars[&x].value,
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
    let mut runtime = Runtime::new(manager().await);
    let mut outputs = runtime.attach(0);
    let s = runtime.manager.interner.insert("s");
    let x = runtime.manager.interner.insert("x");
    runtime
        .execute(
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
        let value = runtime
            .manager
            .services
            .get_mut(&s)
            .unwrap()
            .vars
            .remove(&x)
            .unwrap();
        runtime.check_watches();
        assert!(matches!(outputs.try_recv().unwrap(), Output::Error(_)));
        runtime.check_watches();
        assert!(
            outputs.try_recv().is_err(),
            "unchanged errors are suppressed"
        );
        runtime
            .manager
            .services
            .get_mut(&s)
            .unwrap()
            .vars
            .insert(x, value);
        runtime.check_watches();
        assert!(
            matches!(outputs.try_recv().unwrap(), Output::Line(_)),
            "same value recovered"
        );
        runtime.check_watches();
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
    runtime
        .execute(0, Command::Input("import remote watch remote.x;".into()))
        .await
        .unwrap();
    assert!(matches!(outputs.try_recv().unwrap(), Output::Line(s) if s.contains("registered")));
    assert!(
        matches!(outputs.try_recv().unwrap(), Output::Error(s) if s.contains("not supported yet (#317)"))
    );
    assert!(runtime.sessions[&0].watches.is_empty());
    // A function the watch calls reads the remote value: refused the same
    // way, before any lookup (the remote address is unreachable)
    let f = runtime.manager.interner.insert("f");
    let remote = runtime.manager.interner.insert("remote");
    let x = runtime.manager.interner.insert("x");
    runtime.sessions.get_mut(&0).unwrap().env.push((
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
    let refused = runtime.watch(0, call);
    assert!(matches!(refused, Err(EvalError::RuntimeError(m)) if m.contains("#317")));
    assert!(runtime.sessions[&0].watches.is_empty());
    // A lexical record with the same name is not a remote service read.
    runtime.sessions.get_mut(&0).unwrap().env.push((
        remote,
        Value::Record {
            fields: vec![(x, Value::Int { val: 7 })],
        },
    ));
    assert!(runtime
        .watch(
            0,
            Expr::MemberAccess {
                service_name: remote,
                member_name: x,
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
    runtime
        .execute(
            0,
            Command::Input(
                "service s { var x = 0; pub def up = action { x = 1; }; pub def down = action { x = 0; }; } watch s.x;"
                    .into(),
            ),
        )
        .await
        .unwrap();
    while outputs.try_recv().is_ok() {}
    runtime
        .execute(0, Command::Input("do s.up; do s.down;".into()))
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
    runtime.execute(0, Command::Input(
        "service s { var x = 0; pub def twice = x * 2; pub def bump = action { x = x + 1; }; } watch s.twice;".into()
    )).await.unwrap();
    while outputs.try_recv().is_ok() {}
    runtime
        .handle
        .0
        .send(event(MeerkatMessage::ActionRequest {
            request_id: 1,
            service: "s".into(),
            stmts: vec![crate::net::codec::encode_action_stmt(
                &ActionStmt::Assign {
                    name: runtime.manager.interner.insert("x"),
                    expr: literal(1),
                },
                &runtime.manager.interner,
            )
            .unwrap()],
            env: vec![],
            reply_to: String::new(),
            txn_id: None,
        }))
        .unwrap();
    runtime.step().await;
    assert_eq!(
        outputs.try_recv().unwrap(),
        Output::Line("[watch] s.twice: 0 => 2".into())
    );
}

#[tokio::test]
async fn repl_and_watch_resolve_record_field_names() {
    let mut runtime = Runtime::new(Manager::default());
    let mut outputs = runtime.attach(0);
    runtime
        .execute(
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
    runtime
        .execute(
            0,
            Command::Input("import remote\nservice s { var x = 42; }\n".into()),
        )
        .await
        .unwrap();

    // Hold a foreign write lock on s.x: watches observe stored local values
    // without acquiring locks.
    let s = runtime.manager.interner.insert("s");
    let x = runtime.manager.interner.insert("x");
    let remote = runtime.manager.interner.insert("remote");
    let k = runtime.manager.interner.insert("k");
    let blocker = crate::runtime::txn::TxnId {
        timestamp: 1,
        node_id: 1,
        iteration: 0,
    };
    runtime
        .manager
        .services
        .get_mut(&s)
        .unwrap()
        .vars
        .get_mut(&x)
        .unwrap()
        .lock = crate::runtime::txn::VarLock::WriteLocked(blocker);

    let line = runtime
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
    let refused = runtime.watch(0, remote_in_tuple);
    assert!(matches!(refused, Err(EvalError::RuntimeError(m)) if m.contains("#317")));
    assert_eq!(runtime.sessions[&0].watches.len(), 1);
}
