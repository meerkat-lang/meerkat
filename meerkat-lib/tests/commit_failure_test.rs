//! A distributed commit or abort that fails must be reported, not silently
//! swallowed.
//!
//! Once a node decides to commit, it stores its own writes and asks every
//! participant to commit. A participant can refuse (a node further down the
//! chain never acknowledged) or never answer at all. When that result is
//! dropped the originator returns `Ok`, and the CLI prints `@test ... passed`
//! for a transaction only part of which is committed. An abort that a node
//! below never acknowledged leaves that node holding its locks, so it is
//! reported too (#54).
//!
//! These tests stand in for the participant with a bare network peer that
//! refuses every `Commit` and `Abort`, so the outcome is chosen by the test
//! rather than being timing-dependent.

use meerkat_lib::net::ast::NetValue;
use meerkat_lib::net::types::ClockEntry;
use meerkat_lib::net::{
    Address, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent, ServiceNetId,
};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Stmt, Value};
use meerkat_lib::runtime::testing::{listening, parse_resolved, TestNode};
use meerkat_lib::runtime::txn::{BufferedWrite, Transaction, TxnEntry, TxnId, VClock, VarLock};
use meerkat_lib::runtime::{Manager, Symbol};
use std::cell::Cell;
use std::collections::HashMap;

const REASON: &str = "node below never acknowledged";

/// The node under test, with `rc` redirected to the peer at `rc_addr`.
/// `mid_view` derives from both its own `mv` and `rc.gc`; `mid_own` derives
/// from `mv` alone. What each holds after a commit says which state the
/// recompute actually saw. `mid` subscribes to `rc.gc` and holds its first
/// `Update` before the test goes on.
async fn middle_node(rc_net: &mut NetworkActor, rc_addr: &Address) -> TestNode {
    let code = "
        service rc {
            var cv = 1;
            pub def gc = cv;
        }
        service mid {
            var mv = 0;
            pub def mid_view = mv + rc.gc;
            pub def mid_own = mv * 2;
        }
    ";
    let (mut m, _) = TestNode::listening(code).await;
    m.import("rc", rc_addr);
    let [rc, mid, mid_view, gc] = m.syms(["rc", "mid", "mid_view", "gc"]);
    m.with(|m| {
        let mid_id = m.services[&mid].id.clone();
        m.subscribe_remote(rc, gc, mid_id, mid_view);
    });
    await_gc_update(&mut m, rc_net).await;
    m
}

async fn reply(net: &mut NetworkActor, reply_to: &str, msg: MeerkatMessage) {
    let _ = net
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(reply_to),
            msg,
        })
        .await;
}

/// Stand in for `rc`: accept a composed action, refuse every `Commit` and
/// `Abort` with `reason`, recording in `got_commit` that a `Commit` arrived,
/// and so go on serving reads of and subscriptions to the `gc = 1` it had
/// committed before. Runs forever.
async fn refuse_decisions(
    net: &mut NetworkActor,
    reason: &str,
    got_commit: &Cell<bool>,
    read_clock: &[ClockEntry],
) {
    loop {
        match net.event_rx.try_recv() {
            Ok(NetworkEvent::MessageReceived { msg, .. }) => match msg {
                MeerkatMessage::LookupRequest {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let value = NetValue::Int { val: 1 };
                    let msg = MeerkatMessage::LookupResponse {
                        code_versions: Default::default(),
                        request_id,
                        value,
                        clock: Some(read_clock.to_vec()),
                        sources: Some(vec![("rc".into(), "cv".into())]),
                    };
                    reply(net, &reply_to, msg).await;
                }
                MeerkatMessage::RequestUpdates {
                    listener_service,
                    listener_def,
                    reply_to,
                    ..
                } => {
                    let msg = MeerkatMessage::Update {
                        code_versions: Default::default(),
                        listener_service,
                        listener_def,
                        source_service: "rc".to_string(),
                        member: "gc".to_string(),
                        value: NetValue::Int { val: 1 },
                        clock: read_clock.to_vec(),
                        sources: Some(vec![("rc".into(), "cv".into())]),
                    };
                    reply(net, &reply_to, msg).await;
                }
                MeerkatMessage::ActionRequest {
                    request_id,
                    reply_to,
                    ..
                } => {
                    // The composed actions here are empty: nothing read or written
                    let msg = MeerkatMessage::ActionResponse {
                        code_history: Default::default(),
                        request_id,
                        success: true,
                        error: None,
                        history: Vec::new(),
                        writes: Vec::new(),
                    };
                    reply(net, &reply_to, msg).await;
                }
                MeerkatMessage::Commit {
                    request_id,
                    reply_to,
                    ..
                } => {
                    got_commit.set(true);
                    let msg = MeerkatMessage::CommitResponse {
                        request_id,
                        success: false,
                        error: Some(reason.to_string()),
                    };
                    reply(net, &reply_to, msg).await;
                }
                MeerkatMessage::Abort {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let msg = MeerkatMessage::AbortResponse {
                        request_id,
                        error: Some(reason.to_string()),
                    };
                    reply(net, &reply_to, msg).await;
                }
                _ => {}
            },
            Ok(_) => {}
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(1)).await,
        }
    }
}

