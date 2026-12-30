//! Interleavings of suspended executions (#213 PR 4c): what the plan's
//! "Interleavings to test first" asks of this PR. Each node is a `TestNode`
//! or a `Runtime`, and each peer a bare network layer a test drives by hand.

use crate::net::ast::NetValue;
use crate::net::{
    codec, Address, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent, NetworkReply,
};
use crate::runtime::ast::{ActionStmt, BinOp, Expr, Stmt, Value};
use crate::runtime::driver::{Command, CommandReply, Output, Runtime};
use crate::runtime::exec::ManagerHandle;
use crate::runtime::limits::MAX_IDENTIFIER_LENGTH;
use crate::runtime::parser::parse_string;
use crate::runtime::testing::{listening, TestNode};
use crate::runtime::txn::{Transaction, TxnEntry, TxnId, TxnState, VarLock};
use crate::runtime::update;
use crate::runtime::{Manager, Node, Symbol};
use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

/// Long enough for anything that is not waiting on a timeout
const PROMPTLY: Duration = Duration::from_secs(5);

/// A runtime for `program`, listening, whose services named in `remote` are
/// the peer's at `peer`, with the address its peers dial
async fn runtime_with_remotes(
    program: &str,
    remote: &[&str],
    peer: &Address,
) -> (Runtime, Address) {
    let (network, address) = listening().await;
    let mut node = Node::new();
    node.unified_ast = parse_string(program, &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let local: Vec<Stmt> = node
        .unified_ast
        .iter()
        .filter(|stmt| match stmt {
            Stmt::Service { name, .. } => !remote.contains(&node.interner.get(*name)),
            _ => true,
        })
        .cloned()
        .collect();
    let urls = remote
        .iter()
        .map(|service| (service.to_string(), format!("{}/{service}", peer.0)))
        .collect();
    let runtime = node
        .on_runtime_startup(true, Some(network), urls, &local)
        .await
        .unwrap();
    (runtime, address)
}

async fn node_with_remotes(program: &str, remote: &[&str], peer: &Address) -> (TestNode, Address) {
    let (runtime, address) = runtime_with_remotes(program, remote, peer).await;
    (TestNode::from_runtime(runtime), address)
}

async fn send(from: &mut NetworkActor, to: &Address, msg: MeerkatMessage) {
    let reply = from
        .handle_command(NetworkCommand::SendMessage {
            addr: to.clone(),
            msg,
        })
        .await;
    assert!(
        matches!(reply, NetworkReply::MessageSent { .. }),
        "{reply:?}"
    );
}

/// The next message `peer` receives that `select` picks out
async fn received<T>(peer: &mut NetworkActor, select: impl Fn(MeerkatMessage) -> Option<T>) -> T {
    loop {
        match peer.recv_event().await {
            Some(NetworkEvent::MessageReceived { msg, .. }) => {
                if let Some(selected) = select(msg) {
                    return selected;
                }
            }
            Some(_) => {}
            None => panic!("the peer's network closed"),
        }
    }
}

/// Serve `node` until `until` finishes, promptly
async fn serving<T>(node: &mut TestNode, until: impl Future<Output = T>) -> T {
    let serve = async {
        tokio::select! {
            output = until => output,
            () = node.serve() => unreachable!(),
        }
    };
    tokio::time::timeout(PROMPTLY, serve)
        .await
        .expect("finished promptly")
}

/// `request_id` and `reply_to` of a lookup request
fn lookup(msg: MeerkatMessage) -> Option<(u64, String)> {
    match msg {
        MeerkatMessage::LookupRequest {
            request_id,
            reply_to,
            ..
        } => Some((request_id, reply_to)),
        _ => None,
    }
}

/// `request_id` and `reply_to` of a commit request
fn commit(msg: MeerkatMessage) -> Option<(u64, String)> {
    match msg {
        MeerkatMessage::Commit {
            request_id,
            reply_to,
            ..
        } => Some((request_id, reply_to)),
        _ => None,
    }
}

/// `(request_id, success)` of a commit response
fn commit_response(msg: MeerkatMessage) -> Option<(u64, bool)> {
    match msg {
        MeerkatMessage::CommitResponse {
            request_id,
            success,
            ..
        } => Some((request_id, success)),
        _ => None,
    }
}

fn abort_response(msg: MeerkatMessage) -> Option<(u64, bool)> {
    match msg {
        MeerkatMessage::AbortResponse { request_id, error } => Some((request_id, error.is_none())),
        _ => None,
    }
}

fn answer(request_id: u64, val: i32) -> MeerkatMessage {
    MeerkatMessage::LookupResponse {
        code_versions: Default::default(),
        request_id,
        value: NetValue::Int { val },
        clock: Some(Vec::new()),
        sources: Some(Vec::new()),
    }
}

fn from_peer(msg: MeerkatMessage) -> NetworkEvent {
    NetworkEvent::MessageReceived {
        peer: "peer".into(),
        msg,
    }
}

fn int(val: i32) -> Expr {
    Expr::Literal {
        val: Value::Int { val },
    }
}

/// `name = value`
fn set(name: Symbol, value: Expr) -> ActionStmt {
    ActionStmt::Assign { name, expr: value }
}

fn read(service: Symbol, member: Symbol) -> Expr {
    Expr::ServiceAccess { service, member }
}

/// An `ActionRequest` from `origin` running `stmts` on `service` under `tid`
fn action_request(
    node: &mut TestNode,
    request_id: u64,
    service: &str,
    stmts: &[ActionStmt],
    origin: &Address,
    tid: &TxnId,
) -> MeerkatMessage {
    let stmts = node.with(|m| {
        stmts
            .iter()
            .map(|stmt| codec::encode_action_stmt(stmt, &m.interner).unwrap())
            .collect()
    });
    MeerkatMessage::ActionRequest {
        request_id,
        service: service.into(),
        stmts,
        env: Vec::new(),
        reply_to: origin.0.clone(),
        txn_id: Some(tid.clone()),
    }
}

fn lock_of(node: &mut TestNode, service: Symbol, var: Symbol) -> VarLock {
    node.with(|m| m.services[&service].vars[&var].lock.clone())
}

/// An abort of a participant suspended on a remote read releases its local
/// locks while its abort still awaits the node it read from, which receives
/// that abort once; the suspended execution wakes and fails; a `Commit`
/// arriving while it unwinds is refused, not answered as for an absent
/// transaction; and the abort is acknowledged once that node has
#[tokio::test]
async fn abort_of_a_suspended_participant() {
    let (mut far, far_address) = listening().await;
    let (mut origin, origin_address) = listening().await;
    let (mut b, b_address) = node_with_remotes(
        "service r { var v = 0; } service s { var x = 0; var y = 0; }",
        &["r"],
        &far_address,
    )
    .await;
    let [r, v, s, x, y] = b.syms(["r", "v", "s", "x", "y"]);
    let tid = TxnId::new(7);

    // Writes `x`, then waits on `r.v`
    let stmts = [set(x, int(1)), set(y, read(r, v))];
    let request = action_request(&mut b, 1, "s", &stmts, &origin_address, &tid);
    send(&mut origin, &b_address, request).await;
    serving(&mut b, received(&mut far, lookup)).await;
    assert!(matches!(lock_of(&mut b, s, x), VarLock::WriteLocked(holder) if holder == tid));

    // Enqueued together, so both are handled before the woken execution runs
    let inbox = b.inbox();
    let from_origin = |msg| NetworkEvent::MessageReceived {
        peer: origin.local_peer_id().to_string(),
        msg,
    };
    let reply_to = origin_address.0.clone();
    let abort = MeerkatMessage::Abort {
        request_id: 2,
        txn_id: tid.clone(),
        reply_to: reply_to.clone(),
    };
    let commit = MeerkatMessage::Commit {
        code_history: Default::default(),
        request_id: 3,
        txn_id: tid.clone(),
        reply_to,
        clock: Vec::new(),
    };
    inbox.send(from_origin(abort)).unwrap();
    inbox.send(from_origin(commit)).unwrap();

    // The racing commit is refused, and the action fails, while the abort
    // forwarded to `far` is still unanswered
    let mut replies = HashMap::new();
    serving(&mut b, async {
        while replies.len() < 2 {
            let (id, success) = received(&mut origin, |msg| match msg {
                MeerkatMessage::CommitResponse {
                    request_id,
                    success,
                    ..
                }
                | MeerkatMessage::ActionResponse {
                    request_id,
                    success,
                    ..
                } => Some((request_id, success)),
                _ => None,
            })
            .await;
            replies.insert(id, success);
        }
    })
    .await;
    assert_eq!(replies, HashMap::from([(1, false), (3, false)]));
    assert!(matches!(lock_of(&mut b, s, x), VarLock::Unlocked));
    b.with(|m| assert_eq!(m.txns[&tid].state, TxnState::Aborted));

    // `far` is told once; once it acknowledges, the abort is acknowledged
    // and the entry goes
    let (request_id, ack_to) = serving(&mut b, async {
        received(&mut far, |msg| match msg {
            MeerkatMessage::Abort {
                request_id,
                txn_id,
                reply_to,
            } if txn_id == tid => Some((request_id, reply_to)),
            _ => None,
        })
        .await
    })
    .await;
    send(
        &mut far,
        &Address::new(ack_to),
        MeerkatMessage::AbortResponse {
            request_id,
            error: None,
        },
    )
    .await;
    let acknowledged = serving(&mut b, received(&mut origin, abort_response)).await;
    assert_eq!(acknowledged, (2, true));
    tokio::time::timeout(Duration::from_secs(1), b.wait_until(|m| m.txns.is_empty()))
        .await
        .expect("the abort's cleanup finishes");
    let again = tokio::time::timeout(Duration::from_millis(200), async {
        tokio::select! {
            msg = received(&mut far, |msg| matches!(msg, MeerkatMessage::Abort { .. }).then_some(msg)) => msg,
            () = b.serve() => unreachable!(),
        }
    })
    .await;
    assert!(again.is_err(), "the abort is forwarded once: {again:?}");
}

/// #302 Option A on a participant: a `Commit` is refused while its
/// execution still runs, starts the commit of an idle participant, and is
/// answered at once, without forwarding again, while that commit forwards or
/// once it has finished. An `Abort` meanwhile cannot undo it
#[tokio::test]
async fn participant_commit_follows_option_a() {
    let (mut far, far_address) = listening().await;
    let (mut origin, origin_address) = listening().await;
    let (mut b, b_address) = node_with_remotes(
        "service r { var v = 0; } service s { var x = 0; var y = 0; }",
        &["r"],
        &far_address,
    )
    .await;
    let [r, v, s, x, y] = b.syms(["r", "v", "s", "x", "y"]);
    let tid = TxnId::new(7);
    let reply_to = origin_address.0.clone();
    let commit_msg = |request_id| MeerkatMessage::Commit {
        code_history: Default::default(),
        request_id,
        txn_id: tid.clone(),
        reply_to: reply_to.clone(),
        clock: Vec::new(),
    };

    let stmts = [set(x, int(1)), set(y, read(r, v))];
    let request = action_request(&mut b, 1, "s", &stmts, &origin_address, &tid);
    send(&mut origin, &b_address, request).await;
    let (lookup_id, lookup_to) = serving(&mut b, received(&mut far, lookup)).await;

    // Never installs a partial execution
    send(&mut origin, &b_address, commit_msg(2)).await;
    let refused = serving(&mut b, received(&mut origin, commit_response)).await;
    assert_eq!(refused, (2, false));

    send(&mut far, &Address::new(lookup_to), answer(lookup_id, 5)).await;
    let done = serving(&mut b, async {
        received(&mut origin, |msg| match msg {
            MeerkatMessage::ActionResponse { success, .. } => Some(success),
            _ => None,
        })
        .await
    })
    .await;
    assert!(done);

    // The idle participant commits: its writes are installed at once, and
    // it forwards the commit to `far`
    send(&mut origin, &b_address, commit_msg(3)).await;
    let (forwarded_id, forwarded_to) = serving(&mut b, received(&mut far, commit)).await;
    b.with(|m| {
        assert_eq!(m.txns[&tid].state, TxnState::Committing);
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 1 });
        // Exercise the keepalive without waiting out its timer. It must go
        // to the origin with its request ID, not the one forwarded to far.
        assert!(m.maintenance_due().is_some());
        m.keepalive_waiters();
    });
    let keepalive = received(&mut origin, |msg| match msg {
        MeerkatMessage::WaitParked { request_id: 3 } => Some(()),
        _ => None,
    });
    serving(&mut b, keepalive).await;

    // While it forwards, another `Commit` (as along a cycle) succeeds at
    // once, and an `Abort` is refused and changes nothing
    send(&mut origin, &b_address, commit_msg(4)).await;
    let cycled = serving(&mut b, received(&mut origin, commit_response)).await;
    assert_eq!(cycled, (4, true));
    let abort = MeerkatMessage::Abort {
        request_id: 5,
        txn_id: tid.clone(),
        reply_to: reply_to.clone(),
    };
    send(&mut origin, &b_address, abort).await;
    let refused = serving(&mut b, received(&mut origin, abort_response)).await;
    assert_eq!(refused, (5, false));
    b.with(|m| {
        assert_eq!(m.txns[&tid].state, TxnState::Committing);
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 1 });
    });

    // `far` acknowledges: the commit finishes, and is answered
    let ack = MeerkatMessage::CommitResponse {
        request_id: forwarded_id,
        success: true,
        error: None,
    };
    send(&mut far, &Address::new(forwarded_to), ack).await;
    let first = serving(&mut b, received(&mut origin, commit_response)).await;
    assert_eq!(first, (3, true));
    b.with(|m| {
        assert!(m.txns.is_empty());
        assert!(m.maintenance_due().is_none());
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert_eq!(m.services[&s].vars[&y].value, Value::Int { val: 5 });
    });

    // A diamond's second `Commit` finds it gone, and succeeds
    send(&mut origin, &b_address, commit_msg(6)).await;
    let late = serving(&mut b, received(&mut origin, commit_response)).await;
    assert_eq!(late, (6, true));
    let forwarded_again = tokio::time::timeout(Duration::from_millis(200), async {
        tokio::select! {
            msg = received(&mut far, commit) => msg,
            () = b.serve() => unreachable!(),
        }
    })
    .await;
    assert!(forwarded_again.is_err(), "{forwarded_again:?}");
}

