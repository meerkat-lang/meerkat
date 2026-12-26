//! Transaction-local reactivity: a transaction must see its own writes
//! reflected in the derived members (`def`s) computed from them, locally and
//! across nodes, while `var`s stay non-reactive.
//!
//! Outside a transaction a `def` is a stored value, refreshed by propagation
//! after commit. Inside one it is computed on read from the transaction's
//! view (task 12), so it reflects the transaction's own buffered writes.

use meerkat_lib::net::Address;
use meerkat_lib::runtime::ast::{ActionStmt, Decl, Expr, Stmt, Value};
use meerkat_lib::runtime::interpreter::EvalError;
use meerkat_lib::runtime::manager::InputState;
use meerkat_lib::runtime::parser::parse_string;
use meerkat_lib::runtime::testing::TestNode;
use meerkat_lib::runtime::txn::{Transaction, TxnEntry, TxnId, VClock, VarLock};
use std::collections::HashSet;

/// The address of a node that is not there
const UNREACHABLE: &str = "/ip4/127.0.0.1/tcp/1/p2p/12D3KooWTest";

/// A node running Meerkat source, after the static checks the CLI runs, and
/// the program's `@test` blocks
async fn setup(code: &str) -> (TestNode, Vec<(String, Vec<ActionStmt>)>) {
    let mut node = TestNode::new(code).await;
    let tests = node.with(|m| {
        let ast = parse_string(code, &mut m.interner).expect("valid syntax");
        ast.into_iter()
            .filter_map(|s| match s {
                Stmt::Test {
                    service_name,
                    stmts,
                } => Some((m.interner.get(service_name).to_string(), stmts)),
                _ => None,
            })
            .collect()
    });
    (node, tests)
}

/// Run one `@test` block's statements as a single transaction.
///
/// The CLI no longer does this: since PR #201 each `do` in an `@test` block is
/// its own transaction. Running the block as one action is what puts a write
/// and the reads that depend on it in the same transaction.
async fn run_test_block(
    m: &mut TestNode,
    service: &str,
    stmts: &[ActionStmt],
) -> Result<(), EvalError> {
    let svc = m.sym(service);
    m.execute_action(svc, stmts).await
}

/// The statements of `action { <body> }`, resolved in the service that runs
/// them
fn action(m: &mut TestNode, body: &str) -> Vec<ActionStmt> {
    let source = format!("service tmp {{ pub def a = action {{ {body} }}; }}");
    let ast = m.with(|m| parse_string(&source, &mut m.interner).unwrap());
    match &ast[0] {
        Stmt::Service { decls, .. } => match &decls[0] {
            Decl::DefDecl {
                val: Expr::Action(stmts),
                ..
            } => stmts.clone(),
            _ => panic!("expected an action"),
        },
        _ => panic!("expected a service"),
    }
}

/// Create a service from source after startup, as a code update would
async fn create(m: &mut TestNode, source: &str) -> Result<(), EvalError> {
    let ast = m.with(|m| parse_string(source, &mut m.interner).unwrap());
    let Stmt::Service { name, decls } = ast[0].clone() else {
        panic!("expected a service")
    };
    m.create_service(name, decls).await
}

#[tokio::test]
async fn test_block_carries_committed_history_between_statements() {
    let (mut m, blocks) = setup(
        "service s { var u = 0; pub def d = u; }
         service c { var direct = 0; var x = 0; var next = 0; var separate = 0; }
         @test(s) { u = 7; }
         @test(c) { direct = s.d + 1; }
         @test(c) { let t = s.d; x = t + 1; assert(direct == 8); next = 42; }
         @test(c) { separate = 42; }",
    )
    .await;
    for (service, stmts) in blocks {
        let svc = m.sym(&service);
        m.execute_test_block(svc, &stmts).await.unwrap();
    }

    let [s, u, c, direct, x, next, separate] =
        m.syms(["s", "u", "c", "direct", "x", "next", "separate"]);
    m.with(|m| {
        let vars = &m.services[&c].vars;
        for dest in [direct, x] {
            assert_eq!(vars[&dest].value, Value::Int { val: 8 });
            assert_eq!(
                vars[&dest].vector_clock,
                VClock::from([((s, u), 1), ((c, dest), 1)])
            );
        }
        assert_eq!(
            vars[&next].vector_clock,
            VClock::from([((s, u), 1), ((c, x), 1), ((c, direct), 1), ((c, next), 1)])
        );
        assert_eq!(
            vars[&separate].vector_clock,
            VClock::from([((c, separate), 1)])
        );
    });
}

#[tokio::test(start_paused = true)]
async fn test_block_read_and_write_respect_a_participants_write_lock() {
    let (mut m, blocks) = setup(
        "service s { var x = 0; }
         @test(s) { x = 99; }
         @test(s) { assert(x == 0); }
         @test(s) { x = 42; }",
    )
    .await;
    let [s, x] = m.syms(["s", "x"]);
    let tid = m.with(|m| TxnId::new(m.node_id));
    m.execute_action_participant(s, &blocks[0].1, &[], tid.clone())
        .await
        .unwrap();
    for (_, stmts) in &blocks[1..] {
        let error = m.execute_test_block(s, stmts).await.unwrap_err();
        assert!(matches!(error, EvalError::WaitDieAbort(_)));
    }
    m.with(|m| {
        let state = &m.services[&s].vars[&x];
        assert_eq!(state.value, Value::Int { val: 0 });
        assert!(matches!(&state.lock, VarLock::WriteLocked(holder) if holder == &tid));
    });
    m.abort_participant(&tid).await;
    m.execute_test_block(s, &blocks[2].1).await.unwrap();
    let x = m.with(|m| m.services[&s].vars[&x].value.clone());
    assert_eq!(x, Value::Int { val: 42 });
}

