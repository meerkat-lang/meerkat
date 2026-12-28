//! Glitch freedom when the participants of one transaction commit
//! independently, as they will once the coordinator delivers its decision to
//! each participant directly (flat delivery, slice D3 of
//! `docs/plan/distributed-transactions-plan.md`). These are the two checks
//! of spike S1, from "Releasing locks at each node's commit" in
//! `docs/design/distributed-transactions.md`.
//!
//! The setup is #191's: one transaction writes `mid.mv` and `rc.cv`, and
//! `def mid_view = mv + rc.gc` reads both. `mid` commits its half with no
//! participants of its own, so it doesn't forward the commit to `rc`. That
//! stands in for a coordinator whose `Commit` to `rc` is delayed. The
//! stand-in for `rc` behaves as a participant still holding the
//! transaction's write lock on `cv`: it serves the old `gc = 1` with its old
//! clock to unlocked reads and subscriptions, and holds transactional reads,
//! until the test commits it. It then pushes `gc = 11` with the
//! transaction's clock to its subscribers and answers the held reads.

use meerkat_lib::net::ast::NetValue;
use meerkat_lib::net::{
    Address, ClockEntry, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent,
};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};
use meerkat_lib::runtime::testing::{listening, TestNode};
use meerkat_lib::runtime::txn::{BufferedWrite, Transaction, TxnEntry, TxnId};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

const CODE: &str = "
    service rc {
        var cv = 1;
        pub def gc = cv;
    }
    service mid {
        var mv = 0;
        var out = 0;
        pub def mid_view = mv + rc.gc;
    }
";

/// `rc`'s commit, once the test releases it: the transaction's one clock
type Release = RefCell<Option<Vec<ClockEntry>>>;

fn transaction_clock() -> Vec<ClockEntry> {
    let entry = |service: &str, member: &str| ClockEntry {
        service: service.into(),
        member: member.into(),
        counter: 1,
    };
    vec![entry("mid", "mv"), entry("rc", "cv")]
}

async fn reply(net: &mut NetworkActor, to: &str, msg: MeerkatMessage) {
    let _ = net
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(to),
            msg,
        })
        .await;
}

fn gc_update(listener: &(String, String), value: i32, clock: Vec<ClockEntry>) -> MeerkatMessage {
    MeerkatMessage::Update {
        listener_service: listener.0.clone(),
        listener_def: listener.1.clone(),
        source_service: "rc".to_string(),
        member: "gc".to_string(),
        value: NetValue::Int { val: value },
        clock,
        sources: Some(vec![("rc".into(), "cv".into())]),
    }
}

fn gc_lookup_response(request_id: u64, value: i32, clock: Vec<ClockEntry>) -> MeerkatMessage {
    MeerkatMessage::LookupResponse {
        request_id,
        value: NetValue::Int { val: value },
        clock: Some(clock),
        sources: Some(vec![("rc".into(), "cv".into())]),
    }
}

