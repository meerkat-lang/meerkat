//! Actions: an originator's transaction, its statements, and the parts of it
//! other nodes run as participants

use super::ManagerHandle;
use crate::net::ServiceNetId;
use crate::runtime::ast::{ActionStmt, Value};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::{execute, execute_seq, EvalError, ExecuteEffect};
use crate::runtime::manager::{retry_backoff, MAX_WAIT_DIE_RETRIES};
use crate::runtime::txn::{CodeVersions, TxnExecution, TxnId, VClock};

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
        self.execute_transaction(service_name, stmts, initial_env, None, None)
            .await
            .map(|_| ())
    }

    /// Commit one top-level client statement, retaining its history and any
    /// binding for the next statement. Return an expression's value for display.
    /// Start each session with an empty environment, data clock, and code
    /// history, and carry them across its statements.
    pub async fn execute_statement(
        &mut self,
        service_name: Symbol,
        stmt: &ActionStmt,
        env: &mut Vec<(Symbol, Value)>,
        session_clock: &mut VClock,
        code_history: &mut CodeVersions,
    ) -> Result<Option<Value>, EvalError> {
        let effect = self
            .execute_transaction(
                service_name,
                std::slice::from_ref(stmt),
                env,
                Some(session_clock),
                Some(code_history),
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
        let mut code_history = CodeVersions::default();
        for stmt in stmts {
            self.execute_statement(
                service_name,
                stmt,
                &mut env,
                &mut session_clock,
                &mut code_history,
            )
            .await?;
        }
        Ok(())
    }

    /// Execute an action with lazy locking, waiting for a lock held by
    /// younger transactions and retrying the whole action when it dies
    /// (wait-die). A client statement uses the same driver and publishes its
    /// effect on commit.
    async fn execute_transaction(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
        initial_env: &[(Symbol, Value)],
        mut session_clock: Option<&mut VClock>,
        mut code_history: Option<&mut CodeVersions>,
    ) -> Result<ExecuteEffect, EvalError> {
        let mut txn_id = self.with(|m| TxnId::new(m.node_id));

        loop {
            let (execution, seeded) = self.with(|m| {
                let execution = m.enter_txn(&txn_id);
                let seeded = code_history
                    .as_deref()
                    .map_or(Ok(()), |history| m.record_code_history(&txn_id, history));
                (execution, seeded)
            });
            let effect = match seeded {
                Err(error) => Err(error),
                Ok(()) => match stmts {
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
                },
            };
            // Commit begins without yielding after the last check
            let effect = match effect {
                Ok(effect) => self
                    .locking(|m| {
                        m.check_buffered_writes(&txn_id)?;
                        Ok(m.begin_commit_txn(&txn_id)?)
                    })
                    .await
                    .map(|()| effect),
                Err(error) => Err(error),
            };
            let effect = self.with(|m| m.finish_txn(&txn_id, effect));
            let error = match effect {
                Ok(effect) => {
                    // A participant may refuse Commit after local writes were
                    // installed (#191). Report the error without retrying them.
                    let committed = self.commit_txn(&txn_id, session_clock.as_deref_mut()).await;
                    self.with(|m| {
                        if committed.is_ok() {
                            if let Some(history) = code_history.as_deref_mut() {
                                *history = m.txn(&txn_id).code_history.clone();
                            }
                        }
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

            // A transaction that died retries with fresh buffers under the
            // same transaction age
            if !matches!(error, EvalError::WaitDieAbort(_))
                || txn_id.iteration == MAX_WAIT_DIE_RETRIES
            {
                return Err(error);
            }
            txn_id = txn_id.retry();
            // The `Manager` is released while it backs off, so the holder's
            // commit or abort can arrive
            retry_backoff().await;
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

    /// `execute_action_participant`, its transaction already entered. A
    /// failure fails its transaction here (`Manager::fail_txn`), unless it
    /// joined an execution of it, such as a read-back into an outer one
    /// suspended here: it then leaves the transaction to that execution,
    /// which the failure reaches through its reply
    pub(crate) async fn action_participant(
        &mut self,
        service_name: Symbol,
        stmts: &[ActionStmt],
        initial_env: &[(Symbol, Value)],
        tid: TxnId,
        execution: TxnExecution,
    ) -> Result<(), EvalError> {
        let mut env: Vec<(Symbol, Value)> = initial_env.to_vec();
        let result = match execute_seq(stmts, &mut env, self, service_name, &tid).await {
            Ok(()) => self.locking(|m| m.check_buffered_writes(&tid)).await,
            Err(error) => Err(error),
        };
        self.finish_participant(&tid, result, execution)
    }

    /// End a participant's execution of `tid` with `result`, failing the
    /// transaction (`action_participant`)
    pub(crate) fn finish_participant<T>(
        &mut self,
        tid: &TxnId,
        result: Result<T, EvalError>,
        execution: TxnExecution,
    ) -> Result<T, EvalError> {
        self.with(|m| {
            let result = m.finish_txn(tid, result);
            if result.is_err() && !execution.is_nested() {
                m.fail_txn(tid, execution);
            } else {
                m.leave_txn(tid, execution);
            }
            result
        })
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
        let wait = self.with(|m| m.send_remote_action(service_net_id, &stmts, env, tid))?;
        let reply = self.reply(wait).await?;
        self.with(|m| m.finish_remote_action(tid, reply))
    }
}
