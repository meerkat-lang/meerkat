//! Glitch freedom when the participants of one transaction commit
//! independently, as they will once the coordinator delivers its decision to
//! each participant directly (flat delivery, slice D3 of
//! `docs/plan/distributed-transactions-plan.md`). These are the two checks
//! of spike S1, from "Releasing locks at each node's commit" in
//! `docs/design/distributed-transactions.md`, with each order of the two
//! commits.
//!
//! The setup is #191's: one transaction writes `mid.mv` and `rc.cv`, and
//! `def mid_view = mv + rc.gc` reads both. `mid` commits its half with no
//! participants of its own, so it doesn't forward the commit to `rc`. That
//! stands in for a coordinator whose `Commit` to one of them is delayed.
//!
//! The stand-in for `rc` behaves as a participant still holding the
//! transaction's write lock on `cv`, until the test commits it:
//! - it serves the old `gc = 1` with its old clock to unlocked reads and
//!   subscriptions;
//! - it applies wait-die to transactional reads against the holder: it holds
//!   an older reader's until the commit and refuses a younger one's, as
//!   `Manager` does;
//! - at the commit, it pushes `gc = 11` with the transaction's clock to its
//!   subscribers and answers the held reads.
//!
//! A recorder subscribes to `mid.mid_view` as a remote listener does, so it
//! receives every value `mid` publishes, in order.

use meerkat_lib::net::ast::NetValue;
use meerkat_lib::net::{
    Address, ClockEntry, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent,
};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};
use meerkat_lib::runtime::interpreter::{EvalError, WAIT_DIE_DISPLAY_PREFIX};
use meerkat_lib::runtime::testing::{listening, TestNode};
use meerkat_lib::runtime::txn::{BufferedWrite, Transaction, TxnEntry, TxnId};
use std::cell::{Cell, RefCell};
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

/// How long a test watches for a value that must not appear
const WATCH: Duration = Duration::from_millis(500);

/// How long a test waits for a value that must appear
const LIMIT: Duration = Duration::from_secs(10);

/// The writer, older than any transaction a node mints now: a reader dies
fn old_writer() -> TxnId {
    TxnId {
        timestamp: 1,
        node_id: 7,
        iteration: 0,
    }
}

/// The writer, younger than any transaction a node mints now: a reader waits
fn young_writer() -> TxnId {
    TxnId {
        timestamp: u128::MAX,
        node_id: 7,
        iteration: 0,
    }
}

/// The transaction's one clock, as the coordinator would send it
fn transaction_clock() -> Vec<ClockEntry> {
    let entry = |service: &str, member: &str| ClockEntry {
        service: service.into(),
        member: member.into(),
        counter: 1,
    };
    vec![entry("mid", "mv"), entry("rc", "cv")]
}

/// The stand-in for `rc`'s state, shared with the test
struct Rc {
    /// The transaction holding the write lock on `cv`
    holder: TxnId,
    /// `rc`'s commit, once the test releases it
    committed: RefCell<Option<Vec<ClockEntry>>>,
    /// Transactional reads held for the lock
    held: Cell<usize>,
    /// Transactional reads refused under wait-die
    died: Cell<usize>,
}

impl Rc {
    fn new(holder: TxnId) -> Self {
        Rc {
            holder,
            committed: RefCell::new(None),
            held: Cell::new(0),
            died: Cell::new(0),
        }
    }

