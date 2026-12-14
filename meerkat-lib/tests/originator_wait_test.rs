//! Wait-die's "wait" half at the node that started the transaction.
//!
//! An originator older than a lock's holder waits for the lock, with what it
//! has locked held, until the holder commits or aborts, however long that
//! takes. It no longer gives up after a bounded number of retries.

use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};
use meerkat_lib::runtime::testing::TestNode;
use meerkat_lib::runtime::txn::TxnId;
use meerkat_lib::runtime::Manager;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const PROGRAM: &str = "
    service p {
        var n = 1;
        pub def get_n = n;
    }
    service q {
        var w = 0;
    }
";

/// How long the holder keeps its lock: well past the window an originator's
/// bounded wait-die retries gave it before #213 (about 200ms of backoff)
const HELD: Duration = Duration::from_millis(600);

/// An older originator outlasts the old retry window: reading `p.get_n`
/// computes it from `p.n`, which a younger participant transaction holds, so
/// the originator waits for that lock. When the holder aborts, the
/// originator's read resumes and its transaction commits what it read.
#[tokio::test]
async fn test_older_originator_waits_for_a_younger_holder() {
    let mut m = TestNode::new(PROGRAM).await;
    let [p, q, n, w, get_n] = m.syms(["p", "q", "n", "w", "get_n"]);
    let younger = TxnId {
        timestamp: u128::MAX,
        node_id: m.with(|m| m.node_id),
        iteration: 0,
    };
    let write = ActionStmt::Assign {
        name: n,
        expr: Expr::Literal {
            val: Value::Int { val: 5 },
        },
    };
    m.execute_action_participant(p, &[write], &[], younger.clone())
        .await
        .unwrap();
    let read = ActionStmt::Assign {
        name: w,
        expr: Expr::MemberAccess {
            service_name: p,
            member_name: get_n,
        },
    };

    let run = m.run(move |mut h| async move {
        let mut holder = h.fork();
        let released = Rc::new(Cell::new(None));
        let release = {
            let released = released.clone();
            async move {
                // Held from when the originator waits for it
                let waiting =
                    |m: &Manager| m.txns.keys().any(|t| *t != younger && m.waits_for_lock(t));
                while !holder.with(|m| waiting(m)) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                tokio::time::sleep(HELD).await;
                released.set(Some(Instant::now()));
                holder.abort_participant(&younger).await;
            }
        };
        let stmts = [read];
        let action = async {
            let result = h.execute_action(q, &stmts).await;
            let finished = Instant::now();
            (result, finished)
        };
        let ((result, finished), ()) = tokio::join!(action, release);
        (result, finished, released.get())
    });
    let (result, finished, released) = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the originator never waited for the lock");
    result.expect("the older originator waits for the lock instead of giving up");
    let released = released.expect("the holder released its lock");
    assert!(
        finished >= released,
        "the originator finished before the holder released its lock"
    );
    assert_eq!(m.stored_value(q, w), Value::Int { val: 1 });
}

/// Regression for #320 (Lecture Demo D3): two clients running opposite-direction
/// transfers between two servers concurrently must both complete without losing
/// messages or breaking the balance invariant.
#[tokio::test(flavor = "multi_thread")]
async fn test_opposite_direction_transfers_complete_under_contention() {
    let account = |name: &str| {
        format!(
            "service {name} {{
                var balance = 100;
                pub def withdraw = fn (n: int) => action {{ balance = balance - n; }};
                pub def deposit  = fn (n: int) => action {{ balance = balance + n; }};
            }}"
        )
    };

    let (mut alice, alice_addr) = TestNode::listening(&account("alice")).await;
    let (mut bob, bob_addr) = TestNode::listening(&account("bob")).await;
    let (mut alice_to_bob, _) = TestNode::listening("service teller {}").await;
    let (mut bob_to_alice, _) = TestNode::listening("service teller {}").await;

    for client in [&mut alice_to_bob, &mut bob_to_alice] {
        client.import("alice", &alice_addr);
        client.import("bob", &bob_addr);
    }

    let run_client = |mut client: TestNode, from: &'static str, to: &'static str, amount: i32| async move {
        let [teller, from_sym, to_sym, withdraw, deposit] =
            client.syms(["teller", from, to, "withdraw", "deposit"]);
        let call = |service_name, member_name| {
            ActionStmt::Do(Expr::Call {
                func: Box::new(Expr::MemberAccess {
                    service_name,
                    member_name,
                }),
                args: vec![Expr::Literal {
                    val: Value::Int { val: amount },
                }],
            })
        };
        let stmts = vec![call(from_sym, withdraw), call(to_sym, deposit)];
        for i in 0..10 {
            client
                .execute_action(teller, &stmts)
                .await
                .unwrap_or_else(|e| panic!("transfer {from}->{to} #{i} failed: {e}"));
        }
    };

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            biased;
            _ = async {
                tokio::join!(
                    run_client(alice_to_bob, "alice", "bob", 2),
                    run_client(bob_to_alice, "bob", "alice", 1),
                )
            } => {}
            _ = alice.serve() => unreachable!("alice serves until transfers finish"),
            _ = bob.serve() => unreachable!("bob serves until transfers finish"),
        }
    })
    .await
    .expect("concurrent opposite-direction transfers must finish without timing out");

    // 10 transfers of 2 (alice -> bob) and 10 transfers of 1 (bob -> alice)
    // yield a net -10 on alice and +10 on bob, proving both servers executed
    // the remote writes and preserved the total balance (200).
    let [a_svc, a_bal] = alice.syms(["alice", "balance"]);
    let [b_svc, b_bal] = bob.syms(["bob", "balance"]);
    assert_eq!(alice.stored_value(a_svc, a_bal), Value::Int { val: 90 });
    assert_eq!(bob.stored_value(b_svc, b_bal), Value::Int { val: 110 });
}
