//! Actions: an originator's transaction, its statements, and the parts of it
//! other nodes run as participants

use super::ManagerHandle;
use crate::net::ServiceNetId;
use crate::runtime::ast::{ActionStmt, Value};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::{execute, execute_seq, EvalError, ExecuteEffect};
use crate::runtime::manager::{
    retry_backoff, MAX_WAIT_DIE_RETRIES, WAIT_DIE_RETRY_BACKOFF_MS, WAIT_ON_RETRY_BACKOFF_MS,
};
use crate::runtime::txn::{TxnExecution, TxnId, VClock};

impl ManagerHandle {
    pub async fn execute_action(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
    ) -> Result<(), EvalError> {
        self.execute_action_with_env(service_name, stmts, &[]).await
    }

    /// Run the whole action in one transaction with the supplied lexical bindings.
    pub async fn execute_action_with_env(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
        initial_env: &[(Symbol, Value)],
    ) -> Result<(), EvalError> {
        self.execute_transaction(service_name, stmts, initial_env, None)
            .await
            .map(|_| ())
    }

    /// Commit one top-level client statement, retaining its history and any
    /// binding for the next statement. Return an expression's value for display.
    /// Start each session with an empty environment and clock and carry that
    /// pair across its statements.
    pub async fn execute_statement(
        &mut self,
        service_name: Symbol,
        stmt: &ActionStmt,
        env: &mut Vec<(Symbol, Value)>,
        session_clock: &mut VClock,
    ) -> Result<Option<Value>, EvalError> {
        let effect = self
            .execute_transaction(
                service_name,
                std::slice::from_ref(stmt),
                env,
                Some(session_clock),
            )
            .await?;
        match effect {
            ExecuteEffect::Binding(name, val) => {
                env.push((name, val));
                Ok(None)
            }
            ExecuteEffect::ExprValue(value) => Ok(Some(value)),
            ExecuteEffect::None => Ok(None),
        }
    }

    /// Each top-level statement commits independently. A failure ends the
    /// block and leaves its previously committed statements in place.
    pub async fn execute_test_block(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
    ) -> Result<(), EvalError> {
        let mut env = Vec::new();
        let mut session_clock = VClock::new();
        for stmt in stmts {
            self.execute_statement(service_name, stmt, &mut env, &mut session_clock)
                .await?;
        }
        Ok(())
    }

    /// Execute an action with lazy locking and retry the whole action on wait-die.
    /// A client statement uses the same driver and publishes its effect on commit.
    async fn execute_transaction(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
        initial_env: &[(Symbol, Value)],
        mut session_clock: Option<&mut VClock>,
    ) -> Result<ExecuteEffect, EvalError> {
        let mut txn_id = self.with(|m| TxnId::new(m.node_id));

        loop {
            let execution = self.with(|m| m.enter_txn(&txn_id));
            let effect = match stmts {
                [stmt] => execute(stmt, initial_env, self, service_name, &txn_id).await,
                _ => execute_seq(
                    stmts,
                    &mut initial_env.to_vec(),
                    self,
                    service_name,
                    &txn_id,
                )
                .await
                .map(|()| ExecuteEffect::None),
            };
            // Commit begins without yielding after the last check
            let effect = self.with(|m| {
                let effect = effect.and_then(|effect| {
                    m.check_buffered_writes(&txn_id)?;
                    Ok(effect)
                });
                let effect = m.finish_txn(&txn_id, effect)?;
                m.begin_commit_txn(&txn_id)?;
                Ok(effect)
            });
            let error = match effect {
                Ok(effect) => {
                    // A participant may refuse Commit after local writes were
                    // installed (#191). Report the error without retrying them.
                    let committed = self.commit_txn(&txn_id, session_clock.as_deref_mut()).await;
                    self.with(|m| {
                        m.release_all_locks(&txn_id);
                        m.leave_and_remove_txn(&txn_id, execution);
                    });
                    return committed.map(|()| effect);
                }
                Err(error) => error,
            };
            self.abort_participants(&txn_id).await;
            // The attempt is already discarded. Abort forwarding can return
            // to us during cleanup; it must not cancel a retry under a new ID.
            self.with(|m| {
                m.release_all_locks(&txn_id);
                m.leave_and_remove_txn(&txn_id, execution);
            });

            // A participant can park on its wait queue. The originator waits
            // by retrying with fresh buffers under the same transaction age.
            let backoff = match &error {
                EvalError::WaitOn(_) => WAIT_ON_RETRY_BACKOFF_MS,
                EvalError::WaitDieAbort(_) => WAIT_DIE_RETRY_BACKOFF_MS,
                _ => return Err(error),
            };
            if txn_id.iteration == MAX_WAIT_DIE_RETRIES {
                return Err(match error {
                    EvalError::WaitOn(key) => EvalError::WaitDieAbort(format!(
                        "gave up waiting for {} after {} retries",
                        self.with(|m| m.describe_wait_key(&key)),
                        MAX_WAIT_DIE_RETRIES
                    )),
                    other => other,
                });
            }
            txn_id = txn_id.retry();
            // The `Manager` is released while it backs off, so the holder's
            // commit or abort can arrive
            retry_backoff(backoff).await;
        }
    }

