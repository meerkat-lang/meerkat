//! Lock groups: a code update's locks, and those a peer asks for under its
//! transaction

use super::ManagerHandle;
use crate::net::{codec, LockGroup, MeerkatMessage};
use crate::runtime::interpreter::EvalError;
use crate::runtime::manager::{LockAcquisition, Manager};
use crate::runtime::txn::{TxnExecution, TxnId};
use std::collections::HashMap;

impl ManagerHandle {
    /// Acquire a request's locks in the shared entry. A nested failure rolls
    /// back only this request; a top-level failure discards the transaction.
    pub async fn handle_lock_request(
        &mut self,
        txn_id: TxnId,
        services: HashMap<String, LockGroup>,
    ) -> Result<(), EvalError> {
        let execution = self.with(|m| {
            codec::validate_lock_request(&services)
                .map_err(|e| EvalError::RuntimeError(e.to_string()))?;
            m.check_locks_accepted(&txn_id)?;
            Ok::<_, EvalError>(m.enter_txn(&txn_id))
        })?;
        self.lock_request(txn_id, services, execution).await
    }

    /// `handle_lock_request` for a valid request, its transaction already
    /// entered
    pub(crate) async fn lock_request(
        &mut self,
        txn_id: TxnId,
        services: HashMap<String, LockGroup>,
        execution: TxnExecution,
    ) -> Result<(), EvalError> {
        let mut acquired = LockAcquisition::default();
        let result = self
            .acquire_lock_group(&txn_id, &services, &mut acquired)
            .await;
        // Its transaction may have stopped taking locks while it waited:
        // aborted, or its owner past freezing its commit recipients
        let result = self.with(|m| {
            let result = result.and_then(|()| m.check_locks_accepted(&txn_id));
            m.finish_txn(&txn_id, result)
        });
        match result {
            Ok(()) => {
                self.with(|m| {
                    m.adopt(&txn_id, acquired.reused);
                    m.leave_txn(&txn_id, execution)
                });
                Ok(())
            }
            Err(EvalError::WaitOn(key)) => {
                // Local contention is discovered before any remote acquisition.
                self.with(|m| {
                    m.rollback_locks(&txn_id, &acquired.locks);
                    m.leave_txn(&txn_id, execution)
                });
                Err(EvalError::WaitOn(key))
            }
            Err(e) => {
                if execution.is_nested() {
                    self.with(|m| m.rollback_locks(&txn_id, &acquired.locks));
                    for addr in acquired.participants {
                        self.with(|m| m.txn_mut(&txn_id).participants.remove(&addr));
                        self.send_abort(addr, &txn_id).await;
                    }
                    // Its owner may have finished meanwhile
                    self.with(|m| m.leave_txn(&txn_id, execution));
                } else {
                    self.with(|m| m.fail_txn(&txn_id, execution));
                }
                Err(e)
            }
        }
    }

    /// Lock group acquisition: direct locks and transitive cascades here,
    /// then a `LockRequest` to each node owning a remote member reached
    pub(crate) async fn acquire_lock_group(
        &mut self,
        tid: &TxnId,
        services: &HashMap<String, LockGroup>,
        acquired: &mut LockAcquisition,
    ) -> Result<(), EvalError> {
        let requests = self.with(|m| m.lock_locally(tid, services, acquired))?;
        for (addr, remote_services) in requests {
            let msg = self.with(|m| {
                // No participant joins a transaction that no longer takes
                // locks: its abort, or its commit, may have gone out already
                m.check_locks_accepted(tid)?;
                if m.txn_mut(tid).participants.insert(addr.clone()) {
                    acquired.participants.insert(addr.clone());
                }
                Ok::<_, EvalError>(MeerkatMessage::LockRequest {
                    request_id: Manager::next_request_id(),
                    txn_id: tid.clone(),
                    services: remote_services,
                    reply_to: m.local_reply_addr(),
                })
            })?;
            let MeerkatMessage::LockRequest { request_id, .. } = msg else {
                unreachable!()
            };
            let timeout = format!("Timeout waiting for lock response from {:?}", addr);
            match self.rpc(addr, msg, request_id, timeout, Some(tid)).await? {
                MeerkatMessage::LockResponse { success: true, .. } => {
                    self.with(|m| m.check_txn(tid))?
                }
                MeerkatMessage::LockResponse { error, .. } => {
                    return Err(Manager::remote_error(error.unwrap_or_else(|| {
                        "Lock request rejected by remote node".to_string()
                    })));
                }
                _ => {
                    return Err(EvalError::LocalDispatchFailed(
                        "Unexpected reply to lock request".to_string(),
                    ))
                }
            }
        }
        Ok(())
    }
}