/// Run the stand-in for `rc` until `mid` holds an `Update` of `rc.gc`
async fn await_gc_update(m: &mut TestNode, rc_net: &mut NetworkActor) {
    let [mid, mid_view, rc, gc] = m.syms(["mid", "mid_view", "rc", "gc"]);
    let pump = m.wait_until(|m| {
        let deps = m.services[&mid].dep_cache.get(&mid_view);
        deps.and_then(|deps| deps.get(&(rc, gc))?.newest())
            .is_some_and(|entry| entry.1.is_some())
    });
    let got_commit = Cell::new(false);
    tokio::select! {
        biased;
        r = tokio::time::timeout(std::time::Duration::from_secs(10), pump) => {
            r.expect("rc must answer mid's subscription")
        }
        _ = refuse_decisions(rc_net, REASON, &got_commit, &[]) => {
            unreachable!("the stand-in for rc runs forever")
        }
    }
}

/// The local half of the commit is done and cannot be taken back, and every
/// member derived from it is recomputed from what is observable.
fn assert_committed_locally(m: &mut Manager) {
    let mid = m.interner.insert("mid");
    let mv = m.interner.insert("mv");
    let mid_own = m.interner.insert("mid_own");
    let mid_view = m.interner.insert("mid_view");
    let vars = &m.services[&mid].vars;
    assert_eq!(vars[&mv].value, Value::Int { val: 1 });
    assert!(
        matches!(vars[&mv].lock, VarLock::Unlocked),
        "the write lock must be released"
    );
    assert_eq!(
        vars[&mid_own].value,
        Value::Int { val: 2 },
        "a member derived only from local state must still be refreshed: nothing \
         else will ever repair it"
    );
    assert_eq!(
        vars[&mid_view].value,
        Value::Int { val: 2 },
        "a member derived from the node below is recomputed against what that \
         node reports as committed (1 + 1)"
    );
}

/// Hold a transaction on `m` as a participant: it wrote `mid.mv` under a write
/// lock, and has `participants` as sub-participants. Returns its id and the
/// locked key.
fn hold_participant_txn(
    m: &mut Manager,
    participants: &[&Address],
) -> (TxnId, (ServiceNetId, Symbol)) {
    let mid = m.interner.insert("mid");
    let mv = m.interner.insert("mv");
    let tid = TxnId {
        timestamp: 1,
        node_id: 7,
        iteration: 0,
    };
    let key = (m.service_net_id_for_name(mid), mv);
    m.services
        .get_mut(&mid)
        .unwrap()
        .vars
        .get_mut(&mv)
        .unwrap()
        .lock = VarLock::WriteLocked(tid.clone());
    let mut txn = Transaction::new(tid.clone());
    txn.locked.insert(key.clone());
    txn.written
        .insert(key.clone(), BufferedWrite::Set(Value::Int { val: 1 }));
    txn.participants
        .extend(participants.iter().map(|a| (*a).clone()));
    m.txns.insert(tid.clone(), TxnEntry::new(txn));
    (tid, key)
}