/// The update cycle with two real nodes (#302): `b`'s `r.y` reads `a`'s
/// `s.x`, and `a` updates `r`. The owner of `r` relocks `s.x` at `a` under
/// the update's ID, so it commits `a` as a participant while `a` still
/// forwards the update to it. `a` answers that `Commit` at once, as already
/// committing, so the update completes well within the reply timeout
#[tokio::test]
async fn update_cycle_between_two_nodes_completes_promptly() {
    let program = "service s { var x = 1; } service r { var k = 0; pub def y = s.x + k; }";
    let (b_network, b_address) = listening().await;
    let (mut a, a_address) = node_with_remotes(program, &["r"], &b_address).await;

    // `b` starts with `a` serving its read of `s.x`
    let mut node = Node::new();
    node.unified_ast = parse_string(program, &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let s = node.interner.insert("s");
    let local: Vec<_> = node
        .unified_ast
        .iter()
        .filter(|stmt| !matches!(stmt, Stmt::Service { name, .. } if *name == s))
        .cloned()
        .collect();
    let urls = HashMap::from([("s".to_string(), format!("{}/s", a_address.0))]);
    let start = node.on_runtime_startup(true, Some(b_network), urls, &local);
    let runtime = serving(&mut a, start).await.unwrap();
    let mut b = TestNode::from_runtime(runtime);
    let [r, y] = b.syms(["r", "y"]);
    assert_eq!(b.stored_value(r, y), Value::Int { val: 1 });

    let updates =
        a.with(|m| parse_string("update r { pub def y = s.x + k + 2; }", &mut m.interner).unwrap());
    let update = update::Transaction::new(updates);
    let started = tokio::time::Instant::now();
    let applied = tokio::time::timeout(PROMPTLY, async {
        tokio::select! {
            applied = a.apply_update(update) => applied,
            () = b.serve() => unreachable!(),
        }
    })
    .await
    .expect("the update does not wait out a reply timeout");
    applied.unwrap();
    assert!(started.elapsed() < PROMPTLY);
    serving(&mut a, async {}).await;
    tokio::time::timeout(PROMPTLY, async {
        tokio::select! {
            () = b.wait_until(|m| m.txns.is_empty()) => {}
            () = a.serve() => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert_eq!(b.stored_value(r, y), Value::Int { val: 3 });
    a.with(|m| assert!(m.txns.is_empty()));
}

/// Dropping an admitted update's task while it waits on a remote read
/// retires its admission once, answering the peer, so the peer's full quota
/// is available again. The transaction's entry and lock stay, like any
/// dropped execution's, until its cleanup runs; the read's pending reply
/// goes when it is answered
#[tokio::test]
async fn cancelled_update_task_retires_its_admission() {
    let (mut far, far_address) = listening().await;
    let (mut node, _) = node_with_remotes(
        "service remote { var v = 0; } service local { var x = 0; }",
        &["remote"],
        &far_address,
    )
    .await;
    let [local, x] = node.syms(["local", "x"]);
    let request = MeerkatMessage::UpdateServiceRequest {
        request_id: 9,
        txn_id: None,
        service_name: "local".into(),
        source: "update local { var x = remote.v; }".into(),
        reply_to: far_address.0.clone(),
    };
    let tid = node
        .run(|mut h| async move {
            let work = h
                .with(|m| m.dispatch(from_peer(request)))
                .expect("admitted");
            assert_eq!(h.with(|m| m.admitted_updates.len()), 1);
            let mut task = h.fork();
            let applying = task.serve(work);
            let waiting = tokio::time::timeout(Duration::from_millis(200), applying).await;
            assert!(waiting.is_err(), "the update waits on `remote.v`");
            h.with(|m| {
                assert!(m.admitted_updates.is_empty());
                let (tid, entry) = m.txns.iter().next().expect("the update's entry");
                assert_eq!(entry.active_execs(), 0);
                assert!(m.pending_replies.values().count() == 1);
                tid.clone()
            })
        })
        .await;
    assert!(matches!(lock_of(&mut node, local, x), VarLock::WriteLocked(holder) if holder == tid));
    let cancelled = serving(&mut node, async {
        received(&mut far, |msg| match msg {
            MeerkatMessage::UpdateServiceResponse {
                request_id: 9,
                error,
            } => Some(error),
            _ => None,
        })
        .await
    })
    .await;
    assert!(cancelled.is_some_and(|e| e.contains("cancelled")));
}

/// A runtime whose `s` reads `r`, served by a peer the test drives, with
/// the addresses of both
async fn suspending_runtime() -> (Runtime, Address, NetworkActor, Address) {
    let (far, far_address) = listening().await;
    let (runtime, address) = runtime_with_remotes(
        "service r { var v = 0; } service s { var x = 0; var y = 0; }",
        &["r"],
        &far_address,
    )
    .await;
    (runtime, address, far, far_address)
}

/// Serve `runtime` until `until` finishes, promptly
async fn driving<T>(runtime: &mut Runtime, until: impl Future<Output = T>) -> T {
    tokio::time::timeout(PROMPTLY, runtime.serve_until(until))
        .await
        .expect("finished promptly")
}

/// Answer `far`'s next lookup with `val`, then the commit that follows
async fn answer_read_and_commit(far: &mut NetworkActor, val: i32) {
    let (request_id, reply_to) = received(far, lookup).await;
    send(far, &Address::new(reply_to), answer(request_id, val)).await;
    let (request_id, reply_to) = received(far, commit).await;
    let ack = MeerkatMessage::CommitResponse {
        request_id,
        success: true,
        error: None,
    };
    send(far, &Address::new(reply_to), ack).await;
}

fn pending(reply: &mut CommandReply) -> bool {
    matches!(
        reply.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    )
}

/// While one action waits on a peer, another runs to completion beside it,
/// and the node serves a peer's read: no head-of-line blocking
#[tokio::test]
async fn actions_and_peer_reads_proceed_while_an_action_waits() {
    let (mut runtime, address, mut far, _) = suspending_runtime().await;
    let (mut client, client_address) = listening().await;
    let [r, v, s, x, y] = runtime.with(|m| ["r", "v", "s", "x", "y"].map(|n| m.interner.insert(n)));
    let handle = runtime.handle();
    let action = |stmt| Command::Action {
        service: s,
        statements: vec![stmt],
        env: Vec::new(),
    };

    let mut slow = handle.submit(1, action(set(x, read(r, v)))).unwrap();
    let (lookup_id, lookup_to) = driving(&mut runtime, received(&mut far, lookup)).await;
    let fast = handle.submit(2, action(set(y, int(5)))).unwrap();
    driving(&mut runtime, fast).await.unwrap().unwrap();
    assert_eq!(
        runtime.with(|m| m.services[&s].vars[&y].value.clone()),
        Value::Int { val: 5 }
    );

    let read_y = MeerkatMessage::LookupRequest {
        request_id: 1,
        service: "s".into(),
        member: "y".into(),
        reply_to: client_address.0.clone(),
        txn_id: None,
    };
    send(&mut client, &address, read_y).await;
    let value = driving(&mut runtime, async {
        received(&mut client, |msg| match msg {
            MeerkatMessage::LookupResponse { value, .. } => Some(value),
            _ => None,
        })
        .await
    })
    .await;
    assert!(matches!(value, NetValue::Int { val: 5 }));
    assert!(pending(&mut slow), "the first action still waits on `far`");

    send(&mut far, &Address::new(lookup_to), answer(lookup_id, 7)).await;
    let (request_id, reply_to) = driving(&mut runtime, received(&mut far, commit)).await;
    let ack = MeerkatMessage::CommitResponse {
        request_id,
        success: true,
        error: None,
    };
    send(&mut far, &Address::new(reply_to), ack).await;
    driving(&mut runtime, slow).await.unwrap().unwrap();
    assert_eq!(
        runtime.with(|m| m.services[&s].vars[&x].value.clone()),
        Value::Int { val: 7 }
    );
}

/// A peer's lookup by identity is served for a service this node hosts or
/// imports, also inside a transaction. For any other it is refused, and no
/// other node is asked
#[tokio::test]
async fn a_lookup_by_identity_is_for_a_service_known_here() {
    let (mut far, far_address) = listening().await;
    let (mut peer, peer_address) = listening().await;
    let program = "service r { var v = 0; } service s { var v = 1; }";
    let (mut node, address) = node_with_remotes(program, &["r"], &far_address).await;
    let result = |msg| match msg {
        MeerkatMessage::LookupResponse { value, .. } => Some(Ok(value)),
        MeerkatMessage::LookupError { error, .. } => Some(Err(error)),
        _ => None,
    };
    // `r` at its own node, and at this one, as a page names what its server imports
    for (txn_id, node_of_r) in [
        (None, &far_address),
        (None, &address),
        (Some(TxnId::new(7)), &far_address),
        (Some(TxnId::new(8)), &address),
    ] {
        let ask = |request_id, node: &Address, service| MeerkatMessage::LookupRequest {
            request_id,
            service: format!("{}/{service}", node.0),
            member: "v".into(),
            reply_to: peer_address.0.clone(),
            txn_id: txn_id.clone(),
        };
        // `far` may have a `t`, but it is not imported. The peer's `s` is not this `s`
        for (request_id, node_of, service) in [(1, &far_address, "t"), (2, &peer_address, "s")] {
            send(&mut peer, &address, ask(request_id, node_of, service)).await;
            let refused = serving(&mut node, received(&mut peer, result)).await;
            assert!(refused.unwrap_err().contains("not found"));
        }

        send(&mut peer, &address, ask(3, &address, "s")).await;
        let hosted = serving(&mut node, received(&mut peer, result)).await;
        assert!(matches!(hosted, Ok(NetValue::Int { val: 1 })));

        send(&mut peer, &address, ask(4, node_of_r, "r")).await;
        // The first lookup `far` receives: none came for `t`
        let (service, (request_id, reply_to)) = serving(
            &mut node,
            received(&mut far, |msg| match &msg {
                MeerkatMessage::LookupRequest { service, .. } => {
                    Some((service.clone(), lookup(msg)?))
                }
                _ => None,
            }),
        )
        .await;
        assert_eq!(service, format!("{}/r", far_address.0));
        send(&mut far, &Address::new(reply_to), answer(request_id, 7)).await;
        let imported = serving(&mut node, received(&mut peer, result)).await;
        assert!(matches!(imported, Ok(NetValue::Int { val: 7 })));
    }
}

/// A session's commands run in the order submitted, one at a time, while
/// another session's proceed; a watch checked while a session's command
/// waits uses that session's committed bindings
#[tokio::test]
async fn sessions_run_in_order_beside_each_other() {
    let (mut runtime, _, mut far, _) = suspending_runtime().await;
    let [r, v, s, x, y, k] =
        runtime.with(|m| ["r", "v", "s", "x", "y", "k"].map(|n| m.interner.insert(n)));
    let mut outputs = runtime.attach(1);
    let handle = runtime.handle();
    let statements = |stmts: Vec<ActionStmt>| Command::Statements {
        service: s,
        statements: stmts,
    };

    let bind = statements(vec![ActionStmt::Let {
        name: k,
        ty: None,
        expr: int(10),
    }]);
    driving(&mut runtime, handle.submit(1, bind).unwrap())
        .await
        .unwrap()
        .unwrap();
    let watched = Expr::Binop {
        op: BinOp::Add,
        expr1: Box::new(read(s, y)),
        expr2: Box::new(Expr::Variable { name: k }),
    };
    driving(
        &mut runtime,
        handle.submit(1, Command::Watch(watched)).unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(outputs.try_recv(), Ok(Output::Line(line)) if line.contains("current value: 10"))
    );

    let mut first = handle
        .submit(1, statements(vec![set(x, read(r, v))]))
        .unwrap();
    let mut second = handle
        .submit(1, statements(vec![ActionStmt::Expr(read(s, x))]))
        .unwrap();
    let (lookup_id, lookup_to) = driving(&mut runtime, received(&mut far, lookup)).await;
    let other = handle.submit(2, statements(vec![set(y, int(5))])).unwrap();
    driving(&mut runtime, other).await.unwrap().unwrap();
    assert!(pending(&mut first) && pending(&mut second));
    // The change `other` made is watched with session 1's `k`
    assert_eq!(
        outputs.try_recv(),
        Ok(Output::Line("[watch] s.y + k: 10 => 15".into()))
    );

    send(&mut far, &Address::new(lookup_to), answer(lookup_id, 7)).await;
    let (request_id, reply_to) = driving(&mut runtime, received(&mut far, commit)).await;
    let ack = MeerkatMessage::CommitResponse {
        request_id,
        success: true,
        error: None,
    };
    send(&mut far, &Address::new(reply_to), ack).await;
    assert_eq!(driving(&mut runtime, first).await.unwrap().unwrap(), vec![]);
    assert_eq!(
        driving(&mut runtime, second).await.unwrap().unwrap(),
        vec![Value::Int { val: 7 }]
    );
}

/// Shutdown lets a running command finish, though its caller dropped its
/// result, with the peer it waits on served meanwhile
#[tokio::test]
async fn shutdown_finishes_a_command_whose_result_was_dropped() {
    let (runtime, _, mut far, _) = suspending_runtime().await;
    let mut view = runtime.fork();
    let [r, v, s, x] = view.with(|m| ["r", "v", "s", "x"].map(|n| m.interner.insert(n)));
    let handle = runtime.handle();
    let action = Command::Action {
        service: s,
        statements: vec![set(x, read(r, v))],
        env: Vec::new(),
    };
    drop(handle.submit(1, action).unwrap());
    handle.stop().unwrap();
    let stopped = tokio::time::timeout(PROMPTLY, async {
        tokio::join!(runtime.run(), answer_read_and_commit(&mut far, 3))
    })
    .await;
    assert!(stopped.is_ok(), "shutdown finished the command");
    assert_eq!(
        view.with(|m| m.services[&s].vars[&x].value.clone()),
        Value::Int { val: 3 }
    );
}

/// A participant still committing at the shutdown deadline, its node below
/// silent, stops waiting then: it finishes propagating, releases its locks
/// and ends before the network closes, leaving no task behind
#[tokio::test(start_paused = true)]
async fn shutdown_deadline_ends_a_committing_participant() {
    let (runtime, _, _far, below) = suspending_runtime().await;
    let mut view = runtime.fork();
    let [s, x] = view.with(|m| ["s", "x"].map(|n| m.interner.insert(n)));
    let tid = TxnId::new(7);
    // An idle participant, holding `x` with a write buffered, and a node below
    view.with(|m| {
        let key = (m.service_net_id_for_name(s), x);
        let mut txn = Transaction::new(tid.clone());
        txn.locked.insert(key.clone());
        txn.written.insert(
            key,
            crate::runtime::txn::BufferedWrite::Set(Value::Int { val: 4 }),
        );
        txn.participants.insert(below);
        m.txns.insert(tid.clone(), TxnEntry::new(txn));
        m.services
            .get_mut(&s)
            .unwrap()
            .vars
            .get_mut(&x)
            .unwrap()
            .lock = VarLock::WriteLocked(tid.clone());
    });
    let commit = MeerkatMessage::Commit {
        code_history: Default::default(),
        request_id: 1,
        txn_id: tid,
        reply_to: String::new(),
        clock: Vec::new(),
    };
    let handle = runtime.handle();
    handle.deliver(from_peer(commit)).unwrap();
    handle.stop().unwrap();
    runtime.run().await;
    view.with(|m| {
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 4 });
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert!(m.txns.is_empty());
        assert!(m.pending_replies.is_empty());
    });
}

/// A peer's update under a transaction is entered when admitted, so an abort
/// arriving before its task runs stops it: nothing is installed, and its
/// admission and the transaction's entry both go
#[tokio::test]
async fn update_admitted_before_an_abort_does_not_install() {
    let mut node = TestNode::new("service s { var x = 0; }").await;
    let [s, x] = node.syms(["s", "x"]);
    let tid = TxnId::new(7);
    node.run(|mut h| async move {
        let group = crate::net::LockGroup {
            service_level_lock: false,
            reads: Default::default(),
            writes: ["x".into()].into_iter().collect(),
        };
        h.handle_lock_request(tid.clone(), HashMap::from([("s".into(), group)]))
            .await
            .unwrap();
        let update = MeerkatMessage::UpdateServiceRequest {
            request_id: 567,
            txn_id: Some(tid.clone()),
            service_name: "s".into(),
            source: "update s { var x = 5; }".into(),
            reply_to: String::new(),
        };
        // Both dispatched before the update's task runs
        let work = h.with(|m| m.dispatch(from_peer(update))).expect("admitted");
        assert!(matches!(h.with(|m| m.abort_txn(&tid)), Ok(None)));
        h.serve(work).await;
        h.with(|m| {
            assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 0 });
            assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
            assert!(m.admitted_updates.is_empty());
            assert!(m.txns.is_empty());
        });
    })
    .await;
}

