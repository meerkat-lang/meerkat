//! Lock waits (#213 PR 5): a transaction older than a lock's holders waits
//! for it with its locks held, and releases grant waiters oldest first under
//! wait-die

use super::*;
use crate::runtime::parser::parse_string;
use crate::runtime::testing::TestNode;
use crate::runtime::txn::VarLock;
use oneshot::error::TryRecvError;

/// A transaction `age` old: a smaller age is older
fn aged(age: u128) -> TxnId {
    TxnId {
        timestamp: age,
        node_id: 1,
        iteration: 0,
    }
}

/// A node running `service s { var x = 0; var y = 0; }`, with `s`, `x`, `y`
async fn node() -> (TestNode, Symbol, Symbol, Symbol) {
    let mut node = TestNode::new("service s { var x = 0; var y = 0; }").await;
    let [s, x, y] = node.syms(["s", "x", "y"]);
    (node, s, x, y)
}

/// Enter each of `tids` on `m`, as an execution of it would
fn enter(m: &mut Manager, tids: &[&TxnId]) -> Vec<TxnExecution> {
    tids.iter().map(|tid| m.enter_txn(tid)).collect()
}

/// Lock what `tid` wants, which must wait
fn must_wait(m: &mut Manager, tid: &TxnId, want: Want) -> Grant {
    match m.lock(tid, want) {
        Err(Blocked::Wait(grant)) => grant,
        other => panic!("expected a wait, got {other:?}"),
    }
}

/// What `grant` received: `None` while it still waits
fn outcome(grant: &mut Grant) -> Option<Result<(), EvalError>> {
    match grant.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Closed) => panic!("the waiter was dropped unanswered"),
    }
}

fn granted(grant: &mut Grant) -> bool {
    matches!(outcome(grant), Some(Ok(())))
}

fn died(grant: &mut Grant) -> bool {
    matches!(outcome(grant), Some(Err(EvalError::WaitDieAbort(_))))
}

/// A waiter granted its lock and then aborted before it runs again fails
/// with the abort, rather than taking the lock again or, here where a
/// younger transaction has taken it meanwhile, registering a wait nothing
/// would end
#[tokio::test]
async fn an_aborted_waiter_does_not_wait_again() {
    let (mut node, s, x, _) = node().await;
    node.run(move |mut h| async move {
        let [holder, waiter, next] = [aged(10), aged(1), aged(11)];
        let mut other = h.fork();
        let _executions = other.with(|m| {
            let guards = enter(m, &[&holder, &waiter, &next]);
            m.lock(&holder, Want::Write(s, x, false)).unwrap();
            guards
        });
        let mut writing = Box::pin(h.locking(|m| m.begin_write(s, x, &waiter)));
        assert!(futures::poll!(writing.as_mut()).is_pending());
        other.with(|m| {
            m.release_all_locks(&holder);
            assert!(matches!(m.abort_txn(&waiter), Ok(None)));
            m.lock(&next, Want::Write(s, x, false)).unwrap();
        });
        assert!(
            matches!(
                futures::poll!(writing.as_mut()),
                std::task::Poll::Ready(Err(EvalError::RunningTransaction(_)))
            ),
            "an aborted execution must fail instead of registering another wait"
        );
    })
    .await;
}

/// The statements of `source`, an action body
fn stmts(node: &mut TestNode, source: &str) -> Vec<ActionStmt> {
    node.with(|m| {
        let program = format!("service t {{ pub def a = action {{ {source} }}; }}");
        let ast = parse_string(&program, &mut m.interner).unwrap();
        let Stmt::Service { decls, .. } = &ast[0] else {
            unreachable!()
        };
        let Decl::DefDecl {
            val: Expr::Action(stmts),
            ..
        } = &decls[0]
        else {
            unreachable!()
        };
        stmts.clone()
    })
}

/// Released in the same step as their registration, a key goes to its oldest
/// waiter, whatever order they came in, and its grant is recorded in that
/// waiter's entry. The younger ones, now behind an older holder, die
#[tokio::test]
async fn release_grants_the_oldest_waiter_and_younger_ones_die() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [holder, t1, t2, t3] = [aged(10), aged(1), aged(2), aged(3)];
        let _executions = enter(m, &[&holder, &t1, &t2, &t3]);
        m.lock(&holder, Want::Write(s, x, false)).unwrap();
        let mut g3 = must_wait(m, &t3, Want::Write(s, x, false));
        let mut g1 = must_wait(m, &t1, Want::Write(s, x, false));
        let mut g2 = must_wait(m, &t2, Want::Write(s, x, false));
        m.release_all_locks(&holder);
        assert!(granted(&mut g1));
        let sid = m.service_net_id_for_name(s);
        assert!(m.txn(&t1).locked.contains(&(sid, x)));
        assert!(matches!(&m.services[&s].vars[&x].lock, VarLock::WriteLocked(t) if *t == t1));
        assert!(died(&mut g2));
        assert!(died(&mut g3));
        assert!(m.waiters.is_empty());
    });
}