#[tokio::test]
async fn failed_statement_keeps_the_previous_bindings_writes_and_clock() {
    let (mut m, blocks) = setup(
        "service s { var x = 0; var y = 0; }
         @test(s) { y = 7; }
         @test(s) {
             let saved = 5;
             x = saved;
             for i in 0..2 {
                 let local = y;
                 do action { x = x + 1; };
                 assert(i == 0);
             }
         }",
    )
    .await;
    let [s, x, y, saved] = m.syms(["s", "x", "y", "saved"]);
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
    let stmts = &blocks[1].1;
    let mut env = Vec::new();
    let mut clock = VClock::new();
    for stmt in &stmts[..2] {
        m.execute_statement(s, stmt, &mut env, &mut clock)
            .await
            .unwrap();
    }
    let error = m
        .execute_statement(s, &stmts[2], &mut env, &mut clock)
        .await
        .unwrap_err();
    assert!(matches!(error, EvalError::AssertionError(_)));
    assert_eq!(env, vec![(saved, Value::Int { val: 5 })]);
    assert_eq!(clock, VClock::from([((s, x), 1)]));
    m.with(|m| {
        let vars = &m.services[&s].vars;
        assert_eq!(vars[&x].value, Value::Int { val: 5 });
        assert_eq!(vars[&x].vector_clock, clock);
        assert!(matches!(vars[&x].lock, VarLock::Unlocked));
        assert!(matches!(vars[&y].lock, VarLock::Unlocked));
    });
}

/// A transaction that writes `x` must see `def y = x + 1` refreshed, including
/// through a chain of defs, and the committed values must agree afterwards.
///
/// The second write checks invalidation (task 12, §3a): the defs refreshed
/// after the first write must be refreshed again, not served from the
/// transaction's cache.
#[tokio::test]
async fn test_local_def_chain_refreshed_within_transaction() {
    let (mut m, tests) = setup(
        "
        service s {
            var x = 0;
            pub def y = x + 1;
            pub def z = y * 2;
        }
        @test(s) {
            assert(y == 1);
            assert(z == 2);
            x = 4;
            assert(y == 5);
            assert(z == 10);
            x = 6;
            assert(y == 7);
            assert(z == 14);
        }
        @test(s) {
            assert(x == 6);
            assert(y == 7);
            assert(z == 14);
        }
        ",
    )
    .await;
    for (svc, stmts) in &tests {
        run_test_block(&mut m, svc, stmts).await.unwrap();
    }
}

/// A def refreshed inside a transaction is buffered like any other write: an
/// aborted transaction must not leave the refreshed value behind.
///
/// The transaction must reach its last statement and fail there. Failing
/// earlier, at the read of `y`, would leave nothing to roll back and pass the
/// checks below without testing anything.
#[tokio::test]
async fn test_aborted_txn_leaves_def_unchanged() {
    let (mut m, tests) = setup(
        "
        service s {
            var x = 0;
            pub def y = x + 1;
        }
        @test(s) {
            x = x + 41;
            assert(y == 42);
            assert(x == 999);
        }
        ",
    )
    .await;
    let (svc, stmts) = &tests[0];
    let err = run_test_block(&mut m, svc, stmts)
        .await
        .expect_err("the last assertion fails, aborting the transaction");
    assert!(
        err.to_string().contains("x == 999"),
        "the transaction must fail at its last assertion, after refreshing `y`, got: {err}"
    );

    let s = m.sym("s");
    let x = m.sym("x");
    let y = m.sym("y");
    assert_eq!(m.lookup(x, s, None).await.unwrap(), Value::Int { val: 0 });
    assert_eq!(m.lookup(y, s, None).await.unwrap(), Value::Int { val: 1 });
}

/// A `var` is a leaf, not a reactive member: per `docs/internals/statics.md` its
/// initializer may read other members but it never propagates changes. This
/// holds for a cross-service initializer too, which is the case that used to
/// register a listener no recompute could ever satisfy.
///
/// The write commits before the checks, so this tests propagation, which a
/// `var` must not take part in. A def over another service read in the same
/// transaction as the write is the next test.
#[tokio::test]
async fn test_var_initialized_from_another_service_is_not_reactive() {
    let (mut m, tests) = setup(
        "
        service p {
            var n = 1;
            pub def get_n = n;
            pub def set_n = action { n = 5; };
        }
        service q {
            var w = p.get_n - 2;
            pub def mm = p.get_n + 10;
        }
        @test(q) {
            assert(w == -1);
            assert(mm == 11);
            do p.set_n;
        }
        @test(q) {
            assert(mm == 15);
            assert(w == -1);
        }
        ",
    )
    .await;
    for (svc, stmts) in &tests {
        run_test_block(&mut m, svc, stmts).await.unwrap();
    }

    // The var must not be wired into the listener graph at all.
    let [p, get_n, w] = m.syms(["p", "get_n", "w"]);
    let listeners = m.with(|m| m.services[&p].listeners.get(&get_n).cloned());
    let names: Vec<_> = listeners
        .unwrap_or_default()
        .iter()
        .map(|(_, def)| *def)
        .collect();
    assert!(
        !names.contains(&w),
        "a `var` must not be registered as a reactive listener"
    );
}