/// A participant whose execution fails releases its locks but leaves its
/// own participants to its originator's abort: telling them itself could
/// wake a node above it, which awaits its reply with the cause. Marked
/// `Aborted` by the failure, its entry still forwards that later abort,
/// once, then goes
#[tokio::test]
async fn failed_participant_leaves_its_participants_to_its_originators_abort() {
    let (mut far, far_address) = listening().await;
    let (mut origin, origin_address) = listening().await;
    let (mut b, b_address) = node_with_remotes(
        "service r { var v = 0; } service s { var x = 0; var y = 0; }",
        &["r"],
        &far_address,
    )
    .await;
    let [r, v, s, x, y] = b.syms(["r", "v", "s", "x", "y"]);
    let tid = TxnId::new(7);
    let fails = ActionStmt::Assert(
        Expr::Literal {
            val: Value::Bool { val: false },
        },
        "fails".into(),
    );
    let stmts = [set(x, int(1)), set(y, read(r, v)), fails];
    let request = action_request(&mut b, 1, "s", &stmts, &origin_address, &tid);
    send(&mut origin, &b_address, request).await;
    let (lookup_id, lookup_to) = serving(&mut b, received(&mut far, lookup)).await;
    send(&mut far, &Address::new(lookup_to), answer(lookup_id, 5)).await;
    let error = serving(&mut b, async {
        received(&mut origin, |msg| match msg {
            MeerkatMessage::ActionResponse { success, error, .. } => Some((success, error)),
            _ => None,
        })
        .await
    })
    .await;
    assert!(matches!(error, (false, Some(e)) if e.contains("fails")));
    b.with(|m| {
        assert_eq!(m.txns[&tid].state, TxnState::Aborted);
        assert!(m.txns[&tid].txn.participants.contains(&far_address));
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
    });
    let told = tokio::time::timeout(Duration::from_millis(200), async {
        tokio::select! {
            msg = received(&mut far, |msg| matches!(msg, MeerkatMessage::Abort { .. }).then_some(msg)) => msg,
            () = b.serve() => unreachable!(),
        }
    })
    .await;
    assert!(
        told.is_err(),
        "the failed participant aborted its own: {told:?}"
    );

    let abort = MeerkatMessage::Abort {
        request_id: 2,
        txn_id: tid.clone(),
        reply_to: origin_address.0.clone(),
    };
    send(&mut origin, &b_address, abort).await;
    let (request_id, ack_to) = serving(&mut b, async {
        received(&mut far, |msg| match msg {
            MeerkatMessage::Abort {
                request_id,
                reply_to,
                ..
            } => Some((request_id, reply_to)),
            _ => None,
        })
        .await
    })
    .await;
    send(
        &mut far,
        &Address::new(ack_to),
        MeerkatMessage::AbortResponse {
            request_id,
            error: None,
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), b.wait_until(|m| m.txns.is_empty()))
        .await
        .expect("the abort's forwarding finishes");
}

