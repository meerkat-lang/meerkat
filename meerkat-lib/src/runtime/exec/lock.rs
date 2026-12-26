//! Lock waits, and lock groups: a code update's locks, and those a peer asks
//! for under its transaction

use super::ManagerHandle;
use crate::net::{codec, LockGroup, MeerkatMessage};
use crate::runtime::interpreter::EvalError;
use crate::runtime::manager::{shutting_down, Blocked, Manager};
use crate::runtime::txn::{TxnExecution, TxnId};
use std::collections::HashMap;

impl ManagerHandle {
    /// Run `step`, which takes locks, until it no longer waits for one. A
    /// wait is registered in the same `with` as the acquisition that failed
    /// (`Manager::lock`), and its grant records the lock in the
    /// transaction's entry, so the step finds it held when it runs again.
    /// The locks it took before waiting stay held meanwhile. An abort of the
    /// transaction, or the node's shutdown, ends the wait with an error
    pub(crate) async fn locking<T>(
        &mut self,
        mut step: impl FnMut(&mut Manager) -> Result<T, Blocked>,
    ) -> Result<T, EvalError> {
        loop {
            match self.with(&mut step) {
                Ok(value) => return Ok(value),
                Err(Blocked::Error(error)) => return Err(error),
                Err(Blocked::Wait(grant)) => {
                    grant.await.unwrap_or_else(|_| Err(shutting_down()))?
                }
            }
        }
    }

    /// Acquire a request's locks in the shared entry. A failure fails the
    /// transaction here, unless the request joined another execution of it,
    /// whose transaction it then leaves to that execution's outcome, with
    /// the locks and participants it added: its failure reaches the
    /// transaction's originator, whose abort releases them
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
        let result = self.acquire_lock_group(&txn_id, &services).await;
        // Its transaction may have stopped taking locks while it waited:
        // aborted, or its owner past freezing its commit recipients
        let result = self.with(|m| result.and_then(|()| m.check_locks_accepted(&txn_id)));
        self.finish_participant(&txn_id, result, execution)
    }

    /// Lock group acquisition: direct locks and transitive cascades here,
    /// then a `LockRequest` to each node owning a remote member reached
    pub(crate) async fn acquire_lock_group(
        &mut self,
        tid: &TxnId,
        services: &HashMap<String, LockGroup>,
    ) -> Result<(), EvalError> {
        let requests = self.locking(|m| m.lock_locally(tid, services)).await?;
        for (addr, remote_services) in requests {
            let msg = self.with(|m| {
                // No participant joins a transaction that no longer takes
                // locks: its abort, or its commit, may have gone out already
                m.check_locks_accepted(tid)?;
                m.txn_mut(tid).participants.insert(addr.clone());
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