/// Stand in for `rc`, as described at the top. Runs forever.
async fn serve_rc(net: &mut NetworkActor, release: &Release) {
    let mut subscribers: Vec<(String, (String, String))> = Vec::new();
    let mut held_reads: Vec<(u64, String)> = Vec::new();
    let mut pushed = false;
    loop {
        let committed = release.borrow().clone();
        if let (Some(clock), false) = (&committed, pushed) {
            pushed = true;
            for (to, listener) in &subscribers {
                reply(net, to, gc_update(listener, 11, clock.clone())).await;
            }
            for (request_id, to) in std::mem::take(&mut held_reads) {
                reply(net, &to, gc_lookup_response(request_id, 11, clock.clone())).await;
            }
        }
        let (value, clock) = match &committed {
            Some(clock) => (11, clock.clone()),
            None => (1, Vec::new()),
        };
        match net.event_rx.try_recv() {
            Ok(NetworkEvent::MessageReceived { msg, .. }) => match msg {
                // A transactional read waits for the write lock on `cv`
                MeerkatMessage::LookupRequest {
                    request_id,
                    reply_to,
                    txn_id: Some(_),
                    ..
                } if committed.is_none() => held_reads.push((request_id, reply_to)),
                MeerkatMessage::LookupRequest {
                    request_id,
                    reply_to,
                    ..
                } => reply(net, &reply_to, gc_lookup_response(request_id, value, clock)).await,
                MeerkatMessage::RequestUpdates {
                    listener_service,
                    listener_def,
                    reply_to,
                    ..
                } => {
                    let listener = (listener_service, listener_def);
                    reply(net, &reply_to, gc_update(&listener, value, clock)).await;
                    subscribers.push((reply_to, listener));
                }
                // The commit of a later reader, which held only a read lock
                MeerkatMessage::Commit {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let msg = MeerkatMessage::CommitResponse {
                        request_id,
                        success: true,
                        error: None,
                    };
                    reply(net, &reply_to, msg).await;
                }
                _ => {}
            },
            Ok(_) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
}

fn mid_view(m: &mut TestNode) -> Value {
    let [mid, mid_view] = m.syms(["mid", "mid_view"]);
    m.stored_value(mid, mid_view)
}

/// Serve `m` until `done` holds or `limit` passes, recording each distinct
/// value `mid_view` takes. Returns whether `done` held.
async fn serve_and_record(
    m: &mut TestNode,
    limit: Duration,
    seen: &mut Vec<Value>,
    mut done: impl FnMut(&Value) -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let v = mid_view(m);
        if seen.last() != Some(&v) {
            seen.push(v.clone());
        }
        if done(&v) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        let _ = tokio::time::timeout(Duration::from_millis(2), m.wait_until(|_| false)).await;
    }
}

/// A node running `CODE` with `rc` at the stand-in, subscribed to `rc.gc`
/// and holding its first `Update`
async fn mid_node(rc_addr: &Address) -> TestNode {
    let (mut m, _) = TestNode::listening(CODE).await;
    m.import("rc", rc_addr);
    let [rc, mid, gc, mid_view] = m.syms(["rc", "mid", "gc", "mid_view"]);
    m.with(|m| {
        let mid_id = m.services[&mid].id.clone();
        m.subscribe_remote(rc, gc, mid_id, mid_view);
    });
    m
}

/// Commit `mid`'s half of the transaction: `mv = 1`, stamped with the
/// transaction's one clock, which also bumps `rc.cv`
async fn commit_mid_half(m: &mut TestNode) {
    let [rc, mid, mv, cv] = m.syms(["rc", "mid", "mv", "cv"]);
    let tid = TxnId {
        timestamp: 1,
        node_id: 7,
        iteration: 0,
    };
    m.with(|m| {
        let mut txn = Transaction::new(tid.clone());
        txn.written.insert(
            (m.service_net_id_for_name(mid), mv),
            BufferedWrite::Set(Value::Int { val: 1 }),
        );
        m.txns.insert(tid.clone(), TxnEntry::new(txn));
    });
    let clock = HashMap::from([((mid, mv), 1), ((rc, cv), 1)]);
    let committed = m.commit_participant(&tid, &clock).await;
    assert!(committed.is_ok(), "mid's local commit: {committed:?}");
}

/// While `rc`'s commit is delayed, `mid_view` must not combine `mid`'s new
/// `mv` with `rc`'s old `gc`: the pending input waits until `gc` arrives
/// with the transaction's clock (#104, section 7.3 of the draft semantics).
#[tokio::test(flavor = "multi_thread")]
async fn a_def_never_combines_one_participants_commit_with_anothers_old_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = mid_node(&rc_addr).await;
    let release = Release::default();
    let mut seen = Vec::new();

    tokio::select! {
        biased;
        _ = async {
            let one = Value::Int { val: 1 };
            let subscribed = serve_and_record(&mut m, Duration::from_secs(10), &mut seen, |v| *v == one);
            assert!(subscribed.await, "before the transaction, mid_view is 0 + 1");

            commit_mid_half(&mut m).await;
            // rc's commit is delayed. No value of mid_view can be awaited
            // here, so watch it for a while.
            serve_and_record(&mut m, Duration::from_millis(500), &mut seen, |_| false).await;

            *release.borrow_mut() = Some(transaction_clock());
            let twelve = Value::Int { val: 12 };
            let caught_up = serve_and_record(&mut m, Duration::from_secs(10), &mut seen, |v| *v == twelve);
            assert!(caught_up.await, "after both commits, mid_view is 1 + 11: {seen:?}");
            assert!(
                !seen.contains(&Value::Int { val: 2 }),
                "mid_view must never be 1 + 1, mid's write with rc's old value: {seen:?}"
            );
        } => {}
        _ = serve_rc(&mut rc_net, &release) => unreachable!("the stand-in runs forever"),
    }
}

/// While `rc`'s commit is delayed, a later transaction on `mid` that reads
/// `mid_view` must read `rc.gc` under a lock at `rc`, and so wait for `rc`'s
/// commit, rather than combine `mid`'s committed `mv` with the value of `gc`
/// cached from propagation.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_read_waits_for_the_delayed_participant() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = mid_node(&rc_addr).await;
    let [mid, mid_view_sym, out] = m.syms(["mid", "mid_view", "out"]);
    let release = Release::default();
    let mut seen = Vec::new();
    let delay = Duration::from_millis(500);

    tokio::select! {
        biased;
        _ = async {
            let one = Value::Int { val: 1 };
            let subscribed = serve_and_record(&mut m, Duration::from_secs(10), &mut seen, |v| *v == one);
            assert!(subscribed.await, "before the transaction, mid_view is 0 + 1");
            commit_mid_half(&mut m).await;

            let read = vec![ActionStmt::Assign {
                name: out,
                expr: Expr::Variable { name: mid_view_sym },
            }];
            let started = std::time::Instant::now();
            let (result, ()) = tokio::join!(m.execute_action(mid, &read), async {
                tokio::time::sleep(delay).await;
                *release.borrow_mut() = Some(transaction_clock());
            });
            assert!(result.is_ok(), "the read commits once rc has: {result:?}");
            assert!(
                started.elapsed() >= delay,
                "the read must wait for rc's commit, not use the cached gc"
            );
            assert_eq!(
                m.stored_value(mid, out),
                Value::Int { val: 12 },
                "out = mv + rc.gc, after both commits"
            );
        } => {}
        _ = serve_rc(&mut rc_net, &release) => unreachable!("the stand-in runs forever"),
    }
}