/// A peer's update under a transaction already committing is refused when
/// it arrives: admitted, the commit could finish, and its entry go, before
/// the update ran under it
#[tokio::test]
async fn update_under_a_committing_transaction_is_refused() {
    let (mut peer, peer_address) = listening().await;
    let (mut node, _) = TestNode::listening("service s { var x = 0; }").await;
    let [s, x] = node.syms(["s", "x"]);
    let tid = TxnId::new(7);
    let update = MeerkatMessage::UpdateServiceRequest {
        request_id: 568,
        txn_id: Some(tid.clone()),
        service_name: "s".into(),
        source: "update s { var x = 5; }".into(),
        reply_to: peer_address.0.clone(),
    };
    node.run(move |mut h| async move {
        let changed = h.with(|m| {
            drop(m.enter_txn(&tid));
            m.begin_participant_commit(&tid, &Default::default())
                .unwrap()
                .expect("an idle participant commits")
        });
        // Dispatched while committing; the commit then finishes before any
        // work the update was admitted for runs
        let work = h.with(|m| m.dispatch(from_peer(update)));
        assert!(work.is_none(), "admitted under a committing transaction");
        h.forward_commit(&tid, &Default::default(), changed)
            .await
            .unwrap();
        if let Some(work) = work {
            h.serve(work).await;
        }
    })
    .await;
    let refused = serving(&mut node, async {
        received(&mut peer, |msg| match msg {
            MeerkatMessage::UpdateServiceResponse {
                request_id: 568,
                error,
            } => Some(error),
            _ => None,
        })
        .await
    })
    .await;
    assert!(refused.is_some_and(|e| e.contains("committing")));
    node.with(|m| {
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 0 });
        assert!(m.admitted_updates.is_empty() && m.txns.is_empty());
    });
}

