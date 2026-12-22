//! Operations that may wait: on a reply, a backoff, or another node. Each
//! one reaches the `Manager` through its task's `ManagerHandle`, between its
//! awaits, so the node keeps serving while it waits (#213). The `Manager`
//! itself is synchronous.

mod action;
mod commit;
mod handle;
mod lock;
mod read;
mod serve;
mod service;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub use handle::ManagerHandle;
pub(crate) use serve::Work;

use crate::net::{Address, MeerkatMessage};
use crate::runtime::interpreter::EvalError;
use crate::runtime::manager::ReplyWait;
use crate::runtime::txn::TxnId;

impl ManagerHandle {
    /// Send `msg` as request `request_id` and await its reply, with the
    /// `Manager` released meanwhile. A request made for `tid` is woken by an
    /// abort of `tid`, and reports the abort.
    pub(crate) async fn rpc(
        &mut self,
        addr: Address,
        msg: MeerkatMessage,
        request_id: u64,
        timeout_msg: String,
        tid: Option<&TxnId>,
    ) -> Result<MeerkatMessage, EvalError> {
        let wait = self.with(|m| m.send_request(addr, msg, request_id, timeout_msg, tid))?;
        self.reply(wait).await
    }

    /// Await the reply `wait` registered. A wait that ends without one
    /// reports its transaction's abort, if that is why; a reply that came
    /// says why it failed, and its caller rechecks the transaction before
    /// using a success
    pub(crate) async fn reply(&mut self, mut wait: ReplyWait) -> Result<MeerkatMessage, EvalError> {
        let reply = wait.reply().await;
        if reply.is_err() {
            self.with(|m| {
                m.pending_replies.remove(&wait.request_id);
                wait.tid.as_ref().map_or(Ok(()), |tid| m.check_txn(tid))
            })?;
        }
        reply
    }
}