/// Readers waiting behind a writer are all granted together
#[tokio::test]
async fn release_grants_every_compatible_waiter() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [holder, r1, r2] = [aged(10), aged(1), aged(2)];
        let _executions = enter(m, &[&holder, &r1, &r2]);
        m.lock(&holder, Want::Write(s, x, false)).unwrap();
        let mut g2 = must_wait(m, &r2, Want::Read(s, x));
        let mut g1 = must_wait(m, &r1, Want::Read(s, x));
        m.release_all_locks(&holder);
        assert!(granted(&mut g1));
        assert!(granted(&mut g2));
    });
}

/// Wait-die holds on every grant, not only those a release makes: an older
/// reader joining the readers a younger writer waits behind makes it die
#[tokio::test]
async fn an_older_reader_makes_a_younger_waiting_writer_die() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [older, writer, reader] = [aged(1), aged(3), aged(5)];
        let _executions = enter(m, &[&older, &writer, &reader]);
        m.lock(&reader, Want::Read(s, x)).unwrap();
        let mut waiting = must_wait(m, &writer, Want::Write(s, x, false));
        assert!(outcome(&mut waiting).is_none());
        m.lock(&older, Want::Read(s, x)).unwrap();
        assert!(died(&mut waiting));
    });
}

/// A service lock waits for each member lock it conflicts with in turn,
/// moving to the next one's queue, and is granted once the last releases
#[tokio::test]
async fn a_service_waiter_moves_to_each_member_it_waits_for() {
    let (mut node, s, x, y) = node().await;
    node.with(|m| {
        let [svc, hx, hy] = [aged(1), aged(10), aged(11)];
        let _executions = enter(m, &[&svc, &hx, &hy]);
        m.lock(&hx, Want::Write(s, x, false)).unwrap();
        m.lock(&hy, Want::Write(s, y, false)).unwrap();
        let mut grant = must_wait(m, &svc, Want::Service(s));
        let sid = m.service_net_id_for_name(s);
        m.release_all_locks(&hx);
        assert!(outcome(&mut grant).is_none());
        assert!(m.waits_for_lock(&svc));
        m.release_all_locks(&hy);
        assert!(granted(&mut grant));
        assert_eq!(m.services[&s].service_lock, Some(svc.clone()));
        assert!(m.txn(&svc).service_locked.contains(&sid));
    });
}

/// A service lock conflicts with every member lock, so wait-die weighs it
/// against the oldest holder of any of them: a requester younger than one
/// dies, whichever members it meets first
#[tokio::test]
async fn a_service_lock_dies_behind_any_older_member_holder() {
    let (mut node, s, x, y) = node().await;
    node.with(|m| {
        let [older, svc, younger] = [aged(1), aged(5), aged(10)];
        let _executions = enter(m, &[&older, &svc, &younger]);
        m.lock(&younger, Want::Write(s, x, false)).unwrap();
        m.lock(&older, Want::Write(s, y, false)).unwrap();
        assert!(matches!(
            m.lock(&svc, Want::Service(s)),
            Err(Blocked::Error(EvalError::WaitDieAbort(_)))
        ));
        assert!(!m.waits_for_lock(&svc));
    });
}

/// A lock request waiting under a committing transaction, while its owner
/// still forwards work, is refused when the owner closes lock admission
/// (`freeze_participants`), and is never granted the lock afterwards, which
/// nothing would then release
#[tokio::test]
async fn closing_lock_admission_ends_a_waiting_lock_request() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [tid, younger] = [aged(1), aged(10)];
        let _executions = enter(m, &[&tid, &younger]);
        m.lock(&younger, Want::Write(s, x, false)).unwrap();
        m.txns.get_mut(&tid).unwrap().state = TxnState::Committing;
        let _nested = m.enter_txn(&tid);
        let mut grant = must_wait(m, &tid, Want::Write(s, x, false));
        m.freeze_participants(&tid);
        assert!(matches!(
            outcome(&mut grant),
            Some(Err(EvalError::RunningTransaction(_)))
        ));
        assert!(matches!(
            m.lock(&tid, Want::Read(s, x)),
            Err(Blocked::Error(_))
        ));
        m.release_all_locks(&younger);
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
    });
}