/// A peer's action with a variable name longer than any program can have is
/// refused, and the node goes on serving
#[tokio::test]
async fn action_with_an_overlong_variable_name_is_refused() {
    let (mut peer, peer_address) = listening().await;
    let (mut node, address) = TestNode::listening("service s { var v = 1; }").await;
    for (id, length, accepted) in [
        (1, MAX_IDENTIFIER_LENGTH + 1, false),
        (2, MAX_IDENTIFIER_LENGTH, true),
    ] {
        let request = MeerkatMessage::ActionRequest {
            request_id: id,
            service: "s".into(),
            stmts: Vec::new(),
            env: vec![("a".repeat(length), NetValue::Int { val: 1 })],
            reply_to: peer_address.0.clone(),
            txn_id: None,
        };
        send(&mut peer, &address, request).await;
        let success = serving(
            &mut node,
            received(&mut peer, |msg| match msg {
                MeerkatMessage::ActionResponse {
                    request_id,
                    success,
                    ..
                } if request_id == id => Some(success),
                _ => None,
            }),
        )
        .await;
        assert_eq!(success, accepted, "{length} characters");
    }
}

/// A peer's request under a transaction, entered when dispatched and
/// aborted before its task runs, does not start: neither a composed action
/// nor a cascaded lock request it would make reaches a node the abort,
/// already forwarded, could not tell. It is answered with the abort, and
/// its entry goes
#[tokio::test]
async fn request_aborted_before_its_task_runs_adds_no_participant() {
    let (mut far, far_address) = listening().await;
    let (_origin, origin_address) = listening().await;
    for lock in [false, true] {
        let (mut node, _) = node_with_remotes(
            "service r { var v = 0; } service s { var x = 0; }",
            &["r"],
            &far_address,
        )
        .await;
        let tid = TxnId::new(7);
        let request = if lock {
            let group = crate::net::LockGroup {
                service_level_lock: false,
                reads: ["v".into()].into_iter().collect(),
                writes: Default::default(),
            };
            MeerkatMessage::LockRequest {
                request_id: 1,
                txn_id: tid.clone(),
                services: HashMap::from([("r".into(), group)]),
                reply_to: origin_address.0.clone(),
            }
        } else {
            let remote = Value::ActionClosure {
                stmts: Vec::new(),
                env: Vec::new(),
                service_net_id: crate::net::ServiceNetId::new(format!("{}/r", far_address.0)),
            };
            let stmts = [ActionStmt::Do(Expr::Literal { val: remote })];
            action_request(&mut node, 1, "s", &stmts, &origin_address, &tid)
        };
        node.run(move |mut h| async move {
            let work = h.with(|m| m.dispatch(from_peer(request))).expect("entered");
            assert!(matches!(h.with(|m| m.abort_txn(&tid)), Ok(None)));
            h.serve(work).await;
            h.with(|m| assert!(m.txns.is_empty() && m.pending_replies.is_empty()));
        })
        .await;
        let reached = tokio::time::timeout(Duration::from_millis(200), async {
            tokio::select! {
                msg = received(&mut far, Some) => msg,
                () = node.serve() => unreachable!(),
            }
        })
        .await;
        assert!(reached.is_err(), "lock: {lock}: {reached:?}");
    }
}