/// A def over another service's member, read after an action on that service
/// in the same transaction, sees what the action wrote. The `var` initialised
/// from the same member still does not change.
#[tokio::test]
async fn test_def_over_another_service_refreshed_within_transaction() {
    let (mut m, tests) = setup(
        "
        service p {
            var n = 1;
            pub def get_n = n;
            pub def set_n = action { n = 5; };
        }
        service q {
            var w = p.get_n - 2;
            pub def mm = p.get_n + 10;
        }
        @test(q) {
            assert(mm == 11);
            do p.set_n;
            assert(mm == 15);
            assert(w == -1);
        }
        ",
    )
    .await;
    let (svc, stmts) = &tests[0];
    run_test_block(&mut m, svc, stmts).await.unwrap();
}

/// Participant side of a distributed transaction. The owning node executes a
/// composed action under the originator's transaction id and holds the write
/// buffered. A transactional remote read of a derived member must then see that
/// buffered write -- this is what lets the originator recompute its own defs
/// over this service and get read-your-own-writes across nodes.
#[tokio::test]
async fn test_participant_transactional_read_sees_buffered_def() {
    let (mut m, _) = setup(
        "
        service s {
            var x = 0;
            pub def y = x + 1;
        }
        ",
    )
    .await;
    let svc = m.sym("s");
    let x = m.sym("x");
    let y = m.sym("y");

    let tid = TxnId {
        timestamp: 1,
        node_id: 42,
        iteration: 0,
    };

    // `x = x + 1`, executed as a participant: locks taken, write buffered,
    // nothing committed.
    let stmts = action(&mut m, "x = x + 1;");
    m.execute_action_participant(svc, &stmts, &[], tid.clone())
        .await
        .unwrap();

    // The derived member, read under the shared transaction id, reflects the
    // participant's own uncommitted write.
    let seen = m
        .remote_read_participant(svc, y, tid.clone())
        .await
        .unwrap();
    assert_eq!(
        seen.0,
        Value::Int { val: 2 },
        "a transactional remote read must see the participant's buffered write through a def"
    );

    // Still uncommitted: a plain read outside the transaction sees the old values.
    assert_eq!(m.lookup(x, svc, None).await.unwrap(), Value::Int { val: 0 });
    assert_eq!(m.lookup(y, svc, None).await.unwrap(), Value::Int { val: 1 });
}

/// A derived member that cannot be recomputed must abort the transaction, not
/// be left silently stale.
///
/// Commit-time propagation is best-effort by design -- the transaction has
/// already committed and there is no way back. Inside the transaction there
/// still is, so swallowing the error would commit a state whose `def` does not
/// follow from the `var` it is derived from. (It would also drop a
/// `WaitDieAbort` raised by a live cross-node re-read, defeating the retry
/// loop in `execute_action_with_txn`.)
///
/// `y` is read after the write, because an unread def is never recomputed. The
/// read expects the stale `100`, so an implementation that swallowed the error
/// and served the stored value would commit, and `expect_err` would catch it.
#[tokio::test]
async fn test_failed_recompute_aborts_the_transaction() {
    let (mut m, tests) = setup(
        "
        service s {
            var d = 1;
            pub def y = 100 / d;
        }
        @test(s) {
            assert(y == 100);
            d = 0;
            assert(y == 100);
        }
        ",
    )
    .await;
    let (svc, stmts) = &tests[0];
    let err = run_test_block(&mut m, svc, stmts)
        .await
        .expect_err("reading `y` after d = 0 cannot recompute it and must fail the transaction");
    assert!(
        err.to_string().contains("Division by zero"),
        "expected the recompute failure to surface, got: {err}"
    );

    // Aborted, so nothing was committed: `d` keeps its old value and `y` still
    // follows from it.
    let d = m.sym("d");
    let y = m.sym("y");
    let s = m.sym("s");
    assert_eq!(m.lookup(d, s, None).await.unwrap(), Value::Int { val: 1 });
    assert_eq!(m.lookup(y, s, None).await.unwrap(), Value::Int { val: 100 });
}

/// A dependency owned by another node must be read from that node under the
/// transaction, never served from `dep_cache`.
///
/// `dep_cache` is a reactive push cache: it holds whatever the last `Update`
/// delivered, which can predate a write this transaction made (directly, or
/// through an action that composed further actions elsewhere) or a commit by
/// another transaction. It also carries no read lock, so a value taken from it
/// is not stable for the rest of the transaction.
///
/// The service is pointed at a remote address with no network layer behind it,
/// so a real read fails in a way the test can see. Serving the seeded cache
/// value instead would let the transaction succeed with a stale number.
///
/// `z` is read after the write, because an unread def is never recomputed, and
/// the read expects the value the cache would give. Served from the cache, the
/// assertion passes and the transaction commits, which `expect_err` catches.
/// The error must then be the failed remote read: with no network layer, that
/// is `LocalDispatchFailed`. Requiring it, rather than any error other than a
/// failed assertion, means an unrelated failure before the read (such as
/// `VarNotFound`) can't satisfy the test.
#[tokio::test]
async fn test_remote_dependency_is_never_served_from_dep_cache() {
    let (mut m, tests) = setup(
        "
        service rmt {
            var b = 100;
            pub def gb = b;
        }
        service q {
            var p = 1;
            pub def z = p + rmt.gb;
        }
        @test(q) {
            p = 5;
            assert(z == 105);
        }
        ",
    )
    .await;

    let rmt = m.sym("rmt");
    let gb = m.sym("gb");
    let q = m.sym("q");
    let z = m.sym("z");

    // A cache entry the old behaviour would have reused instead of reading:
    // a retained pair with a clock, which the batch gate would accept.
    m.with(|m| {
        m.services
            .get_mut(&q)
            .unwrap()
            .dep_cache
            .entry(z)
            .or_default()
            .insert(
                (rmt, gb),
                InputState::seeded((Value::Int { val: 100 }, Some(VClock::new()), None)),
            );

        // Re-point `rmt` at another node. `lookup` consults `remote_services`
        // first, so reads must now go over a network that is not there.
        m.remote_services.insert(rmt, Address::new(UNREACHABLE));
    });

    let (svc, stmts) = &tests[0];
    let err = run_test_block(&mut m, svc, stmts)
        .await
        .expect_err("recomputing `z` must attempt a real read of the remote dependency");
    assert!(
        matches!(err, EvalError::LocalDispatchFailed(_)),
        "expected the failed remote read to surface, got: {err}"
    );

    // The write was rolled back with the rest of the transaction.
    let p = m.sym("p");
    assert_eq!(m.lookup(p, q, None).await.unwrap(), Value::Int { val: 1 });
}

