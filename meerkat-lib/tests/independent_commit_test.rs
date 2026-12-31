//! Glitch freedom when the participants of one transaction commit
//! independently, as they will once the coordinator delivers its decision to
//! each participant directly (flat delivery, slice D3 of
//! `docs/plan/distributed-transactions-plan.md`). These are the two checks
//! of spike S1, from "Releasing locks at each node's commit" in
//! `docs/design/distributed-transactions.md`. The propagation checks cover
//! both commit orders; the transactional-read checks commit `mid` first
//! while delaying `rc`.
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
//! `mid` logs every value its defs install (`Manager::def_installs`), so a
//! test checks each value `mid_view` takes, including those of batches a
//! later batch replaced before propagation sent them. The log is written as
//! `mid` installs, so once it shows a value, every earlier one is there.

use meerkat_lib::net::ast::NetValue;
use meerkat_lib::net::{
    Address, ClockEntry, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent,
};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};
use meerkat_lib::runtime::interpreter::{EvalError, WAIT_DIE_DISPLAY_PREFIX};
use meerkat_lib::runtime::testing::{listening, TestNode};
use meerkat_lib::runtime::txn::{BufferedWrite, CodeVersions, Transaction, TxnEntry, TxnId};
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
        code_versions: CodeVersions::from([("rc/cv".into(), 0), ("rc/gc".into(), 0)]),
    }
}

fn gc_lookup_response(request_id: u64, value: i32, clock: Vec<ClockEntry>) -> MeerkatMessage {
    MeerkatMessage::LookupResponse {
        request_id,
        value: NetValue::Int { val: value },
        clock: Some(clock),
        sources: Some(vec![("rc".into(), "cv".into())]),
        code_versions: CodeVersions::from([("rc/cv".into(), 0), ("rc/gc".into(), 0)]),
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

/// The values `mid_view` has installed, in order, without repeats
fn installs(m: &mut TestNode) -> Vec<i32> {
    let [mid, mid_view] = m.syms(["mid", "mid_view"]);
    let mut values: Vec<i32> = m.with(|m| {
        let installs = m.def_installs.as_ref().expect("mid_node turns the log on");
        installs
            .iter()
            .filter(|(svc, def, _)| (*svc, *def) == (mid, mid_view))
            .map(|(_, _, value)| match value {
                Value::Int { val } => *val,
                other => panic!("mid_view is an int, not {other:?}"),
            })
            .collect()
    });
    values.dedup();
    values
}

/// Serve `m` until `mid_view` has installed `value`, or `LIMIT` passes.
/// Returns whether it has
async fn serve_until_installed(m: &mut TestNode, value: i32) -> bool {
    let [mid, mid_view] = m.syms(["mid", "mid_view"]);
    let wanted = (mid, mid_view, Value::Int { val: value });
    let installed = m.wait_until(|m| {
        let installs = m.def_installs.as_ref().expect("mid_node turns the log on");
        installs.contains(&wanted)
    });
    tokio::time::timeout(LIMIT, installed).await.is_ok()
}

/// A node running `CODE` with `rc` at the stand-in, subscribed to `rc.gc`,
/// logging the values its defs install
async fn mid_node(rc_addr: &Address) -> TestNode {
    let (mut m, _) = TestNode::listening(CODE).await;
    m.import("rc", rc_addr);
    let [rc, mid, gc, mid_view] = m.syms(["rc", "mid", "gc", "mid_view"]);
    m.with(|m| {
        m.def_installs = Some(Vec::new());
        let mid_id = m.services[&mid].id.clone();
        m.subscribe_remote(rc, gc, mid_id, mid_view);
    });
    m
}

/// Commit `mid`'s half of the transaction `tid`: `mv = 1`, stamped with the
/// transaction's one clock, which also bumps `rc.cv`. Propagation runs within
/// the commit, so whatever it installs is logged when this returns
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
async fn a_def_never_combines_the_local_commit_with_the_remote_old_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = mid_node(&rc_addr).await;
    let rc = Rc::new(old_writer());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_installed(&mut m, 1).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {:?}", installs(&mut m));

            commit_mid_half(&mut m, &old_writer()).await;
            assert_eq!(
                installs(&mut m),
                [1],
                "while rc's commit is delayed, mid_view must not be 1 + 1, mid's write with rc's old value"
            );

            rc.commit();
            let caught_up = serve_until_installed(&mut m, 12).await;
            assert!(caught_up, "after both commits, mid_view is 1 + 11: {:?}", installs(&mut m));
            assert_eq!(installs(&mut m), [1, 12], "mid_view goes from before to after");
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
    }
}