/// The originator must not report success when a participant refused to commit.
#[tokio::test(flavor = "multi_thread")]
async fn test_originator_surfaces_a_participant_commit_failure() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;

    // `mid` originates `mv = 1; do <action on rc>`, so `rc` joins as a
    // participant.
    let [mid, mv] = m.syms(["mid", "mv"]);
    let stmts = vec![
        ActionStmt::Assign {
            name: mv,
            expr: Expr::Literal {
                val: Value::Int { val: 1 },
            },
        },
        ActionStmt::Do(Expr::Literal {
            val: Value::ActionClosure {
                stmts: Vec::new(),
                env: Vec::new(),
                service_net_id: ServiceNetId(format!("{}/rc", rc_addr.0)),
            },
        }),
    ];

    let got_commit = Cell::new(false);
    let result = tokio::select! {
        biased;
        r = m.execute_action(mid, &stmts) => r,
        _ = refuse_decisions(&mut rc_net, REASON, &got_commit, &[]) => {
            unreachable!("the stand-in for rc runs forever")
        }
    };

    let err = result.expect_err(
        "a transaction whose participant refused to commit must not report success: the \
         CLI prints `@test ... passed` on Ok, for a transaction only part of which committed",
    );
    assert!(
        err.to_string().contains(REASON),
        "the participant's reason must reach the caller, got: {err}"
    );
    await_gc_update(&mut m, &mut rc_net).await;
    m.with(assert_committed_locally);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_read_only_commit_keeps_the_previous_binding_and_history() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;
    let [mid, t] = m.syms(["mid", "t"]);
    let program = m.with(|m| parse_resolved(m, "let t = rc.gc;").unwrap());
    let [Stmt::ActionStmt(binding)] = program.as_slice() else {
        panic!("expected one let statement");
    };
    let read_clock = [ClockEntry {
        service: "rc".into(),
        member: "cv".into(),
        counter: 2,
    }];
    let old_env = vec![(t, Value::Int { val: 5 })];
    let mut env = old_env.clone();
    let mut clock = VClock::new();
    let mut code_history = Default::default();
    let got_commit = Cell::new(false);
    let result = tokio::select! {
        r = m.execute_statement(mid, binding, &mut env, &mut clock, &mut code_history) => r,
        _ = refuse_decisions(&mut rc_net, REASON, &got_commit, &read_clock) => unreachable!(),
    };

    assert!(got_commit.get());
    assert!(result.unwrap_err().to_string().contains(REASON));
    assert_eq!(env, old_env);
    assert!(clock.is_empty());
}

/// A participant whose forward of the commit failed reports the failure, and
/// still propagates and still frees its locks.
///
/// The two outcomes are independent: the caller must report the error *and*
/// grant what waits for the freed locks, here a read older than the
/// committing transaction, which then reads the committed value.
#[tokio::test(flavor = "multi_thread")]
async fn test_participant_reports_a_failed_commit_forward_and_still_propagates() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;

    let mid = m.sym("mid");
    let (tid, (_, mv)) = m.with(|m| hold_participant_txn(m, &[&rc_addr]));
    let older = TxnId {
        timestamp: 0,
        ..tid.clone()
    };

    let clock = HashMap::from([((mid, mv), 1)]);
    let got_commit = Cell::new(false);
    let reader = older.clone();
    let (committed, read) = tokio::select! {
        biased;
        c = m.run(move |mut h| async move {
            let mut waiting = h.fork();
            let watched = reader.clone();
            let read = async move { waiting.remote_read_participant(mid, mv, reader).await };
            // The read waits for the lock before the commit releases it
            let commit = async {
                while !h.with(|m| m.waits_for_lock(&watched)) {
                    tokio::task::yield_now().await;
                }
                h.commit_participant(&tid, &clock).await
            };
            tokio::join!(commit, read)
        }) => c,
        _ = refuse_decisions(&mut rc_net, REASON, &got_commit, &[]) => {
            unreachable!("the stand-in for rc runs forever")
        }
    };

    let err = committed.expect_err("a refused commit below must be reported upward");
    assert!(
        err.to_string().contains(REASON),
        "the reason must survive the hop, got: {err}"
    );
    let (value, _, _, _) = read.expect("the freed lock must be granted to what waits for it");
    assert_eq!(value, Value::Int { val: 1 });
    m.abort_participant(&older).await.unwrap();
    await_gc_update(&mut m, &mut rc_net).await;
    m.with(assert_committed_locally);
}