/// Recomputing a def inside a transaction must read its dependencies under
/// that transaction, so a dependency nobody has cached yet is still locked.
///
/// With every dependency seeded, evaluation never reaches `lookup` and no lock
/// is needed. But a cross-service dependency that is in neither `dep_cache` nor
/// the transaction's own reads does reach `lookup`, and reading it without the
/// transaction skips the lock entirely: the value can be changed by a
/// concurrent transaction while this derived value is being built from it.
///
/// `mm` is read after the write, because an unread def is never recomputed.
/// The error must be the wait-die outcome: a stale `mm` fails the assertion,
/// and that failure must not count as contention.
#[tokio::test]
async fn test_uncached_cross_service_dependency_is_read_under_the_transaction() {
    let (mut m, tests) = setup(
        "
        service p {
            var n = 1;
            pub def get_n = n;
        }
        service q {
            var w = 0;
            pub def mm = w + p.get_n;
        }
        @test(q) {
            w = 5;
            assert(mm == 6);
        }
        ",
    )
    .await;

    let p = m.sym("p");
    let get_n = m.sym("get_n");
    let q = m.sym("q");

    // An older transaction holds `p.get_n` exclusively. Ours is younger, so
    // wait-die says it must die rather than read through.
    let holder = TxnId {
        timestamp: 1,
        node_id: 1,
        iteration: 0,
    };
    m.with(|m| {
        m.services
            .get_mut(&p)
            .unwrap()
            .vars
            .get_mut(&get_n)
            .unwrap()
            .lock = VarLock::WriteLocked(holder)
    });

    let (svc, stmts) = &tests[0];
    let err = run_test_block(&mut m, svc, stmts)
        .await
        .expect_err("recomputing `mm` must contend for the lock on `p.get_n`, not read through it");
    assert!(
        matches!(err, EvalError::WaitDieAbort(_)),
        "expected a lock-contention failure, got: {err}"
    );

    // Nothing committed.
    let w = m.sym("w");
    assert_eq!(m.lookup(w, q, None).await.unwrap(), Value::Int { val: 0 });
}

/// Recomputing a def inside a transaction must read-lock the members it reads.
///
/// Computing a def on read evaluates its expression under the transaction.
/// Any member it reads is part of the transactional view the committed result
/// rests on, so under two-phase locking it has to be locked until commit --
/// exactly as it would be had the program read it directly.
///
/// Seeding the evaluation environment from every member of the service defeats
/// that: `Expr::Variable` resolves from `env` before it ever reaches `lookup`,
/// which is the only thing that takes a lock. The dependency is then read
/// without a lock, and a concurrent transaction is free to change it underneath
/// a value this transaction is about to commit.
#[tokio::test]
async fn test_recompute_in_txn_read_locks_same_service_dependencies() {
    use meerkat_lib::runtime::ast::Expr;

    let (mut m, _tests) = setup(
        "
        service s {
            var x = 0;
            var b = 5;
            pub def y = x + b;
        }
        ",
    )
    .await;

    let s = m.sym("s");
    let x = m.sym("x");
    let b = m.sym("b");

    // An older transaction writes `x` and then reads `def y = x + b`, which
    // recomputes `y` and so reads `b`. An unread def is never recomputed, so the
    // read is what puts `b` in this transaction's view. Run it as a participant
    // so it stays prepared, holding whatever locks it took.
    let older = TxnId {
        timestamp: 1,
        node_id: m.with(|m| m.node_id),
        iteration: 0,
    };
    let y = m.sym("y");
    m.execute_action_participant(
        s,
        &[
            ActionStmt::Assign {
                name: x,
                expr: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            ActionStmt::Assert(
                Expr::Binop {
                    op: meerkat_lib::runtime::ast::BinOp::Eq,
                    expr1: Box::new(Expr::Variable { name: y }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 6 },
                    }),
                },
                "y == 6".to_string(),
            ),
        ],
        &[],
        older.clone(),
    )
    .await
    .expect("the write, and the read of `y` that recomputes it, must succeed");

    m.with(|m| {
        let locked = &m
            .txns
            .get(&older)
            .expect("the participant transaction is held until commit")
            .txn
            .locked;
        assert!(
            locked.contains(&(m.service_net_id_for_name(s), b)),
            "`b` was read to recompute `y`, so the transaction must hold a read lock on it"
        );
    });

    // What the lock is for: a younger transaction must not be able to move `b`
    // under the older one. Wait-die says the younger contender dies.
    let younger = m.with(|m| TxnId::new(m.node_id));
    let err = m
        .execute_action_participant(
            s,
            &[ActionStmt::Assign {
                name: b,
                expr: Expr::Literal {
                    val: Value::Int { val: 99 },
                },
            }],
            &[],
            younger,
        )
        .await
        .expect_err(
            "`b` is part of the older transaction's view, so a younger writer must die \
             rather than change it underneath a value that transaction will commit",
        );
    assert!(matches!(err, EvalError::WaitDieAbort(_)), "got: {err}");
}

