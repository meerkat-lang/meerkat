# Implementation plan: suspendable execution (#213)

Drafted 2026-12-06 for review, after #28 completed with slice F (#335). No
implementation changes are included.

The design is [Suspendable execution](../design/suspendable-execution.md),
step 4. This plan records the target architecture, the order of work as five
pull requests, the rules that keep suspended work safe, and the evidence each
step needs. The step-3 scaffolding it removes is listed in the
[event-loop plan's slice F audit](event-loop-plan.md#slice-f-audit-and-evidence).

## Why

A running action holds `&mut Manager` until it finishes, so a node does nothing
else while one of its actions waits for a remote reply or a lock. #28 built one
event loop with persistent reply mailboxes and a single command entry point,
but kept scaffolding that exists only because execution cannot suspend:

- the restricted RPC pump (`Manager::serve_until`), which serves callbacks
  while the caller still holds the `Manager`;
- the rejection of read-backs into a running transaction (#300);
- participant parking and replay (#209, task 09);
- the originator's bounded retry on a wait-die wait;
- the hand-back of nested lock reservations in `manager/running.rs`;
- the first-value wait that keeps its caller's stack and borrow
  (`await_first_values`).

The goals are those of the design: a node stays responsive while its actions
wait for replies, a park becomes a wait on a lock grant with the locks kept, and
an older transaction no longer gives up under contention.

## Target architecture

**`impl Manager` is synchronous.** It holds node state, the transaction table,
locks and their waiters, reply routing (`pending_replies`), update admissions,
watches and the codec. The end state has no `async fn` under
`runtime/manager/`, which a reviewer can check with grep.

**`ManagerHandle`** (new, `runtime/exec/handle.rs`, about 40 lines) wraps
`Rc<RefCell<Manager>>` in a private field. Its only access is
`with(&mut self, FnOnce(&mut Manager) -> R)`, plus `fork()` for spawning a task
with its own handle; it does not implement `Clone`. Because the closure is
synchronous and its result cannot borrow its argument, the compiler rules out
holding the `Manager` across an `.await`, as the design requires.

**Async operations live in `runtime/exec/`** as methods on `ManagerHandle`,
each shaped as `with`, then await, then `with` again: `rpc`, `read`,
`remote_action`, `run_transaction`, `commit`, `abort`, `lock_group`,
`serve(Work)`, `apply_update`, `create_service` and import resolution.
`update.rs` takes the handle.

**The evaluator has two sources** (`EvalContext` in `interpreter/evaluator.rs`):

- `Snapshot { &mut Manager, inputs }` for propagation and watches. It never
  suspends and is run through one `eval_now`, which polls the future once with
  `now_or_never`.
- `Txn { &mut ManagerHandle, TxnId }` for actions. Compute-on-read becomes a
  synchronous `begin_read` returning `Read::{Done, Compute(code),
  Remote(ReplyWait), Wait(grant)}`. The evaluation of a computed def, and every
  await, happen outside any borrow.

**One transaction table**, `Manager.txns: HashMap<TxnId, TxnEntry>`, with
`state: Active | Committing | Aborted`. Executions hold only a `TxnId` and
re-check the entry through `txn_mut(tid)` after every await. It replaces
`pending_txns`, `RunningTransactions`, `Registration`, `RunningTransaction` and
the rest of `running.rs`. A read-back, a nested `LockRequest`, a `Commit` and an
`Abort` all reach a suspended execution through its entry.

**The runtime loop** owns the handle and the inbox, which moves out of
`Manager`. It selects only on the drop-safe `inbox.recv()` and
`sleep_until(maintenance_due)`, runs synchronous handlers inside `with`, and
spawns work that may wait with `spawn_local` in a `LocalSet` the runtime owns:
local commands, and network requests that run actions, reads, lock groups,
updates, or forward commits and aborts.

**Reused from #28:** `send_request` and `ReplyWait` already split an RPC into
register-and-send and an await that needs no `Manager`; `release_locks` is
already the single point where locks are released; the inbox, `Event`, the
message classifier in `dispatch_event`, the persistent per-request mailboxes
(#307), `maintenance_due` and `owes_peers` all survive.

## Order of work

Five pull requests. PRs 1 to 3 are small, change no behaviour, and are
independent of each other; PR 4 needs all three; PR 5 needs PR 4. Each PR
deletes what it replaces, updates this plan and the design page, and marks
#213's checklist items complete only with merged code and its evidence.

Landing the handle refactor before spawning (PR 4 split in two) was
considered. It would need a temporary `Access { Held(&mut Manager),
Shared(&mut ManagerHandle) }` type, written and then deleted, because the
step-3 pump must hold the `Manager` across its awaits. PR 4 instead introduces
the handle and spawning together, organised as commits a reviewer can follow
one at a time.

### PR 1: synchronous sends, no `Send` bounds

No behaviour change.

- `NetworkActor` gains synchronous `send_message` and `local_addresses`. The
  `SendMessage` and `GetLocalAddresses` arms of `handle_command`
  (`net/actor.rs`) never await. `send_request`, `send_oneway`,
  `local_reply_addr` and `emit_update` become synchronous, which removes
  `async` from about 25 `Manager` methods.
- `#[async_recursion(?Send)]` on `eval_with_inputs` and `execute`. Delete the
  `SendWrapper`s around wasm timers (`manager/mod.rs`), the `+ Send` on the
  `for` loop's boxed iterator, and the `send_wrapper` dependency if nothing else
  uses it. Nothing spawns a `Manager` future across threads today.

Evidence: CI, including the wasm checks of `meerkat-lib` and `meerkat-wasm`,
with tests unchanged.

### PR 2: synchronous reactive path

Fixes a latent bug; otherwise no behaviour change.

- `propagate`, `recompute_def`, `advance_batch`/`advance_def`,
  `handle_update`, `deliver`, `first_values`, `install_graphs`,
  `complete_code_updates` and watch evaluation become synchronous, evaluating
  through `Snapshot` and `eval_now`.
- The bug: `lookup_name` (`interpreter/evaluator.rs`), which serves field
  access and the table reads of `fold` and `map`, ignores the batch's `inputs`
  and falls through to `Manager::lookup`. A recomputation during propagation
  can therefore send a remote lookup. Snapshot reads answer from `inputs` or
  return `InputNotReady`.
- `Manager::watching` goes: a watch's read of a remote service fails in
  `Snapshot` mode, before any RPC.

Evidence: confirm first that the dependency graph's inputs cover reads made
through closures, `fold` and `map`. Add a regression in which a def over a
remote table or record field is recomputed during propagation: no RPC, and the
correct value.

### PR 3: one transaction table

No behaviour change.

- `Manager.txns` and `TxnEntry`; transaction access by `TxnId`.
  `execute_transaction` and `execute_action_participant` stop taking their
  transaction out of the table while they run (`checkout_transaction` goes), so
  a nested `LockRequest` adds to the entry directly, and `Commit` and `Abort`
  find a running participant.
- Delete `running.rs`'s hand-back: `State`'s `locked`, `service_locked` and
  `participants`, `collect_reservations`, `park_locks` and the `count > 1`
  rules. The doomed and aborting marks become `TxnEntry.state`. A marker for
  an executing transaction keeps the read-back rejection working until PR 4.

Evidence: `registration_lifecycle`,
`failed_nested_lock_request_preserves_outer_reservations`,
`nested_wait_allows_later_network_lock_request` and
`abort_ack_precedes_cleanup_while_child_is_parked`, rewritten against the table
with the same outcomes.

### PR 4: the handle and suspended execution

The behaviour change. Suggested commits: (a) the handle, with the runtime owning
the handle, inbox and `LocalSet`; (b) the evaluator's `Txn` source and the
read and remote-action operations; (c) commit, abort and lock-group operations;
(d) updates, imports and `create_service`; (e) spawning, deletions and tests.

- **Sessions.** A session's `env` and `clock` move into its running command and
  come back through an `Event::Done`. Commands from one session stay in order,
  while other sessions and the network proceed. `bootstrap` drives the loop
  until its command finishes.
- **Dispatch** returns `Option<Work>`, one of `Lookup`, `Action`, `Lock`,
  `Update`, `ForwardCommit` or `ForwardAbort`, which the loop spawns through
  `exec::serve`. Replies, deliveries, source requests and aborts of unknown
  transactions are handled synchronously.
- **RPCs** await `ReplyWait::reply()` with the `Manager` released. A read-back
  joins the suspended transaction's entry and is served.
- **Watches and held updates** are checked synchronously after each local
  commit, delivery and update install. This keeps per-statement watch output,
  and also closes the gap in which deliveries handled inside the RPC pump
  triggered no watch check. A local update's first-value wait awaits a oneshot
  that `complete_code_updates` completes.
- **Admissions** are keyed by request id (`Applying` or `Completing`), inserted
  before the update is spawned and removed with its reply. This fixes the
  hazard noted on #213, where a cancelled update never pops its entry from
  `applying_updates` and permanently uses one of its peer's slots.
- **Shutdown** refuses new commands, waits for running ones, serves while
  `owes_peers()` (transactions, requests being served, admissions), fails lock
  waiters and clears `pending_replies` at the deadline, then closes the network.
- **Deleted:** `serve_until` and the dispatcher's `serve` flag, the network
  part of `deferred_events`, `Manager::{inbox, receive_event, try_incoming,
  take_deferred_network, dispatch_events}`, the read-back rejection arms and
  `read_back_error`, and the `await_first_values` pump. `serve_network_events`
  and `dispatch_network_events` remain thin wrappers for the browser adapter
  (until slice W) and for tests.
- **Test churn.** About 130 test call sites, and the browser adapter, call the
  `Manager`'s async entry points directly (`execute_action`,
  `execute_statement`, `lookup`, `serve_network_events`). These stay as
  wrappers that move the `Manager` into a temporary handle (`Manager` already
  implements `Default`), drive the runtime's dispatcher until the operation and
  the work it spawned finish, and move it back.
- Parking, replay and the originator retry still work in this PR, now without
  blocking the loop: their backoff releases the `Manager`.

### PR 5: lock waits replace parking, replay and wait retries

- The `acquire_*` functions return `Acquire::{Held, Wait(WaitKey), Die}`, and
  `EvalError::WaitOn` goes.
- Waiters: `HashMap<WaitKey, Vec<Waiter { tid, want, grant: oneshot }>>`,
  oldest first. A waiter registers in the same `with` as its failed acquire, so
  no release can fall between them.
- `release_locks` grants oldest first by re-running each waiter's `want`. It
  records a granted lock in the waiter's entry before sending the grant, so an
  abort releases it even if the waiter never runs again; it skips closed
  receivers; it stops at an older waiter that is still blocked, so no one jumps
  ahead; and it sends `Die` to a waiter that is now younger than the holder.
  Abort, doom and shutdown remove a waiter and send it an error.
- Originators, participants and lock groups, including updates, wait with their
  locks held. The die retry is wait-die itself and stays, with its existing cap.
  `WaitParked` keepalives go to requests being served while they wait.
- **Deleted:** task 09's re-dispatch (`ParkedRequest`, `wait_queue`,
  `freed_awaiting_wake`, `park_request*`, `take_ready_waiters`,
  `purge_parked_txn`, `refuse_parked`, `run_and_reply_or_park`,
  `dispatch_parked`, `wake_freed`, `parked_keepalive_targets`); #209's replay
  (`composed_done`, `composed_seq`, `ComposedCall`, `Manager::fingerprint`, the
  replay branch in `remote_action`, and the rollback and position check in
  `execute_action_participant`); `WAIT_ON_RETRY_BACKOFF_MS` and the wait arm of
  `execute_transaction`'s retry; and `handle_lock_request`'s rollback of a
  partial acquisition.
- **Tests:** delete `parked_replay_test.rs` and the unit tests #213 lists.
  Rewrite the wait-queue tests as grant-order tests, and
  `test_wait_die_parked_request_resumes_after_release` as a test that the
  request resumes without re-running. In `originator_wait_test`, an older
  originator outlasts the old retry window.

**Estimated size.** About 850 production lines deleted and 700 added (the
handle, the transaction table, lock waiters, the split operations and session
handling in the driver), leaving one mechanism instead of two. About 2,500 test
lines are deleted or rewritten.

## Rules for suspended work

These apply from PR 4 on, and reviewers should check each await against them.

1. The loop's select contains only drop-safe waits; handlers run after it.
2. A task awaits only drop-safe receivers. Their registrations live in the
   `Manager`, and whoever completes them cleans them up.
3. No `Manager` state is pushed before an await and popped after it.
4. After every await, an execution re-checks its transaction through
   `txn_mut`, and carries no facts (such as "this lock is already held") across
   the await.
5. Once `begin_commit` succeeds, the commit runs to completion.

## Interleavings to test first

Write these tests before the code they cover, in PR 4 or PR 5:

- **Read-back served.** A is suspended waiting on B, and B calls back into A
  under the same transaction id. The callback sees A's buffered writes, memos
  are invalidated, and clocks are recorded.
- **Abort of a suspended participant.** Acknowledged at once; the task wakes
  with an error; cleanup happens exactly once; no reply is sent afterwards.
- **Commit while an execution for the same id is still running or suspended.**
- **Lock grants.** A release and a registration in the same turn; three waiters
  woken oldest first; a doomed waiter removed from the queue.
- **Update admission** under interleaving, and #213's cancellation regression:
  the peer's full quota is restored exactly once.
- **Between local install and propagation**, across `commit_participants`,
  another task runs; the locks held until release must cover its reads.
- **Shutdown** with a command that finishes late; per-session order and prompts.
- **A node idle at a REPL prompt** serves a peer's lookup while its own command
  awaits a reply.

## Verification

For every PR, the checks in `.github/workflows/ci.yml`: formatting, Clippy
with `-D warnings`, the wasm check of `meerkat-lib` (and
`cargo check -p meerkat-wasm --target wasm32-unknown-unknown`), all workspace
tests with the `multiple_message` exclusion, and CLI `--help`; then
`cargo build -p meerkat` and `python3 scripts/test_mkn.py`. Check #244 and
#313 before attributing a flaky failure to the change.

For PRs 4 and 5, also the interleaving tests above, the CLI test
`interactive_server_serves_peers_while_a_line_is_incomplete`, and #320's
contention reproduction (two clients transferring in opposite directions),
which should then wait instead of giving up on a wait-die wait. #320's message
losses under load may have a separate cause.

## Out of scope

- #336: RPC deadlines based on arrival time.
- Slice W: porting the browser adapter to the handle.
- #306: dynamic dependency sets during propagation.
- #20 parts 1b and 2.