/// A node with no network running `s { var x = 0; }`, through a bare handle
/// no runtime serves, so a test decides what runs when
async fn bare_node() -> (ManagerHandle, Symbol, Symbol) {
    let mut h = ManagerHandle::new(Manager::default());
    let [s, x] = h.with(|m| ["s", "x"].map(|name| m.interner.insert(name)));
    let decls = vec![crate::runtime::ast::Decl::VarDecl {
        name: x,
        ty: None,
        val: int(0),
    }];
    h.create_service(s, decls).await.unwrap();
    (h, s, x)
}

/// A peer's second update under a transaction one of its updates already
/// joined is refused when it arrives: entered, it would keep the first from
/// committing, and could not run inside it anyway
#[tokio::test]
async fn second_update_under_one_transaction_is_refused() {
    let (mut h, s, x) = bare_node().await;
    let tid = TxnId::new(7);
    let update = |request_id, val| {
        from_peer(MeerkatMessage::UpdateServiceRequest {
            request_id,
            txn_id: Some(tid.clone()),
            service_name: "s".into(),
            source: format!("update s {{ var x = {val}; }}"),
            reply_to: String::new(),
        })
    };
    let (first, second) = h.with(|m| {
        drop(m.enter_txn(&tid));
        (m.dispatch(update(1, 5)), m.dispatch(update(2, 6)))
    });
    assert!(second.is_none(), "a second update entered the transaction");
    h.serve(first.expect("the first is admitted")).await;
    h.with(|m| {
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 5 });
        assert_eq!(m.admitted_updates.len(), 1, "held for first values");
    });
}