/// Defs are acyclic by the static checks, but a def read inside a transaction
/// is computed by recursion, so a cycle would never end. It fails instead,
/// naming the def. The cycle is made by hand, behind the static checks.
#[tokio::test]
async fn test_cyclic_def_read_in_a_transaction_fails() {
    let (mut m, tests) = setup(
        "service s { var x = 0; pub def y = x + 1; pub def z = y + 1; }
         @test(s) { assert(z == 2); }",
    )
    .await;
    let [s, x, y, z] = m.syms(["s", "x", "y", "z"]);
    let one = Expr::Literal {
        val: Value::Int { val: 1 },
    };
    m.with(|m| {
        m.services.get_mut(&s).unwrap().defs.insert(
            y,
            Expr::Binop {
                op: meerkat_lib::runtime::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: z }),
                expr2: Box::new(one),
            },
        )
    });
    let (svc, stmts) = &tests[0];
    let err = run_test_block(&mut m, svc, stmts).await.unwrap_err();
    assert!(
        err.to_string().contains("Cyclic definition: 's.z'"),
        "got: {err}"
    );
    assert!(m.with(|m| matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked)));
}

/// A def whose last propagation failed keeps its old value outside
/// transactions. A transaction reading it fails with the evaluation error
/// rather than reading a value that does not follow from its view.
#[tokio::test]
async fn test_def_whose_propagation_failed_is_not_read_stale() {
    let (mut m, blocks) = setup(
        "service s { var d = 1; pub def y = 100 / d; }
         @test(s) { d = 0; }
         @test(s) { assert(y == 100); }",
    )
    .await;
    let [s, y] = m.syms(["s", "y"]);
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
    assert_eq!(m.lookup(y, s, None).await.unwrap(), Value::Int { val: 100 });
    let err = m.execute_test_block(s, &blocks[1].1).await.unwrap_err();
    assert!(err.to_string().contains("Division by zero"), "got: {err}");
}

/// A def over a table sees the rows a `for` loop, one transaction, inserted
/// earlier in the loop.
#[tokio::test]
async fn test_def_over_a_table_sees_rows_inserted_in_the_transaction() {
    let (mut m, blocks) = setup(
        "service s {
             table t { k: int, n: int, };
             var sum = 0;
             pub def total = fold(t.n, fn (acc: int, item: int) => acc + item, 0);
         }
         @test(s) {
             for i in 1..4 {
                 insert {i, i} into t
                 sum = sum + i;
                 assert(total == sum);
             }
         }",
    )
    .await;
    let [s, total] = m.syms(["s", "total"]);
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
    assert_eq!(
        m.lookup(total, s, None).await.unwrap(),
        Value::Int { val: 6 }
    );
}

/// Later fold iterations can call functions returned by earlier iterations;
/// invoking the final accumulator activates its reads as well.
#[tokio::test]
async fn test_fold_function_accumulator_dependencies() {
    let (mut m, _) = setup(
        "service s {
            table t { n: int, };
            var x = 10;
            def folded = fold(t.n,
                fn (acc: () -> int, item: int) =>
                    if acc() == 0 then (fn () => x) else (fn () => x),
                (fn () => 0));
            def result = folded();
        }",
    )
    .await;
    let [s, x, folded, result] = m.syms(["s", "x", "folded", "result"]);
    m.with(|m| {
        let graph = &m.services[&s].graphs.reactive_graph;
        assert!(graph.contains_edge(x, folded));
        assert!(graph.contains_edge(x, result));
    });
}

/// A summary can gain captures without changing its function ID. Both fold
/// convergence and application caching must notice that growth, or the read
/// through acc(0) misses x and snapshot propagation lacks a required input.
#[tokio::test]
async fn test_fold_summary_growth_preserves_snapshot_reads() {
    for reducer in [
        "fn(acc: int -> int, item: int) =>",
        "fn(acc: int -> int) => fn(item: int) =>",
    ] {
        let (mut m, _) = setup(&format!(
            "service s {{
                var x = 10;
                def one = fn(k: int) => 1;
                def fx = fn(k: int) => x;
                def wrap = fn(f: int -> int) => fn(k: int) => f(k) + 1;
                table t {{ n: int, }};
                pub def result = fold(t.n,
                    {reducer}
                        if item > 0
                        then wrap(if acc(0) > 0 then acc else fx)
                        else wrap(if item == 0 then acc else fx),
                    wrap(wrap(one)));
                pub def observed = result(0);
            }}"
        ))
        .await;
        let [s, x, t, result, observed] = m.syms(["s", "x", "t", "result", "observed"]);
        assert!(
            m.with(|m| m.services[&s]
                .graphs
                .reactive_graph
                .contains_edge(x, result)),
            "{reducer}: later iterations must see the summary's added capture"
        );

        let seed = action(&mut m, "insert {-1} into t insert {1} into t");
        m.execute_action(s, &seed).await.unwrap();
        // Inspect stored values: a transactional read could recompute a def
        // and hide a failure in propagation.
        assert_eq!(m.stored_value(s, observed), Value::Int { val: 12 });

        let change = action(&mut m, "x = 20;");
        m.execute_action(s, &change).await.unwrap();
        m.with(|m| {
            let vars = &m.services[&s].vars;
            assert_eq!(vars[&observed].value, Value::Int { val: 22 });
            let mut expected_clock = vars[&t].vector_clock.clone();
            for (&source, &version) in &vars[&x].vector_clock {
                let current = expected_clock.entry(source).or_default();
                *current = (*current).max(version);
            }
            assert_eq!(vars[&result].vector_clock, expected_clock);
            assert_eq!(vars[&observed].vector_clock, expected_clock);
        });
    }
}