/// An originator's own abort (`begin_abort`) ends the lock waits of the
/// executions nested in its transaction here, such as a read-back, as a
/// peer's abort does
#[tokio::test]
async fn an_originators_abort_ends_nested_waits() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [tid, younger] = [aged(1), aged(10)];
        let _executions = enter(m, &[&tid, &younger]);
        m.lock(&younger, Want::Write(s, x, false)).unwrap();
        let _nested = m.enter_txn(&tid);
        let mut grant = must_wait(m, &tid, Want::Read(s, x));
        let (_, _forwarding) = m.begin_abort(&tid).unwrap();
        assert!(matches!(
            outcome(&mut grant),
            Some(Err(EvalError::RunningTransaction(_)))
        ));
        assert!(m.waiters.is_empty());
    });
}

/// A holder's upgrade proceeds although an older writer waits for that very
/// holder: no FIFO dependency on the older waiter. With ages T1 < T2 < T3,
/// T2 and T3 read, T1 waits to write and T2 to upgrade; T3's release lets
/// T2 upgrade, and T2's release then lets T1 write
#[tokio::test]
async fn an_upgrade_proceeds_past_an_older_waiting_writer() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [t1, t2, t3] = [aged(1), aged(2), aged(3)];
        let _executions = enter(m, &[&t1, &t2, &t3]);
        m.lock(&t2, Want::Read(s, x)).unwrap();
        m.lock(&t3, Want::Read(s, x)).unwrap();
        let mut writer = must_wait(m, &t1, Want::Write(s, x, false));
        let mut upgrade = must_wait(m, &t2, Want::Write(s, x, false));
        m.release_all_locks(&t3);
        assert!(granted(&mut upgrade));
        assert!(outcome(&mut writer).is_none());
        m.release_all_locks(&t2);
        assert!(granted(&mut writer));
    });
}

/// An abort ends its transaction's wait with an error and takes it off the
/// queue; so does the shutdown deadline, past which a wait is refused at once
#[tokio::test]
async fn abort_and_shutdown_end_waits() {
    let (mut node, s, x, _) = node().await;
    node.with(|m| {
        let [holder, aborted, stopped] = [aged(10), aged(1), aged(2)];
        let _executions = enter(m, &[&holder, &aborted, &stopped]);
        m.lock(&holder, Want::Write(s, x, false)).unwrap();
        let mut grant = must_wait(m, &aborted, Want::Read(s, x));
        assert!(matches!(m.abort_txn(&aborted), Ok(None)));
        assert!(matches!(
            outcome(&mut grant),
            Some(Err(EvalError::RunningTransaction(_)))
        ));
        assert!(m.waiters.is_empty());

        let mut grant = must_wait(m, &stopped, Want::Read(s, x));
        m.stop_waiting();
        assert!(matches!(outcome(&mut grant), Some(Err(_))));
        assert!(m.waiters.is_empty());
        m.shutdown_deadline = Some(TimerInstant::now());
        assert!(matches!(
            m.lock(&stopped, Want::Read(s, x)),
            Err(Blocked::Error(_))
        ));
    });
}

/// A participant's commit, and an abort, grant what waits for the locks they
/// release
#[tokio::test]
async fn commits_and_aborts_grant_waiters() {
    let (mut node, s, x, _) = node().await;
    let incr = stmts(&mut node, "x = x + 1;");
    let wait_behind = |node: &mut TestNode, tid: &TxnId| {
        node.with(|m| {
            let execution = m.enter_txn(tid);
            (must_wait(m, tid, Want::Write(s, x, false)), execution)
        })
    };

    let holder = node.with(|m| TxnId::new(m.node_id));
    node.execute_action_participant(s, &incr, &[], holder.clone())
        .await
        .unwrap();
    let (mut grant, _first) = wait_behind(&mut node, &aged(1));
    let clock = HashMap::from([((s, x), 1)]);
    node.commit_participant(&holder, &clock).await.unwrap();
    assert!(granted(&mut grant));
    node.with(|m| m.release_all_locks(&aged(1)));

    let holder = node.with(|m| TxnId::new(m.node_id));
    node.execute_action_participant(s, &incr, &[], holder.clone())
        .await
        .unwrap();
    let (mut grant, _second) = wait_behind(&mut node, &aged(2));
    node.abort_participant(&holder).await.unwrap();
    assert!(granted(&mut grant));
}