/// A peer's lock request admitted while its transaction's owner commits, as
/// an update's owner relocks its inputs while the update forwards, but run
/// only once the owner has frozen its commit recipients, released its locks
/// and left, is refused: it takes no lock, and leaves no entry behind
#[tokio::test]
async fn lock_request_run_after_its_owner_committed_takes_nothing() {
    let (mut h, s, x) = bare_node().await;
    let tid = TxnId::new(7);
    let group = crate::net::LockGroup {
        service_level_lock: false,
        reads: ["x".into()].into_iter().collect(),
        writes: Default::default(),
    };
    let work = h.with(|m| {
        let owner = m.enter_txn(&tid);
        m.begin_commit_txn(&tid).unwrap();
        let request = MeerkatMessage::LockRequest {
            request_id: 1,
            txn_id: tid.clone(),
            services: HashMap::from([("s".into(), group)]),
            reply_to: String::new(),
        };
        let work = m
            .dispatch(from_peer(request))
            .expect("admitted while forwarding");
        m.freeze_participants(&tid);
        m.release_all_locks(&tid);
        m.leave_and_remove_txn(&tid, owner);
        work
    });
    h.serve(work).await;
    h.with(|m| {
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert!(m.txns.is_empty(), "a committed transaction's entry stayed");
    });
}

