use super::*;
use crate::net::{
    Address, LockGroup, MeerkatMessage, NetworkActor, NetworkCommand, NetworkReply, NodeType,
};
use crate::runtime::ast::Expr;
use crate::runtime::parser::parse_string;
use crate::runtime::txn::TxnId;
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
    // Cancellation wakes the forwarder. The swarm remains detached
    // until slice E adds protocol draining and network teardown.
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

// Standalone senders have a detached swarm lifetime. In particular the #244
// test's temporary sender must deliver its Commit after its handle is dropped.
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

// A boundary drain (the one a local first-value wait uses) takes only the
// inbox events queued when it starts. Here its one event is a lock request
// whose cascade to `c` waits on an RPC; the script queues three commands
// behind the cascade's reply. The drain must leave them for the driver
// instead of moving every newly submitted command into the deferred queue.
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
// keepalives first instead of after every deferred command has run.
#[tokio::test(start_paused = true)]
async fn due_maintenance_precedes_deferred_backlog() {
    let mut runtime = Runtime::new(manager().await);
    let handle = runtime.handle();
    let mut result = handle.submit(1, expression(1)).unwrap();
    let Some(command) = runtime.manager.inbox.as_mut().unwrap().rx.recv().await else {
        panic!("submitted command")
    };
    runtime.manager.deferred_events.push_back(command);
    tokio::time::advance(crate::runtime::limits::KEEPALIVE_INTERVAL).await;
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
