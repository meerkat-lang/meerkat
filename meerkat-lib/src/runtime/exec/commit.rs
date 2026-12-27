//! Commit and abort, on the originator and on its participants

use super::ManagerHandle;
use crate::net::{Address, MeerkatMessage};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::EvalError;
use crate::runtime::txn::{TxnExecution, TxnId, VClock};
use crate::runtime::Manager;

impl ManagerHandle {
    /// Commit a transaction on this node and on every participant. Publish the
    /// resulting clock to the session only after the participants acknowledge.
    ///
    /// Stores this node's writes, commits the participants, and only then
    /// recomputes what derives from the writes. Propagating first would
    /// recompute a def over a remote member while that member's node is still
    /// holding its write buffered, storing a value that was never true
    ///
    /// Propagation is best-effort and runs even when a participant failed:
    /// the writes are stored, so the transaction has committed here and there
    /// is no way back
    ///
    /// Every write, here and on every participant, is stamped with the one
    /// `V_new` of §5.2, computed from what the participants reported
    pub(crate) async fn commit_txn(
        &mut self,
        tid: &TxnId,
        session_clock: Option<&mut VClock>,
    ) -> Result<(), EvalError> {
        let stamp = self.with(|m| m.commit_stamp(tid, session_clock.as_deref()));
        let (clock, writes) = match stamp {
            Ok(stamp) => stamp,
            Err(e) => {
                self.abort_participants(tid).await;
                return Err(e);
            }
        };
        if writes {
            let changed = self.with(|m| m.install_writes(tid, &clock));
            self.commit_stamped(tid, &clock, changed).await?;
        } else {
            // Read-only participants need only the Commit that releases their locks.
            self.commit_participants(tid, &VClock::new()).await?;
        }
        if let Some(session_clock) = session_clock {
            *session_clock = clock;
        }
        Ok(())
    }

    /// With `tid`'s writes on this node installed under `clock`, the
    /// transaction's `V_new`, commit its participants with the same clock,
    /// then propagate the `changed` members
    async fn commit_stamped(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
        changed: Vec<(Symbol, Symbol)>,
    ) -> Result<(), EvalError> {
        let result = self.commit_participants(tid, clock).await;
        self.with(|m| {
            for (service, var) in changed {
                m.propagate(service, var);
            }
        });
        result
    }

    /// Send `Commit`, carrying the transaction's `clock`, to every participant
    /// of `tid` (`decide`)
    pub(crate) async fn commit_participants(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
    ) -> Result<(), EvalError> {
        let participants = self.with(|m| m.freeze_participants(tid));
        self.decide(participants, |m| m.commit_request(tid, clock))
            .await
    }

    /// Participant side: apply and release a held transaction on `Commit`,
    /// stamping its writes with the originator's `clock` (#302 Option A:
    /// one already committing, or absent, succeeds at once)
    ///
    /// An error is a refusal, or a failure forwarding the commit to a node
    /// below. In the latter case the local commit is done all the same
    pub async fn commit_participant(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
    ) -> Result<(), EvalError> {
        match self.with(|m| m.begin_participant_commit(tid, clock))? {
            Some(changed) => self.forward_commit(tid, clock, changed).await,
            None => Ok(()),
        }
    }

    /// A participant's commit after its local writes are installed: commit
    /// the nodes below, propagate, then release its locks. Held until here,
    /// like the originator holds its own: releasing before the nodes below
    /// have committed would expose half of a distributed transaction to
    /// whoever takes the lock next
    pub(crate) async fn forward_commit(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
        changed: Vec<(Symbol, Symbol)>,
    ) -> Result<(), EvalError> {
        let result = self.commit_stamped(tid, clock, changed).await;
        self.with(|m| {
            m.release_all_locks(tid);
            m.txns.remove(tid);
        });
        result
    }

    /// Tell every participant of `tid` to abort, once. A failure is only
    /// logged: the caller is already reporting the failure that made it
    /// abort, and retrying the abort is #191
    pub(crate) async fn abort_participants(&mut self, tid: &TxnId) {
        if let Some((participants, execution)) = self.with(|m| m.begin_abort(tid)) {
            let _ = self.forward_abort(tid, participants, execution).await;
        }
    }

    /// Send `tid`'s abort to `participants` (`decide`), then leave the
    /// execution that kept its entry `Aborted` meanwhile
    pub(crate) async fn forward_abort(
        &mut self,
        tid: &TxnId,
        participants: Vec<Address>,
        execution: TxnExecution,
    ) -> Result<(), EvalError> {
        let result = self.decide(participants, |m| m.abort_request(tid)).await;
        self.with(|m| m.leave_and_remove_txn(tid, execution));
        result
    }

    /// Participant side: a peer's `Abort` for `tid` (`Manager::abort_txn`),
    /// with its forwarding awaited
    ///
    /// An error is a refusal, or a failure forwarding the abort to a node
    /// below. In the latter case the local abort is done all the same
    pub async fn abort_participant(&mut self, tid: &TxnId) -> Result<(), EvalError> {
        match self.with(|m| m.abort_txn(tid))? {
            Some((participants, execution)) => {
                self.forward_abort(tid, participants, execution).await
            }
            None => Ok(()),
        }
    }

    /// Send each of `participants` the `Commit` or `Abort` that `request`
    /// builds, awaiting its acknowledgement, so that normally its locks are
    /// released before this returns (and the process may exit). Returns the
    /// first failure, in `participants`' order
    ///
    /// Does not stop at a failure, or the later participants are left
    /// prepared and holding locks
    async fn decide(
        &mut self,
        participants: Vec<Address>,
        request: impl Fn(&Manager) -> (MeerkatMessage, u64),
    ) -> Result<(), EvalError> {
        let mut first_error = None;
        for addr in participants {
            let (msg, request_id) = self.with(|m| request(m));
            let commit = matches!(msg, MeerkatMessage::Commit { .. });
            let what = if commit { "commit" } else { "abort" };
            let timeout = format!("Timeout waiting for {what} acknowledgement");
            let reply = self.rpc(addr.clone(), msg, request_id, timeout, None).await;
            let acknowledged = match reply {
                Ok(MeerkatMessage::CommitResponse { success, error, .. }) if commit => {
                    Ok((success, error))
                }
                Ok(MeerkatMessage::AbortResponse { success, error, .. }) if !commit => {
                    Ok((success, error))
                }
                Ok(_) => Err(EvalError::LocalDispatchFailed(format!(
                    "Unexpected reply to {what}"
                ))),
                Err(e) => Err(e),
            }
            .and_then(|(success, error)| {
                success.then_some(()).ok_or_else(|| {
                    EvalError::LocalDispatchFailed(
                        error.unwrap_or_else(|| format!("Participant {what} failed")),
                    )
                })
            });
            if let Err(e) = acknowledged {
                log::warn!("participant {} failed to {}: {}", addr.0, what, e);
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}