/// A refused commit must not stop the commit loop: every later participant
/// still needs its `Commit`, or it is left prepared and holding locks.
#[tokio::test(flavor = "multi_thread")]
async fn test_every_participant_is_committed_after_one_refuses() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut other_net, other_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;
    let (tid, (_, mv)) = m.with(|m| hold_participant_txn(m, &[&rc_addr, &other_addr]));
    let clock = HashMap::from([((m.sym("mid"), mv), 1)]);

    // Both refuse, so whichever is sent `Commit` first, the other is only
    // reached if the loop keeps going after a failure.
    let (rc_got, other_got) = (Cell::new(false), Cell::new(false));
    let committed = tokio::select! {
        biased;
        c = m.commit_participant(&tid, &clock) => c,
        _ = refuse_decisions(&mut rc_net, "rc refused", &rc_got, &[]) => {
            unreachable!("the stand-in for rc runs forever")
        }
        _ = refuse_decisions(&mut other_net, "other refused", &other_got, &[]) => {
            unreachable!("the other stand-in runs forever")
        }
    };

    assert!(
        rc_got.get() && other_got.get(),
        "every participant must be sent `Commit` (rc: {}, other: {})",
        rc_got.get(),
        other_got.get()
    );
    // Which failure is reported depends on the participant set's iteration
    // order, which means nothing to a caller, so either is accepted.
    let err = committed
        .expect_err("a refused commit must be reported")
        .to_string();
    assert!(
        err.contains("rc refused") || err.contains("other refused"),
        "the error must be one of the participants' reasons, got: {err}"
    );
    await_gc_update(&mut m, &mut rc_net).await;
    m.with(assert_committed_locally);
}

/// The local half of the abort is done all the same: the write is discarded,
/// its lock freed and the transaction gone.
fn assert_aborted_locally(m: &mut Manager) {
    let mid = m.interner.insert("mid");
    let mv = m.interner.insert("mv");
    let var = &m.services[&mid].vars[&mv];
    assert_eq!(var.value, Value::Int { val: 0 });
    assert!(
        matches!(var.lock, VarLock::Unlocked),
        "the write lock must be released"
    );
    assert!(m.txns.is_empty());
}

/// A participant whose forward of the abort failed reports the failure, and
/// still aborts locally. Reporting does not free the locks of the node below
/// (#191), but it makes the leak visible.
#[tokio::test(flavor = "multi_thread")]
async fn test_participant_reports_a_failed_abort_forward_and_still_aborts() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;
    let (tid, _) = m.with(|m| hold_participant_txn(m, &[&rc_addr]));

    let got_commit = Cell::new(false);
    let aborted = tokio::select! {
        biased;
        a = m.abort_participant(&tid) => a,
        _ = refuse_decisions(&mut rc_net, REASON, &got_commit, &[]) => {
            unreachable!("the stand-in for rc runs forever")
        }
    };

    assert!(!got_commit.get(), "an abort must not commit");
    let err = aborted.expect_err("a refused abort below must be reported upward");
    assert!(
        err.to_string().contains(REASON),
        "the reason must survive the hop, got: {err}"
    );
    m.with(assert_aborted_locally);
}