/// A chain of closures repeats a body as a fold does: the summary of `lift2`'s
/// closures applies itself. Its round calls `a(0)` before `wrap`'s summary
/// comes to capture `fx`, and returns an int, so only that growth can make the
/// round run again and find the read of `x`
#[tokio::test]
async fn test_closure_chain_summary_growth_preserves_reads() {
    let (mut m, _) = setup(
        "service s {
            var x = 10;
            def one = fn(k: int) => 0 - 10;
            def fx = fn(k: int) => x;
            def wrap = fn(f: int -> int) => fn(k: int) => f(k) + 1;
            def last = fn(v: int -> int) => 0;
            def lift2 = fn(h: (int -> int) -> int) => fn(a: int -> int) =>
                a(0) + h(wrap(if a(0) > 0 then a else fx));
            pub def result = lift2(lift2(lift2(last)))(wrap(wrap(one)));
        }",
    )
    .await;
    let [s, x, result] = m.syms(["s", "x", "result"]);
    assert!(m.with(|m| m.services[&s]
        .graphs
        .reactive_graph
        .contains_edge(x, result)));
    // -8 from wrap(wrap(one)), then x + 1 and x + 2 from the wrapped fx
    assert_eq!(m.stored_value(s, result), Value::Int { val: 15 });

    let change = action(&mut m, "x = 20;");
    m.execute_action(s, &change).await.unwrap();
    assert_eq!(m.stored_value(s, result), Value::Int { val: 35 });
}

/// A curried reducer's outer function calls `acc(0)`; the inner function it
/// returns then makes `wrap`'s summary capture `fx`. The fold's accumulator
/// keeps its function IDs, so only that growth makes the fold run its round
/// again and find the read of `x` the next row's `acc(0)` makes
#[tokio::test]
async fn test_fold_curried_reducer_sees_growth_after_its_outer_call() {
    let (mut m, _) = setup(
        "service s {
            var x = 10;
            def one = fn(k: int) => 0 - 10;
            def fx = fn(k: int) => x;
            def wrap = fn(f: int -> int) => fn(k: int) => f(k) + 1;
            table t { n: int, };
            pub def folded = fold(t.n,
                fn(acc: int -> int) =>
                    if acc(0) > 0
                    then (fn(item: int) => wrap(acc))
                    else (fn(item: int) => wrap(if item > 0 then acc else fx)),
                wrap(wrap(one)));
            pub def observed = folded(0);
        }",
    )
    .await;
    let [s, x, folded, observed] = m.syms(["s", "x", "folded", "observed"]);
    assert!(m.with(|m| m.services[&s]
        .graphs
        .reactive_graph
        .contains_edge(x, folded)));

    let seed = action(&mut m, "insert {-1} into t insert {1} into t");
    m.execute_action(s, &seed).await.unwrap();
    // Row -1 replaces acc with wrap(fx); row 1 reads x through acc(0)
    assert_eq!(m.stored_value(s, observed), Value::Int { val: 12 });

    let change = action(&mut m, "x = 20;");
    m.execute_action(s, &change).await.unwrap();
    assert_eq!(m.stored_value(s, observed), Value::Int { val: 22 });
}

/// A participant's read of a def locks, under the transaction, the def and
/// the inputs it was computed from, and abort releases them. The reply pairs
/// the value with the clock and Sources of those inputs.
#[tokio::test]
async fn test_participant_read_of_a_def_locks_its_inputs() {
    let (mut m, blocks) = setup(
        "service s { var x = 0; var b = 5; pub def y = x + b; }
         @test(s) { x = 1; }",
    )
    .await;
    let [s, x, b, y] = m.syms(["s", "x", "b", "y"]);
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
    let tid = TxnId {
        timestamp: 1,
        node_id: 42,
        iteration: 0,
    };
    let (value, clock, sources) = m.remote_read_participant(s, y, tid.clone()).await.unwrap();
    assert_eq!(value, Value::Int { val: 6 });
    assert_eq!(clock, Some(VClock::from([((s, x), 1)])));
    assert_eq!(sources, Some(HashSet::from([(s, x), (s, b)])));
    m.with(|m| {
        let sid = m.service_net_id_for_name(s);
        for member in [x, b, y] {
            assert!(m.txns[&tid].txn.locked.contains(&(sid.clone(), member)));
        }
    });
    m.abort_participant(&tid).await;
    m.with(|m| {
        for member in [x, b, y] {
            assert!(matches!(
                m.services[&s].vars[&member].lock,
                VarLock::Unlocked
            ));
        }
    });
}