    fn commit(&self) {
        *self.committed.borrow_mut() = Some(transaction_clock());
    }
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
async fn serve_rc(net: &mut NetworkActor, rc: &Rc) {
    let mut subscribers: Vec<(String, (String, String))> = Vec::new();
    let mut held_reads: Vec<(u64, String)> = Vec::new();
    let mut pushed = false;
    loop {
        let committed = rc.committed.borrow().clone();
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
                // Wait-die on the write lock on `cv`: an older reader waits
                // for the holder, and a younger one dies
                MeerkatMessage::LookupRequest {
                    request_id,
                    reply_to,
                    txn_id: Some(reader),
                    ..
                } if committed.is_none() => {
                    if reader < rc.holder {
                        rc.held.set(rc.held.get() + 1);
                        held_reads.push((request_id, reply_to));
                    } else {
                        rc.died.set(rc.died.get() + 1);
                        let error = format!("{WAIT_DIE_DISPLAY_PREFIX}cv is write-locked");
                        let msg = MeerkatMessage::LookupError { request_id, error };
                        reply(net, &reply_to, msg).await;
                    }
                }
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
                // The commit or abort of a later reader, which held at most a
                // read lock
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
                MeerkatMessage::Abort {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let msg = MeerkatMessage::AbortResponse {
                        request_id,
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

/// Subscribe to `mid.mid_view` at `mid_addr` and append each value `mid`
/// publishes to `seen`. Runs forever.
async fn record(
    net: &mut NetworkActor,
    own: &Address,
    mid_addr: &Address,
    seen: &RefCell<Vec<i32>>,
) {
    let subscribe = MeerkatMessage::RequestUpdates {
        request_id: 1,
        service: "mid".into(),
        member: "mid_view".into(),
        listener_service: "recorder".into(),
        listener_def: "view".into(),
        reply_to: own.0.clone(),
    };
    reply(net, &mid_addr.0, subscribe).await;
    loop {
        match net.event_rx.try_recv() {
            Ok(NetworkEvent::MessageReceived {
                msg:
                    MeerkatMessage::Update {
                        member,
                        value: NetValue::Int { val },
                        ..
                    },
                ..
            }) if member == "mid_view" => seen.borrow_mut().push(val),
            Ok(_) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
}

/// Serve `m` until the recorder has seen `value` or `limit` passes. Returns
/// whether it has.
async fn serve_until_seen(
    m: &mut TestNode,
    seen: &RefCell<Vec<i32>>,
    value: i32,
    limit: Duration,
) -> bool {
    let reached = m.wait_until(|_| seen.borrow().contains(&value));
    tokio::time::timeout(limit, reached).await.is_ok()
}

/// Serve `m` for `limit`, so that whatever it would publish is published
async fn serve_for(m: &mut TestNode, limit: Duration) {
    let _ = tokio::time::timeout(limit, m.wait_until(|_| false)).await;
}

/// A node running `CODE` with `rc` at the stand-in, subscribed to `rc.gc`,
/// and its address
async fn mid_node(rc_addr: &Address) -> (TestNode, Address) {
    let (mut m, addr) = TestNode::listening(CODE).await;
    m.import("rc", rc_addr);
    let [rc, mid, gc, mid_view] = m.syms(["rc", "mid", "gc", "mid_view"]);
    m.with(|m| {
        let mid_id = m.services[&mid].id.clone();
        m.subscribe_remote(rc, gc, mid_id, mid_view);
    });
    (m, addr)
}

/// Commit `mid`'s half of the transaction `tid`: `mv = 1`, stamped with the
/// transaction's one clock, which also bumps `rc.cv`
async fn commit_mid_half(m: &mut TestNode, tid: &TxnId) {
    let [rc, mid, mv, cv] = m.syms(["rc", "mid", "mv", "cv"]);
    m.with(|m| {
        let mut txn = Transaction::new(tid.clone());
        txn.written.insert(
            (m.service_net_id_for_name(mid), mv),
            BufferedWrite::Set(Value::Int { val: 1 }),
        );
        m.txns.insert(tid.clone(), TxnEntry::new(txn));
    });
    let clock = HashMap::from([((mid, mv), 1), ((rc, cv), 1)]);
    let committed = m.commit_participant(tid, &clock).await;
    assert!(committed.is_ok(), "mid's local commit: {committed:?}");
}

/// `out = mid_view`, a later transaction on `mid` that reads `mid_view`
fn read_mid_view(m: &mut TestNode) -> Vec<ActionStmt> {
    let [out, mid_view] = m.syms(["out", "mid_view"]);
    vec![ActionStmt::Assign {
        name: out,
        expr: Expr::Variable { name: mid_view },
    }]
}

fn out(m: &mut TestNode) -> Value {
    let [mid, out] = m.syms(["mid", "out"]);
    m.stored_value(mid, out)
}

/// While `rc`'s commit is delayed, `mid_view` must not combine `mid`'s new
/// `mv` with `rc`'s old `gc`: the pending input waits until `gc` arrives
/// with the transaction's clock (#104, section 7.3 of the draft semantics).
#[tokio::test(flavor = "multi_thread")]
async fn a_def_never_combines_one_participants_commit_with_anothers_old_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut rec_net, rec_addr) = listening().await;
    let (mut m, mid_addr) = mid_node(&rc_addr).await;
    let rc = Rc::new(old_writer());
    let seen = RefCell::new(Vec::new());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_seen(&mut m, &seen, 1, LIMIT).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {seen:?}");

            commit_mid_half(&mut m, &old_writer()).await;
            // rc's commit is delayed. No value of mid_view can be awaited
            // here, so serve mid for a while.
            serve_for(&mut m, WATCH).await;

            rc.commit();
            let caught_up = serve_until_seen(&mut m, &seen, 12, LIMIT).await;
            assert!(caught_up, "after both commits, mid_view is 1 + 11: {seen:?}");
            assert_eq!(
                *seen.borrow(),
                [1, 12],
                "mid_view must never be 1 + 1, mid's write with rc's old value"
            );
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
        _ = record(&mut rec_net, &rec_addr, &mid_addr, &seen) => unreachable!("the recorder runs forever"),
    }
}

/// The other order: while `mid`'s commit is delayed, `mid_view` must not
/// combine `rc`'s new `gc` with `mid`'s old `mv`.
#[tokio::test(flavor = "multi_thread")]
async fn a_def_never_combines_the_remote_commit_with_the_local_old_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut rec_net, rec_addr) = listening().await;
    let (mut m, mid_addr) = mid_node(&rc_addr).await;
    let rc = Rc::new(old_writer());
    let seen = RefCell::new(Vec::new());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_seen(&mut m, &seen, 1, LIMIT).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {seen:?}");

            rc.commit();
            // mid's commit is delayed, so gc = 11 must wait for it
            serve_for(&mut m, WATCH).await;

            commit_mid_half(&mut m, &old_writer()).await;
            let caught_up = serve_until_seen(&mut m, &seen, 12, LIMIT).await;
            assert!(caught_up, "after both commits, mid_view is 1 + 11: {seen:?}");
            assert_eq!(
                *seen.borrow(),
                [1, 12],
                "mid_view must never be 0 + 11, rc's write with mid's old value"
            );
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
        _ = record(&mut rec_net, &rec_addr, &mid_addr, &seen) => unreachable!("the recorder runs forever"),
    }
}

/// While `rc`'s commit is delayed, a later transaction on `mid` that reads
/// `mid_view` must read `rc.gc` under a lock at `rc`, rather than combine
/// `mid`'s committed `mv` with the value of `gc` cached from propagation.
/// Older than the writer, it waits for `rc`'s commit.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_reader_waits_for_the_delayed_participant() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut rec_net, rec_addr) = listening().await;
    let (mut m, mid_addr) = mid_node(&rc_addr).await;
    let mid = m.sym("mid");
    let read = read_mid_view(&mut m);
    let rc = Rc::new(young_writer());
    let seen = RefCell::new(Vec::new());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_seen(&mut m, &seen, 1, LIMIT).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {seen:?}");
            commit_mid_half(&mut m, &young_writer()).await;