/// A peer's `Abort` is answered only once it has been forwarded, and the
/// `AbortResponse` carries the failure of the node below to the peer.
#[tokio::test(flavor = "multi_thread")]
async fn test_abort_response_reports_a_failed_abort_forward() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut client, client_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;
    let (tid, _) = m.with(|m| hold_participant_txn(m, &[&rc_addr]));
    let abort = MeerkatMessage::Abort {
        request_id: 54,
        txn_id: tid,
        reply_to: client_addr.0.clone(),
    };
    m.inbox()
        .send(NetworkEvent::MessageReceived {
            peer: client.local_peer_id().to_string(),
            msg: abort,
        })
        .unwrap();

    let got_commit = Cell::new(false);
    let received = async {
        loop {
            match client.recv_event().await {
                // Sent while the abort is being forwarded, if that is slow
                Some(NetworkEvent::MessageReceived {
                    msg: MeerkatMessage::WaitParked { .. },
                    ..
                }) => {}
                Some(NetworkEvent::MessageReceived { msg, .. }) => return msg,
                Some(_) => {}
                None => panic!("the client's network closed"),
            }
        }
    };
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            msg = received => msg,
            () = m.serve() => unreachable!("serving runs forever"),
            _ = refuse_decisions(&mut rc_net, REASON, &got_commit, &[]) => {
                unreachable!("the stand-in for rc runs forever")
            }
        }
    })
    .await
    .expect("the abort must be answered");

    assert!(!got_commit.get(), "an abort must not commit");
    let MeerkatMessage::AbortResponse {
        request_id: 54,
        error: Some(error),
    } = response
    else {
        panic!("expected a failed AbortResponse, got {response:?}")
    };
    assert!(error.contains(REASON), "got: {error}");
    m.with(assert_aborted_locally);
}

/// Stand in for a participant that answers a `Commit` with an
/// `AbortResponse`, and an `Abort` with a `CommitResponse`, both claiming
/// success. Runs forever.
async fn answer_with_the_wrong_response(net: &mut NetworkActor) {
    loop {
        let (reply_to, msg) = match net.recv_event().await {
            Some(NetworkEvent::MessageReceived {
                msg:
                    MeerkatMessage::Commit {
                        request_id,
                        reply_to,
                        ..
                    },
                ..
            }) => (
                reply_to,
                MeerkatMessage::AbortResponse {
                    request_id,
                    error: None,
                },
            ),
            Some(NetworkEvent::MessageReceived {
                msg:
                    MeerkatMessage::Abort {
                        request_id,
                        reply_to,
                        ..
                    },
                ..
            }) => (
                reply_to,
                MeerkatMessage::CommitResponse {
                    request_id,
                    success: true,
                    error: None,
                },
            ),
            Some(_) => continue,
            None => panic!("the stand-in's network closed"),
        };
        reply(net, &reply_to, msg).await;
    }
}

/// A participant's answer counts only if it answers the decision it was
/// sent: the other decision's success says nothing about this one.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_decision_answered_with_the_wrong_response_fails() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut other_net, other_addr) = listening().await;
    let mut m = middle_node(&mut rc_net, &rc_addr).await;

    let (tid, (_, mv)) = m.with(|m| hold_participant_txn(m, &[&other_addr]));
    let clock = HashMap::from([((m.sym("mid"), mv), 1)]);
    let committed = tokio::select! {
        c = m.commit_participant(&tid, &clock) => c,
        () = answer_with_the_wrong_response(&mut other_net) => unreachable!(),
    };
    let err = committed.expect_err("an AbortResponse does not acknowledge a commit");
    assert!(
        err.to_string().contains("Unexpected reply to commit"),
        "{err}"
    );

    let (tid, _) = m.with(|m| hold_participant_txn(m, &[&other_addr]));
    let aborted = tokio::select! {
        a = m.abort_participant(&tid) => a,
        () = answer_with_the_wrong_response(&mut other_net) => unreachable!(),
    };
    let err = aborted.expect_err("a CommitResponse does not acknowledge an abort");
    assert!(
        err.to_string().contains("Unexpected reply to abort"),
        "{err}"
    );
}