/// A read inside a recompute that must wait for its lock waits there, with
/// its computation suspended, and resumes once the younger holder aborts: it
/// succeeds without a spurious cycle, reading what the abort left.
#[tokio::test]
async fn test_wait_inside_a_recompute_resumes() {
    let (mut m, _) = setup("service s { var x = 0; pub def y = x + 1; }").await;
    let s = m.sym("s");
    let check = action(&mut m, "assert(y == 1);");
    let write = action(&mut m, "x = 5;");
    let tid = m.with(|m| TxnId::new(m.node_id));
    let younger = TxnId {
        timestamp: tid.timestamp + 1,
        ..tid.clone()
    };
    m.execute_action_participant(s, &write, &[], younger.clone())
        .await
        .unwrap();
    let result = m
        .run(|mut h| async move {
            let mut holder = h.fork();
            let release = async move {
                tokio::task::yield_now().await;
                holder.abort_participant(&younger).await;
            };
            let (result, ()) =
                tokio::join!(h.execute_action_participant(s, &check, &[], tid), release);
            result
        })
        .await;
    result.unwrap();
}

/// Initialization pairs each def, as a def computed on read is paired, with
/// what its evaluation read, including an earlier def's pair computed under
/// its transaction. An input of a branch not taken is not among its Sources,
/// so its advanced clock does not stop a downstream def that reads it
/// directly from initializing, and an unread remote input does not leave the
/// Sources unknown.
#[tokio::test]
async fn test_initialization_pairs_defs_with_what_they_read() {
    let (mut m, blocks) = setup(
        "service s { var flag = true; var x = 1; var y = 2; }
         service rmt { var w = 0; }
         service n { pub def a = if s.flag then s.x else s.y; pub def b = a + s.y; }
         @test(s) { y = 3; }",
    )
    .await;
    let [s, flag, x, y, n, a, b, rmt] = m.syms(["s", "flag", "x", "y", "n", "a", "b", "rmt"]);
    let both = Some(HashSet::from([(s, flag), (s, x), (s, y)]));
    m.with(|m| {
        assert_eq!(
            m.services[&n].vars[&a].sources,
            Some(HashSet::from([(s, flag), (s, x)]))
        );
        assert_eq!(m.services[&n].vars[&b].sources, both);
    });

    // `s.y` advances; `b` reads it directly, `a` not at all
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
    create(
        &mut m,
        "service n2 { pub def a = if s.flag then s.x else s.y; pub def b = a + s.y; }",
    )
    .await
    .unwrap();
    let n2 = m.sym("n2");
    m.with(|m| {
        let vars = &m.services[&n2].vars;
        assert_eq!(vars[&b].value, Value::Int { val: 4 });
        assert_eq!(vars[&b].sources, both);
        assert_eq!(vars[&a].vector_clock.get(&(s, y)), None);

        // A remote branch not taken
        m.services.remove(&rmt);
        m.remote_services.insert(rmt, Address::new(UNREACHABLE));
    });
    create(
        &mut m,
        "service n3 { var f = true; var v = 1; pub def a = if f then v else rmt.w; pub def b = a + 1; }",
    )
    .await
    .unwrap();
    let n3 = m.sym("n3");
    let [f, v] = m.syms(["f", "v"]);
    let read = Some(HashSet::from([(n3, f), (n3, v)]));
    m.with(|m| {
        let vars = &m.services[&n3].vars;
        assert_eq!(vars[&b].value, Value::Int { val: 2 });
        assert_eq!(vars[&a].sources, read);
        assert_eq!(vars[&b].sources, read);
    });
}

/// The commit stamp covers what a transaction read. A def's input in a branch
/// not taken cannot affect its value, so it stays out of the stamp, as it
/// stays out of the def's own pair.
#[tokio::test]
async fn test_untaken_input_of_a_def_stays_out_of_the_commit_stamp() {
    let (mut m, blocks) = setup(
        "service s {
             var flag = true; var x = 1; var y = 0; var out = 0;
             pub def d = if flag then x else y;
         }
         @test(s) { x = 3; y = 2; }
         @test(s) { out = d; }",
    )
    .await;
    let [s, x, out] = m.syms(["s", "x", "out"]);
    for (_, stmts) in &blocks {
        m.execute_test_block(s, stmts).await.unwrap();
    }
    m.with(|m| {
        let state = &m.services[&s].vars[&out];
        assert_eq!(state.value, Value::Int { val: 3 });
        assert_eq!(
            state.vector_clock,
            VClock::from([((s, x), 1), ((s, out), 1)])
        );
    });
}

/// Initialization pairs a def that reads another service's def with the pair
/// that read computed, not the stored pair, which can lag behind its inputs
/// until propagation catches up. With the stored pair, the value would be new
/// and the clock old, and a def reading both the def and its input would see
/// them as an inconsistent batch.
#[tokio::test]
async fn test_initialization_pairs_a_computed_def_with_its_own_clock() {
    let (mut m, blocks) = setup(
        "service s { var v = 1; pub def d = v + 1; }
         @test(s) { v = 5; }",
    )
    .await;
    let [s, v, d, a] = m.syms(["s", "v", "d", "a"]);
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
    // Propagation has not caught up: `d` keeps the value and clock from
    // before the write to `v`
    m.with(|m| {
        let stale = m.services.get_mut(&s).unwrap().vars.get_mut(&d).unwrap();
        stale.value = Value::Int { val: 2 };
        stale.vector_clock = VClock::new();
    });

    create(&mut m, "service n { pub def a = s.d; }")
        .await
        .unwrap();
    let n = m.sym("n");
    m.with(|m| {
        let state = &m.services[&n].vars[&a];
        assert_eq!(state.value, Value::Int { val: 6 });
        assert_eq!(state.vector_clock, VClock::from([((s, v), 1)]));
    });

    create(&mut m, "service n2 { pub def a = s.d + s.v; }")
        .await
        .unwrap();
    let n2 = m.sym("n2");
    assert_eq!(m.stored_value(n2, a), Value::Int { val: 11 });
}