            let finished = Cell::new(false);
            let reader = async {
                let result = m.execute_action(mid, &read).await;
                finished.set(true);
                result
            };
            let releaser = async {
                while rc.held.get() == 0 {
                    assert!(!finished.get(), "the read finished without reading rc under a lock");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                assert!(
                    !finished.get(),
                    "the read must wait for rc's commit, not use the cached gc"
                );
                rc.commit();
            };
            let (result, ()) = tokio::join!(reader, releaser);
            assert!(result.is_ok(), "the read commits once rc has: {result:?}");
            assert_eq!(rc.died.get(), 0, "an older reader waits rather than dies");
            assert_eq!(out(&mut m), Value::Int { val: 12 }, "out = mv + rc.gc, after both commits");
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
        _ = record(&mut rec_net, &rec_addr, &mid_addr, &seen) => unreachable!("the recorder runs forever"),
    }
}

/// As above, with a reader younger than the writer: it dies at `rc`, on each
/// retry, rather than commit `out = 2` from the cached `gc`. Once `rc` has
/// committed, the same read commits `out = 12`. A reader that exhausts its
/// retries is a liveness question (#345), separate from S1's safety one.
#[tokio::test(flavor = "multi_thread")]
async fn a_younger_reader_dies_rather_than_read_the_cached_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let (mut rec_net, rec_addr) = listening().await;
    let (mut m, mid_addr) = mid_node(&rc_addr).await;
    let mid = m.sym("mid");
    let read = read_mid_view(&mut m);
    let rc = Rc::new(old_writer());
    let seen = RefCell::new(Vec::new());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_seen(&mut m, &seen, 1, LIMIT).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {seen:?}");
            commit_mid_half(&mut m, &old_writer()).await;

            let result = m.execute_action(mid, &read).await;
            assert!(
                matches!(result, Err(EvalError::WaitDieAbort(_))),
                "the reader dies at rc on every attempt: {result:?}"
            );
            assert!(rc.died.get() > 1, "the reader retried, reading rc each time");
            assert_eq!(out(&mut m), Value::Int { val: 0 }, "no attempt commits a mixed out");

            rc.commit();
            let caught_up = serve_until_seen(&mut m, &seen, 12, LIMIT).await;
            assert!(caught_up, "after both commits, mid_view is 1 + 11: {seen:?}");
            let result = m.execute_action(mid, &read).await;
            assert!(result.is_ok(), "the read commits once rc has: {result:?}");
            assert_eq!(out(&mut m), Value::Int { val: 12 }, "out = mv + rc.gc, after both commits");
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
        _ = record(&mut rec_net, &rec_addr, &mid_addr, &seen) => unreachable!("the recorder runs forever"),
    }
}