/// The other order: while `mid`'s commit is delayed, `mid_view` must not
/// combine `rc`'s new `gc` with `mid`'s old `mv`.
#[tokio::test(flavor = "multi_thread")]
async fn a_def_never_combines_the_remote_commit_with_the_local_old_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = mid_node(&rc_addr).await;
    let [rc_svc, gc, mid, mid_view] = m.syms(["rc", "gc", "mid", "mid_view"]);
    let rc = Rc::new(old_writer());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_installed(&mut m, 1).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {:?}", installs(&mut m));

            rc.commit();
            // The newest delivered input, whether pending or incorporated.
            let delivered = m.wait_until(|m| {
                m.services[&mid].dep_cache.get(&mid_view)
                    .and_then(|inputs| inputs.get(&(rc_svc, gc)))
                    .and_then(|input| input.newest())
                    .is_some_and(|(value, _, _, _)| value == &Value::Int { val: 11 })
            });
            assert!(
                tokio::time::timeout(LIMIT, delivered).await.is_ok(),
                "rc's commit reaches mid before mid's own"
            );
            assert_eq!(
                installs(&mut m),
                [1],
                "with mid's commit delayed, mid_view must not be 0 + 11, rc's write with mid's old value"
            );

            commit_mid_half(&mut m, &old_writer()).await;
            assert_eq!(installs(&mut m), [1, 12], "mid's commit releases rc's pending write");
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
    }
}

/// While `rc`'s commit is delayed, a later transaction on `mid` that reads
/// `mid_view` must read `rc.gc` under a lock at `rc`, rather than combine
/// `mid`'s committed `mv` with the value of `gc` cached from propagation.
/// Older than the writer, it waits for `rc`'s commit.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_reader_waits_for_the_delayed_participant() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = mid_node(&rc_addr).await;
    let mid = m.sym("mid");
    let read = read_mid_view(&mut m);
    let rc = Rc::new(young_writer());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_installed(&mut m, 1).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {:?}", installs(&mut m));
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
            let (result, ()) = tokio::time::timeout(LIMIT, async { tokio::join!(reader, releaser) })
                .await
                .expect("the read and rc's commit finish within LIMIT");
            assert!(result.is_ok(), "the read commits once rc has: {result:?}");
            assert_eq!(rc.died.get(), 0, "an older reader waits rather than dies");
            assert_eq!(out(&mut m), Value::Int { val: 12 }, "out = mv + rc.gc, after both commits");
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
    }
}

/// As above, with a reader younger than the writer: it dies at `rc`, on each
/// retry, rather than commit `out = 2` from the cached `gc`. Once `rc` has
/// committed, the same read commits `out = 12`. A reader that exhausts its
/// retries is a liveness question (#345), separate from S1's safety one.
#[tokio::test(flavor = "multi_thread")]
async fn a_younger_reader_dies_rather_than_read_the_cached_value() {
    let (mut rc_net, rc_addr) = listening().await;
    let mut m = mid_node(&rc_addr).await;
    let mid = m.sym("mid");
    let read = read_mid_view(&mut m);
    let rc = Rc::new(old_writer());

    tokio::select! {
        biased;
        _ = async {
            let subscribed = serve_until_installed(&mut m, 1).await;
            assert!(subscribed, "before the transaction, mid_view is 0 + 1: {:?}", installs(&mut m));
            commit_mid_half(&mut m, &old_writer()).await;

            let result = m.execute_action(mid, &read).await;
            assert!(
                matches!(result, Err(EvalError::WaitDieAbort(_))),
                "the reader dies at rc on every attempt: {result:?}"
            );
            assert!(rc.died.get() > 1, "the reader retried, reading rc each time");
            assert_eq!(out(&mut m), Value::Int { val: 0 }, "no attempt commits a mixed out");

            rc.commit();
            let caught_up = serve_until_installed(&mut m, 12).await;
            assert!(caught_up, "after both commits, mid_view is 1 + 11: {:?}", installs(&mut m));
            let result = m.execute_action(mid, &read).await;
            assert!(result.is_ok(), "the read commits once rc has: {result:?}");
            assert_eq!(out(&mut m), Value::Int { val: 12 }, "out = mv + rc.gc, after both commits");
        } => {}
        _ = serve_rc(&mut rc_net, &rc) => unreachable!("the stand-in runs forever"),
    }
}