/// Maintenance times out only the held updates due by its cutoff, the
/// instant it decided whether to take the queued events first: one whose
/// deadline passes after that cutoff waits for the next maintenance, which
/// takes the events queued by then first
#[tokio::test(start_paused = true)]
async fn maintenance_times_out_only_updates_due_by_its_cutoff() {
    use crate::runtime::limits::FIRST_VALUE_TIMEOUT;
    use crate::runtime::manager::TimerInstant;
    let (mut h, s, _) = bare_node().await;
    let missing = h.with(|m| m.interner.insert("missing"));
    let cutoff = TimerInstant::now();
    let mut outcome = h.with(|m| m.hold_for_first_values(vec![(s, missing)]));
    tokio::time::advance(FIRST_VALUE_TIMEOUT).await;
    h.with(|m| m.maintain(cutoff));
    assert!(matches!(
        outcome.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    h.with(|m| m.maintain(TimerInstant::now()));
    assert!(matches!(outcome.try_recv(), Ok(Err(_))));
}

#[cfg(debug_assertions)]
/// Creates `s` from `val`, unresolved code: `create_service` refuses it
async fn create_unresolved(val: impl FnOnce(&mut Manager) -> Expr) {
    let mut h = ManagerHandle::new(Manager::default());
    let (s, decls) = h.with(|m| {
        let decl = crate::runtime::ast::Decl::DefDecl {
            name: m.interner.insert("f"),
            ty: None,
            val: val(m),
            is_pub: true,
        };
        (m.interner.insert("s"), vec![decl])
    });
    let _ = h.create_service(s, decls).await;
}

#[cfg(debug_assertions)]
fn unresolved(m: &mut Manager) -> Box<Expr> {
    Box::new(Expr::MemberAccess {
        service_name: m.interner.insert("r"),
        member_name: m.interner.insert("a"),
    })
}

#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "name resolution rewrote")]
async fn create_service_refuses_unresolved_function_body() {
    create_unresolved(|m| Expr::Func {
        params: Vec::new(),
        body: unresolved(m),
        return_ty: None,
    })
    .await;
}

#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "name resolution rewrote")]
async fn create_service_refuses_unresolved_closure_literal() {
    create_unresolved(|m| Expr::Literal {
        val: Value::Closure {
            params: Vec::new(),
            body: unresolved(m),
            env: Vec::new(),
            service_name: m.interner.insert("s"),
            return_ty: None,
        },
    })
    .await;
}

#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "name resolution rewrote")]
async fn create_service_refuses_unresolved_html_handler() {
    create_unresolved(|m| {
        let mut template = crate::runtime::html::HtmlTemplateBuilder::new();
        template.push_handler(
            "click".into(),
            Expr::Variable {
                name: Symbol::empty(),
            },
        );
        let action = Value::ActionClosure {
            stmts: vec![ActionStmt::Do(*unresolved(m))],
            env: Vec::new(),
            service_net_id: crate::net::ServiceNetId::new("s"),
        };
        let html = template.build().render(&[action], &m.interner).unwrap();
        Expr::Literal {
            val: Value::Html(html),
        }
    })
    .await;
}
