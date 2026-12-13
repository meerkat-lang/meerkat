//! Reads, local and remote, and the defs a transaction computes on read

use super::ManagerHandle;
use crate::runtime::ast::{Expr, Value};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::evaluator::eval_in;
use crate::runtime::interpreter::EvalError;
use crate::runtime::manager::Read;
use crate::runtime::txn::{Computing, ReadEntry, TxnExecution, TxnId};
use std::collections::HashMap;

impl ManagerHandle {
    /// The value of a member of a service, read under `tid` if given (see
    /// `lookup_with_clock`)
    pub async fn lookup(
        &mut self,
        member: Symbol,
        service: Symbol,
        tid: Option<&TxnId>,
    ) -> Result<Value, EvalError> {
        self.lookup_with_clock(member, service, tid)
            .await
            .map(|(value, _, _)| value)
    }

    /// Read a member with the clock and Sources of that same snapshot. Inside
    /// a transaction, the read is locked and repeatable, and a def is computed
    /// from the transaction's view. Outside one, it is the stored pair.
    ///
    /// Raises:
    ///     EvalError::VarNotFound: If the member does not exist in the service
    ///     EvalError::ServiceNotFound: If the service is not found
    pub async fn lookup_with_clock(
        &mut self,
        member: Symbol,
        service: Symbol,
        tid: Option<&TxnId>,
    ) -> Result<ReadEntry, EvalError> {
        self.read(member, service, tid, &mut Vec::new()).await
    }

    /// `lookup_with_clock` inside the defs this execution is computing on
    /// read: the innermost records the pair read
    pub(crate) async fn read(
        &mut self,
        member: Symbol,
        service: Symbol,
        tid: Option<&TxnId>,
        frames: &mut Vec<Computing>,
    ) -> Result<ReadEntry, EvalError> {
        let entry = match self.with(|m| m.begin_read(member, service, tid))? {
            Read::Done(entry) => entry,
            Read::Compute(code) => {
                let tid = tid.expect("only a transaction computes a def on read");
                let def = (service, member);
                let (value, reads) = self.evaluate_def(def, &code, tid, frames).await?;
                self.with(|m| m.memoise(tid, def, value, &reads))?
            }
            Read::Remote(wait) => {
                let reply = self.reply(wait).await?;
                self.with(|m| m.finish_lookup(service, member, tid, reply))?
            }
        };
        if let Some(frame) = frames.last_mut() {
            frame.reads.insert((service, member), entry.clone());
        }
        Ok(entry)
    }

    /// Evaluate `code`, the code of `def`, under `tid`, with the pair each
    /// member read returned. Evaluation has an empty environment and no batch
    /// of inputs, so every member it reads goes through `read` under `tid`,
    /// and is locked until the transaction ends. The def's frame, owned by
    /// this execution, detects a cycle, and is popped on every exit.
    pub(crate) async fn evaluate_def(
        &mut self,
        def: (Symbol, Symbol),
        code: &Expr,
        tid: &TxnId,
        frames: &mut Vec<Computing>,
    ) -> Result<(Value, HashMap<(Symbol, Symbol), ReadEntry>), EvalError> {
        if frames.iter().any(|frame| frame.def == def) {
            return Err(self.with(|m| {
                EvalError::RuntimeError(format!(
                    "Cyclic definition: '{}.{}' depends on itself",
                    m.interner.get(def.0),
                    m.interner.get(def.1)
                ))
            }));
        }
        frames.push(Computing {
            def,
            reads: HashMap::new(),
        });
        let value = eval_in(code, &[], self, def.0, Some(tid), frames).await;
        let frame = frames.pop().expect("pushed above");
        Ok((value?, frame.reads))
    }

    /// Participant side: serve a transactional remote read by acquiring and
    /// holding a read lock on the member under the shared transaction id (kept
    /// in `txns` until commit/abort), accumulating into any state this node
    /// already prepared for the same transaction.
    pub async fn remote_read_participant(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: TxnId,
    ) -> Result<ReadEntry, EvalError> {
        let execution = self.with(|m| {
            m.check_txn_active(&tid)?;
            Ok::<_, EvalError>(m.enter_txn(&tid))
        })?;
        self.read_participant(service, member, tid, execution).await
    }

    /// `remote_read_participant`, its transaction already entered
    pub(crate) async fn read_participant(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: TxnId,
        execution: TxnExecution,
    ) -> Result<ReadEntry, EvalError> {
        let result = self.lookup_with_clock(member, service, Some(&tid)).await;
        match self.with(|m| m.finish_txn(&tid, result)) {
            Ok(entry) => Ok(entry),
            // Wait-die wait: preserve the transaction so the parked read can
            // resume on release
            Err(e @ EvalError::WaitOn(_)) => Err(e),
            Err(e) => {
                // Could not acquire the read lock (e.g. conflict): release any
                // locks taken and do not keep this transaction prepared.
                self.discard_failed_participant_txn(&tid, execution).await;
                Err(e)
            }
        }
    }
}