/// A `for` loop is one transaction: each write invalidates the defs computed
/// from it, two levels down, so the reads after it follow the write.
#[tokio::test]
async fn test_writes_in_a_loop_refresh_memoised_defs() {
    let (mut m, blocks) = setup(
        "service s { var x = 0; pub def y = x + 1; pub def z = y * 2; }
         @test(s) {
             for i in 1..4 {
                 assert(z == x * 2 + 2);
                 x = i;
                 assert(y == i + 1);
                 assert(z == i * 2 + 2);
             }
         }",
    )
    .await;
    let s = m.sym("s");
    m.execute_test_block(s, &blocks[0].1).await.unwrap();
}

/// A def read twice in one transaction is computed once: the second read is
/// served from the transaction's memo, without reading its remote input again.
/// The input is moved to an unreachable node between the reads, so a second
/// computation would fail.
#[tokio::test]
async fn test_memoised_def_is_not_computed_again() {
    let (mut m, _) = setup(
        "service rmt { var b = 100; pub def gb = b; }
         service q { pub def z = rmt.gb + 1; }",
    )
    .await;
    let [rmt, q, z] = m.syms(["rmt", "q", "z"]);
    let tid = m.with(|m| {
        let tid = TxnId::new(m.node_id);
        m.txns
            .insert(tid.clone(), TxnEntry::new(Transaction::new(tid.clone())));
        tid
    });
    let first = m.lookup(z, q, Some(&tid)).await.unwrap();
    m.with(|m| m.remote_services.insert(rmt, Address::new(UNREACHABLE)));
    let second = m.lookup(z, q, Some(&tid)).await.unwrap();
    assert_eq!(
        (first, second),
        (Value::Int { val: 101 }, Value::Int { val: 101 })
    );
}

/// Invalidating a memoised def forgets its value, not what it was computed
/// from: an input read only through the def stays in the commit stamp.
#[tokio::test]
async fn test_invalidated_def_leaves_its_inputs_in_the_commit_stamp() {
    let (mut m, blocks) = setup(
        "service s { var u = 0; var v = 0; var out = 0; pub def y = u + v; }
         @test(s) { u = 1; v = 2; }
         @test(s) { for i in 0..1 { let before = y; u = 5; out = y + before; } }",
    )
    .await;
    let [s, u, v, out] = m.syms(["s", "u", "v", "out"]);
    for (_, stmts) in &blocks {
        m.execute_test_block(s, stmts).await.unwrap();
    }
    m.with(|m| {
        let state = &m.services[&s].vars[&out];
        assert_eq!(state.value, Value::Int { val: 10 });
        assert_eq!(state.vector_clock.get(&(s, v)), Some(&1));
        assert_eq!(state.vector_clock.get(&(s, u)), Some(&2));
    });
}

/// A def initialized with what it read, without the input of its untaken
/// branch, goes on propagating correctly as the branch flips back and forth:
/// its first propagation pairs it with all its static inputs again.
#[tokio::test]
async fn test_def_initialized_with_its_reads_propagates_as_its_branch_flips() {
    let (mut m, blocks) = setup(
        "service s { var flag = true; var x = 1; var y = 2;
                     pub def a = if flag then x else y; pub def b = a + y; }
         @test(s) { y = 3; } @test(s) { flag = false; } @test(s) { y = 7; }
         @test(s) { flag = true; } @test(s) { x = 5; }",
    )
    .await;
    let [s, a, b, y] = m.syms(["s", "a", "b", "y"]);
    let a_sources = m.with(|m| m.services[&s].vars[&a].sources.clone().unwrap());
    assert!(!a_sources.contains(&(s, y)));
    for ((_, stmts), expected) in blocks.iter().zip([4, 6, 14, 8, 12]) {
        m.execute_test_block(s, stmts).await.unwrap();
        assert_eq!(
            m.lookup(b, s, None).await.unwrap(),
            Value::Int { val: expected }
        );
    }
}

/// A field of any expression can be read, in resolved services and in
/// unresolved `@test` statements. A def that reads one follows it after the
/// commit.
#[tokio::test]
async fn chained_field_access_reads_through_services_and_locals() {
    let (mut m, blocks) = setup(
        "service a {
             var r = {f: 1, s: {g: 5}};
             pub def mk = fn (n: int) => {f: n};
             pub def set = action { r = {f: 2, s: {g: 6}}; };
             pub def own = r.s.g;
         }
         service b { pub def y = a.r.f + a.r.s.g; pub def z = a.mk(3).f; }
         @test(b) {
             assert(y == 6); assert(z == 3); assert(a.own == 5);
             do a.set;
             assert(y == 8); assert((a.r).f == 2); assert(a.own == 6);
             let a = {r: {f: 9}};
             assert(a.r.f == 9);
         }",
    )
    .await;
    let [b, y] = m.syms(["b", "y"]);
    m.execute_test_block(b, &blocks[0].1).await.unwrap();
    assert_eq!(m.lookup(y, b, None).await.unwrap(), Value::Int { val: 8 });
}
