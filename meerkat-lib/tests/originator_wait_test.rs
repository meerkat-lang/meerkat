//! Wait-die's "wait" half has to reach the node that started the transaction.
//!
//! A participant that cannot take a lock because the holder is younger returns
//! `EvalError::WaitOn`, and the runtime parks the request on the contended
//! key and re-runs it when the lock frees. An originator has no such queue: it
//! drives its own transaction, so the only way it can wait is to abort and run
//! the transaction again.
//!
//! Any cross-service read inside a transaction takes a read lock through
//! `lookup`, so a plain `p.get_n` in an action is enough to come back `WaitOn`.

use meerkat_lib::net::{Address, MeerkatMessage, NetworkCommand, NetworkEvent, ServiceNetId};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};
use meerkat_lib::runtime::testing::{listening, TestNode};
use meerkat_lib::runtime::txn::{TxnId, VarLock};
use meerkat_lib::runtime::Manager;
use std::sync::atomic::{AtomicUsize, Ordering};

const PROGRAM: &str = "
    service p {
        var n = 1;
        pub def get_n = n;
    }
    service q {
        var w = 0;
    }
";

/// `w = p.get_n`: a plain read across the service boundary, inside the
/// transaction, which takes the contended read lock.
fn read_get_n(m: &mut Manager) -> ActionStmt {
    ActionStmt::Assign {
        name: m.interner.insert("w"),
        expr: Expr::MemberAccess {
            service_name: m.interner.insert("p"),
            member_name: m.interner.insert("get_n"),
        },
    }
}

/// Write-lock `p.get_n` on behalf of a transaction younger than any this
/// process is about to mint, which is the case wait-die resolves by waiting.
fn hold_get_n_by_a_younger_transaction(m: &mut Manager) {
    let p = m.interner.insert("p");
    let get_n = m.interner.insert("get_n");
    let younger = TxnId {
        timestamp: u128::MAX,
        node_id: m.node_id,
        iteration: 0,
    };
    m.services
        .get_mut(&p)
        .unwrap()
        .vars
        .get_mut(&get_n)
        .unwrap()
        .lock = VarLock::WriteLocked(younger);
}

/// A wait that never resolves must still be reported in terms of the program,
/// not as the runtime's own control signal.
#[tokio::test]
async fn test_originator_reports_a_contended_member_not_a_wait_key() {
    let mut m = TestNode::new(PROGRAM).await;
    m.with(hold_get_n_by_a_younger_transaction);

    let q = m.sym("q");
    let stmts = vec![m.with(read_get_n)];

    let err = m
        .execute_action(q, &stmts)
        .await
        .expect_err("the contended read cannot succeed while the lock is held");
    let msg = err.to_string();
    assert!(
        msg.contains("p.get_n"),
        "the message must name what was contended, got: {msg}"
    );
    assert!(
        !msg.contains("Symbol(") && !msg.contains("ServiceNetId("),
        "`WaitOn` carries interned ids that mean nothing outside this node and \
         must not reach the caller, got: {msg}"
    );
}

/// The transaction has to be run again, not abandoned at the first contention.
///
/// Each attempt aborts its participants before retrying, so a participant that
/// counts the `Abort`s it is sent counts the attempts -- and the originator
/// awaits each acknowledgement, so the count is not timing-dependent.
#[tokio::test(flavor = "multi_thread")]
async fn test_originator_retries_the_transaction_on_a_wait() {
    let (mut peer_net, peer_addr) = listening().await;

    let (mut m, _) = TestNode::listening(PROGRAM).await;
    m.with(hold_get_n_by_a_younger_transaction);

    let q = m.sym("q");

    // The `do` runs first so the peer is a registered participant by the time
    // the read below contends.
    let remote = ServiceNetId::new(format!("{}/rem", peer_addr.0));
    let stmts = vec![
        ActionStmt::Do(Expr::Literal {
            val: Value::ActionClosure {
                stmts: Vec::new(),
                env: Vec::new(),
                service_net_id: remote,
            },
        }),
        m.with(read_get_n),
    ];

    let aborts = AtomicUsize::new(0);
    let peer = async {
        loop {
            match peer_net.event_rx.try_recv() {
                Ok(NetworkEvent::MessageReceived { msg, .. }) => match msg {
                    MeerkatMessage::ActionRequest {
                        request_id,
                        reply_to,
                        ..
                    } => {
                        let _ = peer_net
                            .handle_command(NetworkCommand::SendMessage {
                                addr: Address::new(&reply_to),
                                msg: MeerkatMessage::ActionResponse {
                                    request_id,
                                    success: true,
                                    error: None,
                                    history: Vec::new(),
                                    writes: Vec::new(),
                                },
                            })
                            .await;
                    }
                    MeerkatMessage::Abort {
                        request_id,
                        reply_to,
                        ..
                    } => {
                        aborts.fetch_add(1, Ordering::SeqCst);
                        let _ = peer_net
                            .handle_command(NetworkCommand::SendMessage {
                                addr: Address::new(&reply_to),
                                msg: MeerkatMessage::AbortResponse { request_id },
                            })
                            .await;
                    }
                    _ => {}
                },
                Ok(_) => {}
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(1)).await,
            }
        }
    };

    let result = tokio::select! {
        biased;
        r = m.execute_action(q, &stmts) => r,
        _ = peer => unreachable!("the stand-in participant runs until the transaction is done"),
    };
    result.expect_err("the contended read cannot succeed while the lock is held");

    let attempts = aborts.load(Ordering::SeqCst);
    assert_eq!(
        attempts,
        meerkat_lib::runtime::manager::MAX_WAIT_DIE_RETRIES as usize + 1,
        "the transaction must be retried through the wait-die budget, not \
         abandoned after the first contention"
    );
}
