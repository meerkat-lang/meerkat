//! A participant action that waits for a lock is suspended where it waits,
//! not re-run, so the effects it already had happen exactly once.
//!
//! A composed action onto another node runs there under the shared
//! transaction id, its writes buffered on that node, where this node cannot
//! roll them back. The action under test composes onto such a child and then
//! waits for a lock a younger transaction holds; it resumes when that holder
//! aborts.
//!
//! The child here is a real `Manager`, driven by a stand-in network peer, so
//! what it holds after each attempt is what a real participant would hold.

use meerkat_lib::net::{
    codec, Address, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent, ServiceNetId,
};
use meerkat_lib::runtime::ast::{ActionStmt, BinOp, Expr, Value};
use meerkat_lib::runtime::interner::Symbol;
use meerkat_lib::runtime::interpreter::EvalError;
use meerkat_lib::runtime::testing::{listening, TestNode};
use meerkat_lib::runtime::txn::TxnId;
use std::time::Duration;

/// The node under test, the child it composes onto, and the stand-in peer's
/// network layer. `guard` is the member the tests contend so the action waits
/// at a chosen point.
struct Setup {
    mid: TestNode,
    child: TestNode,
    peer_net: NetworkActor,
    peer_addr: Address,
    /// The transaction id of every composed request the child served
    served: Vec<TxnId>,
    mid_sym: Symbol,
    guard: Symbol,
    /// `cv` in `mid`'s interner: statements are built there and decoded into
    /// the child's interner on arrival
    cv: Symbol,
}

impl Setup {
    async fn new() -> Self {
        let (peer_net, peer_addr) = listening().await;
        let (mut mid, _) = TestNode::listening("service mid { var guard = 0; }").await;
        // `cv` records how many times a composed increment was applied
        let child = TestNode::new("service rc { var cv = 1; }").await;
        let [mid_sym, guard, cv] = mid.syms(["mid", "guard", "cv"]);
        Setup {
            mid,
            child,
            peer_net,
            peer_addr,
            served: Vec::new(),
            mid_sym,
            guard,
            cv,
        }
    }

    /// Write-lock `mid.guard` under a participant transaction younger than
    /// any this process is about to mint, so wait-die resolves a conflict
    /// with it by waiting. Returns that transaction, to abort it
    async fn contend_guard(&mut self) -> TxnId {
        let younger = TxnId {
            timestamp: u128::MAX,
            node_id: self.mid.with(|m| m.node_id),
            iteration: 0,
        };
        let touch = self.touch_guard();
        self.mid
            .execute_action_participant(self.mid_sym, &[touch], &[], younger.clone())
            .await
            .unwrap();
        younger
    }

    /// Run one participant action to completion on `mid`, with the stand-in
    /// child serving whatever it composes
    async fn run_action(&mut self, stmts: &[ActionStmt], tid: &TxnId) -> Result<(), EvalError> {
        tokio::select! {
            biased;
            r = self.mid.execute_action_participant(self.mid_sym, stmts, &[], tid.clone()) => r,
            _ = child_peer(&mut self.peer_net, &mut self.child, &mut self.served) => {
                unreachable!("the stand-in child runs until the action under test finishes")
            }
        }
    }

    /// Run `stmts` on `mid` under `tid` against a contended `guard`, with the
    /// stand-in child serving: once the action waits for `guard`, abort
    /// `aborted`, the younger holder or the action's own transaction
    async fn run_waiting(
        &mut self,
        stmts: &[ActionStmt],
        tid: &TxnId,
        aborted: impl FnOnce(TxnId) -> TxnId + 'static,
    ) -> Result<(), EvalError> {
        let younger = self.contend_guard().await;
        let (mid, stmts, tid) = (self.mid_sym, stmts.to_vec(), tid.clone());
        let aborted = aborted(younger);
        let run = self.mid.run(move |mut h| async move {
            let mut other = h.fork();
            let watched = tid.clone();
            let release = async move {
                while !other.with(|m| m.waits_for_lock(&watched)) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                other.abort_participant(&aborted).await.unwrap();
            };
            tokio::join!(h.execute_action_participant(mid, &stmts, &[], tid), release).0
        });
        tokio::select! {
            biased;
            r = run => r,
            _ = child_peer(&mut self.peer_net, &mut self.child, &mut self.served) => {
                unreachable!("the stand-in child runs until the action under test finishes")
            }
        }
    }

    /// What the child has buffered for `rc.cv` under `tid`, or its committed
    /// value if the transaction buffered nothing.
    fn child_cv(&mut self, tid: &TxnId) -> i32 {
        let [rc, cv] = self.child.syms(["rc", "cv"]);
        let value = self.child.with(|m| {
            let sid = m.service_net_id_for_name(rc);
            let committed = &m.services[&rc].vars[&cv].value;
            let buffered = m
                .txns
                .get(tid)
                .and_then(|entry| entry.txn.written.get(&(sid, cv)));
            buffered.map_or_else(|| committed.clone(), |write| write.read(committed))
        });
        match value {
            Value::Int { val } => val,
            other => panic!("rc.cv should be an Int, got {:?}", other),
        }
    }

    /// `do rc.{cv = cv + by}`, dispatched to the child.
    fn bump_by(&self, by: i32) -> ActionStmt {
        self.bump_on("rc", by)
    }

    /// `do <service>.{cv = cv + by}`, dispatched to the child's node.
    fn bump_on(&self, service: &str, by: i32) -> ActionStmt {
        ActionStmt::Do(Expr::Literal {
            val: Value::ActionClosure {
                stmts: vec![ActionStmt::Assign {
                    name: self.cv,
                    expr: Expr::Binop {
                        op: BinOp::Add,
                        expr1: Box::new(Expr::Variable { name: self.cv }),
                        expr2: Box::new(Expr::Literal {
                            val: Value::Int { val: by },
                        }),
                    },
                }],
                env: Vec::new(),
                service_net_id: ServiceNetId::new(format!("{}/{}", self.peer_addr.0, service)),
            },
        })
    }

