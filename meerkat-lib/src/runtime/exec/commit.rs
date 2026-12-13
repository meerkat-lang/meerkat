//! Commit and abort, on the originator and on its participants

use super::ManagerHandle;
use crate::net::{Address, MeerkatMessage};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::EvalError;
use crate::runtime::txn::{TxnExecution, TxnId, VClock};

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
        let error = if writes {
            let changed = self.with(|m| m.install_writes(tid, &clock));
            self.commit_stamped(tid, &clock, changed).await
        } else {
            // Read-only participants need only the Commit that releases their locks.
            self.commit_participants(tid, &VClock::new()).await
        };
        if let Some(error) = error {
            return Err(error);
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
    ) -> Option<EvalError> {
        let error = self.commit_participants(tid, clock).await;
        self.with(|m| {
            for (service, var) in changed {
                m.propagate(service, var);
            }
        });
        error
    }

    /// Send `Commit`, carrying the transaction's `clock`, to every participant
    /// of `tid`, returning the first failure in the set's iteration order,
    /// which is arbitrary
    ///
    /// Does not stop at a failure, or the later participants are left
    /// prepared and holding locks
    pub(crate) async fn commit_participants(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
    ) -> Option<EvalError> {
        let participants = self.with(|m| m.freeze_participants(tid));
        let mut first_error = None;
        for addr in participants {
            if let Err(e) = self.send_commit(addr.clone(), tid, clock).await {
                log::warn!("participant {} failed to commit: {}", addr.0, e);
                first_error.get_or_insert(e);
            }
        }
        first_error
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
        let error = self.commit_stamped(tid, clock, changed).await;
        self.with(|m| {
            m.release_all_locks(tid);
            m.txns.remove(tid);
        });
        error.map_or(Ok(()), Err)
    }

    /// Centralized cleanup for a participant transaction that encountered a
    /// terminal failure: release local locks, abort sub-participants, and
    /// remove the entry once no active execution remains.
    pub(crate) async fn discard_failed_participant_txn(
        &mut self,
        tid: &TxnId,
        execution: TxnExecution,
    ) {
        self.with(|m| m.release_all_locks(tid));
        self.abort_participants(tid).await;
        self.with(|m| m.leave_and_remove_txn(tid, execution));
    }

    /// Tell every participant of `tid` to abort, once
    pub(crate) async fn abort_participants(&mut self, tid: &TxnId) {
        if let Some((participants, execution)) = self.with(|m| m.begin_abort(tid)) {
            self.forward_abort(tid, participants, execution).await;
        }
    }

    /// Send `tid`'s abort to `participants`, then leave the execution that
    /// kept its entry `Aborted` meanwhile
    pub(crate) async fn forward_abort(
        &mut self,
        tid: &TxnId,
        participants: Vec<Address>,
        execution: TxnExecution,
    ) {
        for addr in participants {
            self.send_abort(addr, tid).await;
        }
        self.with(|m| m.leave_and_remove_txn(tid, execution));
    }

    /// Participant side: a peer's `Abort` for `tid` (`Manager::abort_txn`),
    /// with its forwarding awaited
    pub async fn abort_participant(&mut self, tid: &TxnId) {
        if let Some(work) = self.with(|m| m.abort_txn(tid, None)) {
            self.serve(work).await;
        }
    }

    /// Originator side: ask a participant to commit, awaiting its acknowledgement
    async fn send_commit(
        &mut self,
        addr: Address,
        tid: &TxnId,
        clock: &VClock,
    ) -> Result<(), EvalError> {
        let (msg, request_id) = self.with(|m| m.commit_request(tid, clock));
        let reply = self
            .rpc(
                addr,
                msg,
                request_id,
                "Timeout waiting for commit acknowledgement".to_string(),
                None,
            )
            .await?;
        match reply {
            MeerkatMessage::CommitResponse { success: true, .. } => Ok(()),
            MeerkatMessage::CommitResponse { error, .. } => Err(EvalError::LocalDispatchFailed(
                error.unwrap_or_else(|| "Participant commit failed".to_string()),
            )),
            _ => Err(EvalError::LocalDispatchFailed(
                "Unexpected reply to commit".to_string(),
            )),
        }
    }

    /// Originator side: tell a participant to abort, awaiting acknowledgement
    /// so its locks are released before we return (and the process may exit).
    pub(crate) async fn send_abort(&mut self, addr: Address, tid: &TxnId) {
        let (msg, request_id) = self.with(|m| m.abort_request(tid));
        // We await the ack so that in the normal case the participant's locks
        // are released before we return. If the ack times out the participant
        // may still hold locks; durable abort retries and error reporting are
        // tracked under issue #54.
        let _ = self
            .rpc(
                addr,
                msg,
                request_id,
                "Timeout waiting for abort acknowledgement".to_string(),
                None,
            )
            .await;
    }
}