/// A participant action that waits for a lock keeps what it did before: its
/// locks stay held and its writes buffered. Once the younger holder aborts,
/// it resumes where it waited, rather than running again from the start, so
/// `x = x + 1` buffers `1`, not `2`
#[tokio::test]
async fn a_waiting_participant_keeps_its_work_and_resumes() {
    let (mut node, s, x, y) = node().await;
    let younger = node.with(|m| TxnId::new(m.node_id));
    let write = stmts(&mut node, "x = 5;");
    node.execute_action_participant(s, &write, &[], younger.clone())
        .await
        .unwrap();
    let older = aged(1);
    let action = stmts(&mut node, "y = 5; x = x + 1;");
    let result = node
        .run({
            let older = older.clone();
            move |mut h| async move {
                let mut other = h.fork();
                let watched = older.clone();
                let release = async move {
                    while !other.with(|m| m.waits_for_lock(&watched)) {
                        tokio::task::yield_now().await;
                    }
                    other.with(|m| {
                        let sid = m.service_net_id_for_name(s);
                        assert!(m.services[&s].vars[&y].lock.is_held_by(&watched));
                        assert_eq!(
                            m.txn(&watched).written[&(sid, y)],
                            BufferedWrite::Set(Value::Int { val: 5 })
                        );
                    });
                    other.abort_participant(&younger).await.unwrap();
                };
                let run = h.execute_action_participant(s, &action, &[], older);
                tokio::join!(run, release).0
            }
        })
        .await;
    result.unwrap();
    node.with(|m| {
        let sid = m.service_net_id_for_name(s);
        let written = &m.txn(&older).written;
        assert_eq!(
            written[&(sid.clone(), x)],
            BufferedWrite::Set(Value::Int { val: 1 })
        );
        assert_eq!(
            written[&(sid, y)],
            BufferedWrite::Set(Value::Int { val: 5 })
        );
        assert!(m.services[&s].vars[&x].lock.is_held_by(&older));
    });
}

/// A lock request that waits keeps the locks it took and the transaction's
/// earlier work, such as its participants, and completes once the holder
/// releases
#[tokio::test]
async fn a_lock_request_waits_with_its_locks_held() {
    let (mut node, s, x, y) = node().await;
    let younger = node.with(|m| TxnId::new(m.node_id));
    let write = stmts(&mut node, "x = 5;");
    node.execute_action_participant(s, &write, &[], younger.clone())
        .await
        .unwrap();
    let older = aged(1);
    let earlier = Address::new("remote:1234");
    node.with(|m| {
        let mut txn = Transaction::new(older.clone());
        txn.participants.insert(earlier.clone());
        m.txns.insert(older.clone(), TxnEntry::new(txn));
    });
    let services = HashMap::from([(
        "s".to_string(),
        LockGroup {
            service_level_lock: false,
            reads: HashSet::new(),
            writes: HashSet::from(["x".to_string(), "y".to_string()]),
        },
    )]);
    let result = node
        .run({
            let older = older.clone();
            move |mut h| async move {
                let mut other = h.fork();
                let watched = older.clone();
                let release = async move {
                    while !other.with(|m| m.waits_for_lock(&watched)) {
                        tokio::task::yield_now().await;
                    }
                    other.abort_participant(&younger).await.unwrap();
                };
                let request = h.handle_lock_request(older, services);
                tokio::join!(request, release).0
            }
        })
        .await;
    result.unwrap();
    node.with(|m| {
        assert!(m.services[&s].vars[&x].lock.is_held_by(&older));
        assert!(m.services[&s].vars[&y].lock.is_held_by(&older));
        assert_eq!(m.txn(&older).participants, HashSet::from([earlier]));
    });
}

/// Replacing a service waits for its lock, held here by a younger
/// transaction's member lock, and completes once that releases it
#[tokio::test]
async fn service_replacement_waits_for_its_lock() {
    let (mut node, s, x, _) = node().await;
    let younger = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    let write = stmts(&mut node, "x = 5;");
    node.execute_action_participant(s, &write, &[], younger.clone())
        .await
        .unwrap();
    let decls = node.with(|m| {
        let ast = parse_string("service s { var x = 7; }", &mut m.interner).unwrap();
        let Stmt::Service { decls, .. } = &ast[0] else {
            unreachable!()
        };
        decls.clone()
    });
    let result = node
        .run(move |mut h| async move {
            let mut other = h.fork();
            let release = async move {
                let waiting = |m: &Manager| m.txns.keys().any(|t| m.waits_for_lock(t));
                while !other.with(|m| waiting(m)) {
                    tokio::task::yield_now().await;
                }
                other.abort_participant(&younger).await.unwrap();
            };
            tokio::join!(h.create_service(s, decls), release).0
        })
        .await;
    result.unwrap();
    node.with(|m| assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 7 }));
}