    fn bump(&self) -> ActionStmt {
        self.bump_by(1)
    }

    /// Write `1` to `mid.guard`, which waits while the lock is contended.
    fn touch_guard(&self) -> ActionStmt {
        ActionStmt::Assign {
            name: self.guard,
            expr: Expr::Literal {
                val: Value::Int { val: 1 },
            },
        }
    }
}

/// Stand in for the node that owns `rc`: serve each `ActionRequest` and `Abort`
/// against a real `Manager` under the shared transaction id, exactly as the
/// runtime does. Records the id of every action request it served. Runs
/// until cancelled.
async fn child_peer(net: &mut NetworkActor, child: &mut TestNode, served: &mut Vec<TxnId>) {
    loop {
        let (reply_to, response) = match net.event_rx.try_recv() {
            Ok(NetworkEvent::MessageReceived {
                msg:
                    MeerkatMessage::ActionRequest {
                        request_id,
                        service,
                        stmts,
                        reply_to,
                        txn_id,
                        ..
                    },
                ..
            }) => {
                let svc = child.sym(&service);
                let local: Vec<ActionStmt> = child.with(|m| {
                    stmts
                        .into_iter()
                        .map(|s| codec::decode_action_stmt(s, &mut m.interner).expect("decodable"))
                        .collect()
                });
                let tid = txn_id.expect("a composed action carries the shared transaction id");
                served.push(tid.clone());
                let outcome = child
                    .execute_action_participant(svc, &local, &[], tid.clone())
                    .await;
                let (history, writes) = if outcome.is_ok() {
                    child.with(|m| {
                        let (history, writes) = m.transaction_history(&m.txns[&tid].txn);
                        (
                            codec::encode_clock(&history, &m.interner),
                            codec::encode_sources(&writes, &m.interner),
                        )
                    })
                } else {
                    (Vec::new(), Vec::new())
                };
                let response = MeerkatMessage::ActionResponse {
                    code_history: Default::default(),
                    request_id,
                    success: outcome.is_ok(),
                    error: outcome.err().map(|e| e.to_string()),
                    history,
                    writes,
                };
                (reply_to, response)
            }
            Ok(NetworkEvent::MessageReceived {
                msg:
                    MeerkatMessage::Abort {
                        request_id,
                        txn_id,
                        reply_to,
                    },
                ..
            }) => {
                child.abort_participant(&txn_id).await.unwrap();
                (
                    reply_to,
                    MeerkatMessage::AbortResponse {
                        request_id,
                        error: None,
                    },
                )
            }
            Ok(_) => continue,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                continue;
            }
        };
        let _ = net
            .handle_command(NetworkCommand::SendMessage {
                addr: Address::new(&reply_to),
                msg: response,
            })
            .await;
    }
}

/// A participant action that composed onto another node and then waited for
/// a lock applies each composed action exactly once.
///
/// The action is two `do rc.{cv = cv + 1}` followed by a write to a contended
/// member. The composed actions run (the child buffers `cv = 3`) and then the
/// action waits. When the lock frees it resumes at the write, so neither
/// composed action is sent again: re-sending one under the same transaction
/// id would have the child read its own buffered `3` and buffer `4`.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_waiting_action_applies_its_composed_actions_exactly_once() {
    let mut s = Setup::new().await;
    let stmts = vec![s.bump(), s.bump(), s.touch_guard()];
    let tid = s.mid.with(|m| TxnId::new(m.node_id));

    s.run_waiting(&stmts, &tid, |younger| younger)
        .await
        .expect("the action resumes once the holder aborts");

    assert!(
        s.served.iter().all(|t| *t == tid),
        "every composed request belongs to the same transaction"
    );
    assert_eq!(s.served.len(), 2, "each composed action is sent once");
    assert_eq!(s.child_cv(&tid), 3, "two increments, so `cv` must end at 3");
}

/// Successive actions under one transaction keep what the earlier ones did.
///
/// An originator can compose two actions onto the same participant under one
/// transaction id. The second is a new dispatch, and the child keeps the
/// first's write for it to build on.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_second_composed_action_under_the_same_transaction_still_dispatches() {
    let mut s = Setup::new().await;
    let stmts = vec![s.bump()];
    let tid = s.mid.with(|m| TxnId::new(m.node_id));

    // Nothing is contended here: both actions run straight through
    for _ in 0..2 {
        s.run_action(&stmts, &tid)
            .await
            .expect("an uncontended composed action must succeed");
    }

    assert_eq!(s.served.len(), 2, "two separate actions are two dispatches");
    assert_eq!(s.child_cv(&tid), 3, "each action increments once");
}

/// An abort of the action's own transaction ends its wait with an error and
/// cleans up: the abort reaches the child it composed onto, which discards
/// its write, and `mid` keeps nothing of the transaction.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_abort_ends_a_waiting_action_and_cleans_up() {
    let mut s = Setup::new().await;
    let stmts = vec![s.bump(), s.touch_guard()];
    let tid = s.mid.with(|m| TxnId::new(m.node_id));

    let aborted = tid.clone();
    let error = s
        .run_waiting(&stmts, &tid, move |_| aborted)
        .await
        .expect_err("the abort ends the wait");
    assert!(matches!(error, EvalError::RunningTransaction(_)), "{error}");
    assert_eq!(s.served.len(), 1);
    assert_eq!(s.child_cv(&tid), 1, "the child was told to abort");
    assert!(!s.mid.with(|m| m.txns.contains_key(&tid)));
}
