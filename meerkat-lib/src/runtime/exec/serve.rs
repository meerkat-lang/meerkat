//! Serving peers' requests that may wait. The dispatcher handles everything
//! else synchronously, and hands these to the runtime loop as `Work`, which
//! it spawns as a task of its own

use super::ManagerHandle;
use crate::net::{Address, MeerkatMessage};
use crate::runtime::ast::{ActionStmt, Value};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::EvalError;
use crate::runtime::manager::{
    abort_response, action_response, commit_response, TxnRequest, UpdateKey,
};
use crate::runtime::txn::{TxnExecution, TxnId, VClock};
use crate::runtime::update;

/// A request a node serves in a task of its own, because it may wait
pub(crate) enum Work {
    /// A lookup, action or lock request under a transaction, already entered
    /// so that an abort arriving before the task runs finds it
    Joined {
        request: TxnRequest,
        execution: TxnExecution,
    },
    /// A read outside any transaction
    Lookup {
        request_id: u64,
        reply_to: String,
        service: Symbol,
        member: Symbol,
    },
    /// An action outside any transaction, which commits at once
    Action {
        request_id: u64,
        reply_to: String,
        service: Symbol,
        stmts: Vec<ActionStmt>,
        env: Vec<(Symbol, Value)>,
    },
    /// A peer's admitted code update
    Update {
        key: UpdateKey,
        update: update::Transaction,
    },
    /// A participant's commit, its local writes installed
    ForwardCommit {
        request_id: u64,
        reply_to: String,
        tid: TxnId,
        clock: VClock,
        changed: Vec<(Symbol, Symbol)>,
    },
    /// A participant's abort, its local locks released, for the
    /// participants below
    ForwardAbort {
        request_id: u64,
        reply_to: String,
        tid: TxnId,
        participants: Vec<Address>,
        execution: TxnExecution,
    },
}

impl ManagerHandle {
    /// Do `work` and answer it
    pub(crate) async fn serve(&mut self, work: Work) {
        match work {
            Work::Joined { request, execution } => self.serve_joined(request, execution).await,
            Work::Lookup {
                request_id,
                reply_to,
                service,
                member,
            } => {
                let result = self.lookup_with_clock(member, service, None).await;
                self.with(|m| {
                    let response = m.lookup_reply(request_id, service, result);
                    m.finish_serving((reply_to, request_id), response);
                });
            }
            Work::Action {
                request_id,
                reply_to,
                service,
                stmts,
                env,
            } => {
                let result = self.execute_action_with_env(service, &stmts, &env).await;
                let response = action_response(request_id, result.map_err(|e| e.to_string()));
                self.with(|m| m.finish_serving((reply_to, request_id), response));
            }
            Work::Update { key, update } => self.apply_admitted_update(key, update).await,
            Work::ForwardCommit {
                request_id,
                reply_to,
                tid,
                clock,
                changed,
            } => {
                let result = self.forward_commit(&tid, &clock, changed).await;
                let response = commit_response(request_id, result.map_err(|e| e.to_string()));
                self.with(|m| m.finish_serving((reply_to, request_id), response));
            }
            Work::ForwardAbort {
                request_id,
                reply_to,
                tid,
                participants,
                execution,
            } => {
                let result = self.forward_abort(&tid, participants, execution).await;
                let response = abort_response(request_id, result.map_err(|e| e.to_string()));
                self.with(|m| m.finish_serving((reply_to, request_id), response));
            }
        }
    }

    /// Run a participant request, waiting for the locks it needs, and send
    /// its reply
    async fn serve_joined(&mut self, request: TxnRequest, execution: TxnExecution) {
        // Refused since it was entered, it must not start: an abort, or its
        // owner's commit, has gone out already, and could not reach a
        // participant added now
        let refused = self.with(|m| match &request {
            TxnRequest::Lock { txn_id, .. } => m.check_locks_accepted(txn_id),
            TxnRequest::Action { tid, .. } | TxnRequest::Lookup { tid, .. } => m.check_txn(tid),
        });
        if let Err(error) = refused {
            return self.with(|m| {
                m.leave_txn(request.tid(), execution);
                m.answer(request, Err(error))
            });
        }
        let result = match &request {
            TxnRequest::Action {
                service,
                stmts,
                env,
                tid,
                ..
            } => self
                .action_participant(*service, stmts, env, tid.clone(), execution)
                .await
                .map(|()| None),
            TxnRequest::Lookup {
                service,
                member,
                tid,
                ..
            } => self
                .read_participant(*service, *member, tid.clone(), execution)
                .await
                .map(Some),
            TxnRequest::Lock {
                txn_id, services, ..
            } => self
                .lock_request(txn_id.clone(), services.clone(), execution)
                .await
                .map(|()| None),
        };
        self.with(|m| m.answer(request, result));
    }

    /// Apply a peer's admitted code update, then hold it for its first values
    /// or answer its failure. Its admission is retired once, here or, if the
    /// task is dropped first, by `Admitted`'s drop
    async fn apply_admitted_update(&mut self, key: UpdateKey, mut update: update::Transaction) {
        let admitted = Admitted {
            handle: self.fork(),
            key: Some(key),
        };
        let result = update.apply(self).await;
        let key = admitted.retire();
        self.with(|m| m.applied_update(key, result));
    }

    /// #39: Fetch the source of a `.mkt` file from a remote server by path.
    ///
    /// Sends a `ServiceCodeRequest` and awaits the reply, reusing the same
    /// request/reply machinery as remote lookups. Returns the source text of
    /// the requested `.mkt` file. The caller processes it through the
    /// normal program-loading path (creating services and resolving imports),
    /// rather than a separate loop here, to avoid duplicating that logic. This
    /// is the mechanism a browser client uses to load a file it imports but
    /// cannot read from a local disk.
    pub async fn fetch_service_source(
        &mut self,
        path: &str,
        server_addr: Address,
    ) -> Result<String, EvalError> {
        let request_id = crate::runtime::Manager::next_request_id();
        let msg = MeerkatMessage::ServiceCodeRequest {
            request_id,
            path: path.to_string(),
            reply_to: self.with(|m| m.local_reply_addr()),
        };
        let timeout = format!("Timeout waiting for source of file '{}'", path);
        match self
            .rpc(server_addr, msg, request_id, timeout, None)
            .await?
        {
            MeerkatMessage::ServiceCodeResponse { source, .. } => Ok(source),
            MeerkatMessage::ServiceCodeError { error, .. } => {
                Err(EvalError::RemoteDispatchFailed(error))
            }
            _ => Err(EvalError::RemoteDispatchFailed(
                "Unexpected reply to service code request".to_string(),
            )),
        }
    }
}

/// An admitted update whose task has not yet retired its admission. Dropped
/// unretired, with the task, it retires the admission itself, answering the
/// peer if it still can, so a cancelled update never keeps a slot of its
/// peer's quota. Never drop one inside a `with` closure
struct Admitted {
    handle: ManagerHandle,
    key: Option<UpdateKey>,
}

impl Admitted {
    fn retire(mut self) -> UpdateKey {
        self.key.take().expect("retired once")
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        // Unwinding from a panic, the node is stopping, and the `Manager`
        // may be poisoned
        if std::thread::panicking() {
            return;
        }
        if let Some(key) = self.key.take() {
            let error = EvalError::RuntimeError("The update was cancelled".into());
            self.handle.with(|m| m.applied_update(key, Err(error)));
        }
    }
}