    /// Participant side: execute a composed action under a shared transaction
    /// ID received from the originator, then hold the transaction (locks and
    /// buffered writes) in `txns` until a `Commit` or `Abort` arrives
    ///
    /// Does not commit
    pub async fn execute_action_participant(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
        initial_env: &[(Symbol, Value)],
        tid: TxnId,
    ) -> Result<(), EvalError> {
        let execution = self.with(|m| {
            m.check_txn_active(&tid)?;
            Ok::<_, EvalError>(m.enter_txn(&tid))
        })?;
        self.action_participant(service_name, stmts, initial_env, tid, execution)
            .await
    }

    /// `execute_action_participant`, its transaction already entered
    pub(crate) async fn action_participant(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
        initial_env: &[(Symbol, Value)],
        tid: TxnId,
        execution: TxnExecution,
    ) -> Result<(), EvalError> {
        // A `WaitOn` parks the whole action and re-runs it from the first
        // statement, so a run that parks must leave the buffers as it found
        // them, or `x = x + 1` reads its own buffered `1` on replay and
        // commits `2`. Restored rather than cleared, because an earlier action
        // under the same transaction id may have buffered writes here too.
        // Locks and participants are kept: they hold this transaction's place
        // in line and still need committing or aborting with it.
        // `composed_seq` is rewound so a replayed composed action finds the
        // record the parked run left in `composed_done`. All of this goes
        // away once a parked action waits instead of re-running (#213 PR 5)
        let before = self.with(|m| {
            let txn = m.txn(&tid);
            (
                txn.written.clone(),
                txn.read_cache.clone(),
                txn.composed_seq,
            )
        });
        let mut env: Vec<(Symbol, Value)> = initial_env.to_vec();
        let exec_error = execute_seq(stmts, &mut env, self, service_name, &tid)
            .await
            .err();
        let exec_error = self.with(|m| {
            let mut exec_error = exec_error.or_else(|| m.check_buffered_writes(&tid).err());
            // Positions are dense, so a completed run that did not reach every
            // recorded one branched past a composed action the parked run made,
            // whose effect is buffered on the other node all the same. Positions
            // below `start` belong to earlier actions under this transaction id
            let start = before.2 as usize;
            let composed_seq = m.txn(&tid).composed_seq as usize;
            let composed_done_len = m.txn(&tid).composed_done.len();
            if exec_error.is_none() && composed_seq < composed_done_len {
                exec_error = Some(EvalError::LocalDispatchFailed(format!(
                    "replayed action dispatched {} composed actions, but its parked run \
                     had completed {}",
                    composed_seq - start,
                    composed_done_len - start
                )));
            }
            let exec_error = m.finish_txn(&tid, exec_error.map_or(Ok(()), Err)).err();
            if let Some(e @ EvalError::WaitOn(_)) = exec_error {
                let txn = m.txn_mut(&tid);
                (txn.written, txn.read_cache, txn.composed_seq) = before;
                return Err(e);
            }
            Ok(exec_error)
        })?;
        if let Some(e) = exec_error {
            self.discard_failed_participant_txn(&tid, execution).await;
            return Err(e);
        }
        Ok(())
    }

    /// Run `stmts` on the node owning `service_net_id`, under `tid` if given,
    /// so it holds what it did for this transaction's commit or abort
    pub async fn remote_action(
        &mut self,
        service_net_id: &ServiceNetId,
        stmts: Vec<ActionStmt>,
        env: Vec<(Symbol, Value)>,
        tid: Option<&TxnId>,
    ) -> Result<(), EvalError> {
        let Some((wait, claim)) =
            self.with(|m| m.send_remote_action(service_net_id, &stmts, env, tid))?
        else {
            return Ok(());
        };
        let reply = self.reply(wait).await?;
        self.with(|m| m.finish_remote_action(tid, claim, reply))
    }
}
