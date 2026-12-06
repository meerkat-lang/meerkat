# Implementation plan: suspendable execution (#213)

Drafted 2026-12-06 for review, after #28 completed with slice F (#335). No
implementation changes are included.

The design is [Suspendable execution](../design/suspendable-execution.md),
step 4. This plan records the target architecture, the order of work as five
pull requests, the rules that keep suspended work safe, and the evidence each
step needs. The step-3 scaffolding it removes is listed in the
[event-loop plan's slice F audit](event-loop-plan.md#slice-f-audit-and-evidence).

## Why

A running action holds `&mut Manager` until it finishes. During a remote wait,
the node can serve only the callbacks allowed by its restricted RPC pump; it
cannot run other commands freely. #28 built one event loop with persistent
reply mailboxes and a single command entry point,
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

## Maintainer decisions

- Reactive propagation uses compatible value/clock pairs whose original values
  came from transactions that acquired locks. Propagation does not reacquire
  those locks or issue fresh transactional reads. This separation is fundamental
  to the semantics and their scalability; preserve the batch-selection rules.
- Watches are debugging observations of currently stored values. They never
  wait for transaction locks and may show intermediate state during commit.
  Their observations do not establish a new reactive consistency guarantee.
- Dropping a command's result receiver means the caller no longer wants the
  answer; it does not cancel execution. The runtime retains responsibility for
  completion and cleanup. A caller that times out may still have its command
  commit. A public explicit-cancellation API is outside this work.
- Responsiveness is promised while executions await network replies or locks.
  Long CPU-only evaluation still occupies the single thread; preemption or an
  interpreter yield budget is not part of #213.
- Preserve existing per-peer update admission limits. Defer new general limits
  on suspended executions. Task accounting and cleanup are required now;
  a new quota system is not. Do not gate callbacks, replies, commits or aborts
  behind a global execution limit that their waiting callers could exhaust.
- Code updates wait on contention like actions, with their admission slot and
  keepalives retained while they wait. Post-install failures remain distinct
  from failures that can abort an unapplied update.
- Full browser migration remains slice W after #213. A minimal ownership
  adaptation needed to keep the browser working is part of PR 4, below.

## Target architecture

**`impl Manager` is synchronous.** It holds node state, the transaction table,
locks and their waiters, reply routing (`pending_replies`), update admissions
and the codec. Session queues, watches and output remain with the driver.
Async execution lives outside `runtime/manager/`; any temporary adapter is
explicitly identified with its owner and removal point. The acceptance rule
is that no suspended execution retains a manager borrow.

**`ManagerHandle`** (new, `runtime/exec/handle.rs`) wraps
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

- `Snapshot { &mut Manager, inputs }` for synchronous evaluation. Propagation
  reads only its selected paired inputs; a missing input is `InputNotReady`.
  Watches read currently stored local values without locks. Make this read
  policy explicit, preserving the current rejection of remote watches (#317).
  Both run through one `eval_now`, which polls the future once with
  `now_or_never`. An unexpected `Pending` is an invariant violation, not an
  ordinary missing-input result. Carry the policy through every evaluator helper.
- `Txn { &mut ManagerHandle, TxnId }` for actions. Compute-on-read becomes a
  synchronous `begin_read` returning `Read::{Done, Compute(code),
  Remote(ReplyWait), Wait(grant)}`. The evaluation of a computed def, and every
  await, happen outside any borrow.

**One transaction table**, `Manager.txns: HashMap<TxnId, TxnEntry>`, with
`state: Active | Committing | Aborted`. Executions hold only a `TxnId` and
re-check the entry through `txn_mut(tid)` after every await. It replaces
`pending_txns`, `RunningTransactions`, `Registration`, `RunningTransaction` and
the rest of `running.rs`. The entry retains the transaction's shared writes,
locks, read history and participants, plus its cleanup ownership and abort
notification. Changing `state` alone does not wake a suspended task. A nested
`LockRequest`, a `Commit` and an `Abort` find that entry; PR 5 also enables
read-backs. Computation frames have explicit execution ownership: preserve
same-transaction cycle detection and read attribution without relying on an
unowned shared stack being popped in completion order.

**The runtime loop** owns the handle and the inbox, which moves out of
`Manager`. It selects only on the drop-safe `inbox.recv()` and
`sleep_until(maintenance_due)`, runs synchronous handlers inside `with`, and
spawns work that may wait: local commands, and network requests that run
actions, reads, lock groups, updates, or forward commits and aborts. Native
execution uses `spawn_local` in a driven `LocalSet`; the browser uses its local
executor. The runtime owns task completion accounting on both platforms, even
when a caller drops its result receiver.

**Reused from #28:** `send_request` and `ReplyWait` already split an RPC into
register-and-send and an await that needs no `Manager`; `release_locks` is
already the single point where locks are released; the inbox, `Event`, the
message classifier in `dispatch_event`, the persistent per-request mailboxes
(#307), `maintenance_due` and `owes_peers` all survive.

## Order of work

Five pull requests. PR 1 and PR 3 preserve behaviour; PR 2 deliberately fixes
reactive reads and follows PR 1's synchronous sends. PR 3 changes transaction
access throughout the interpreter; coordinate those edits with PR 2 rather
than assuming independent changes. PR 4 needs all three; PR 5 needs PR 4. Each PR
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
through closures, `fold` and `map`. Cover record/tuple elements, fold operations
and identities, map predicates/bodies, and both closure-call paths: these
helpers currently can bypass `inputs`. A def recomputed during propagation
must use the selected pairs, produce the correct value and clock, and send no
lookup RPC or acquire a transaction lock. Watches remain nonblocking local
observations. Do not expand this into #306's dynamic dependency work.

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
  an executing transaction keeps the read-back rejection working through PR 4.
  Preserve existing dispatch policy in this preparatory PR; making a transaction
  reachable does not yet authorize concurrent commits or read-backs.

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
  come back through an `Event::Done`. Each session has a FIFO and at most one
  active command. Process its completion and restore its state before starting
  the next queued command, including on error. Other sessions and the network
  proceed. Publish statement results and check watches at statement boundaries;
  do not postpone them until a multi-statement command finishes. `bootstrap`
  drives the loop until its command finishes.
- **Dispatch** returns `Option<Work>`, one of `Lookup`, `Action`, `Lock`,
  `Update`, `ForwardCommit` or `ForwardAbort`, which the loop spawns through
  `exec::serve`. Replies, deliveries, source requests and aborts of unknown
  transactions are handled synchronously.
- **RPCs** await `ReplyWait::reply()` with the `Manager` released and with a
  transaction-abort notification able to wake the wait. Keep read-back rejection
  until PR 5 removes replay: rollback of an outer participant could otherwise
  erase a callback's writes, while replay skips the completed remote call that
  produced them.
- **Watches and held updates** are checked synchronously after each local
  commit, delivery and update install. This keeps per-statement watch output,
  and also closes the gap in which deliveries handled inside the RPC pump
  triggered no watch check. A local update's first-value wait awaits a oneshot
  that `complete_code_updates` completes.
- **Admissions** are keyed by `(peer, request_id)` (`Applying` or `Completing`),
  inserted before spawning. Request IDs are counters local to each process,
  so two peers can use the same ID. Normal completion and cancellation/failure
  cleanup retire an admission exactly once, even when no reply can be sent.
  This fixes #213's stale `applying_updates` slot without relying on a cancelled
  future to resume and pop bookkeeping. Dropping the result receiver alone
  leaves the admitted execution running.
- **Shutdown** refuses new commands and queued commands not yet started, and
  drives active executions and their completion events as well as peer work.
  Retain the existing policy of finishing started local commands before the
  bounded peer drain, while continuing to serve their required callbacks.
  Neither an empty inbox nor `owes_peers() == false` establishes that local
  tasks finished. At the peer-drain deadline, wake affected waits with errors
  and account for their cleanup before closing the network; do not leave
  detached tasks accessing a supposedly stopped runtime. Preserve the existing
  documented limitations for unresolved participants (#191), rather than
  silently inventing a commit-recovery protocol.
- **Deleted:** `serve_until` and the dispatcher's `serve` flag, the network
  part of `deferred_events`, `Manager::{inbox, receive_event, try_incoming,
  take_deferred_network, dispatch_events}`, and the `await_first_values` pump.
  Read-back rejection and its executing marker remain until PR 5.
- **Tests and embedding.** Migrate direct async `Manager` callers to a shared
  fixture backed by a persistent runtime/handle. Do not move the manager into
  a temporary runtime and wait for all spawned work before moving it back:
  some work remains suspended until a later caller or event releases its lock.
  The browser likewise needs persistent ownership; adapt that ownership in
  PR 4 while leaving its frontend command/render integration to W. Any retained
  dispatch adapter drives the same dispatcher and returns without requiring
  all suspended work to finish. Give it an explicit removal point in W, rather
  than maintaining a second execution path. Verify browser operation, not just
  compilation, if the ownership bridge changes.
- Parking, replay and the originator retry still work in this PR, now without
  blocking the loop: their backoff releases the `Manager`.

### PR 5: lock waits replace parking, replay and wait retries

- Enable successful read-backs with replay removal in this PR. A read-back
  joins the suspended transaction's shared state, seeing its buffered writes
  and retaining its reads, clocks, locks and participant membership. Delete
  the read-back rejection arms, `read_back_error`, and their temporary executing
  marker once the callback and contention regressions pass.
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
- **Tests:** remove tests of deleted replay bookkeeping, but port behavioral
  coverage from `parked_replay_test.rs` and the tests listed on #213: composed
  effects happen exactly once, successive calls retain earlier writes, and
  failures clean up correctly. Rewrite the wait-queue tests as grant-order
  tests, and
  `test_wait_die_parked_request_resumes_after_release` as a test that the
  request resumes without re-running. In `originator_wait_test`, an older
  originator outlasts the old retry window.

**Simplification criterion.** Remove the RPC pump, replay, reservation
hand-back and wait retries without replacing them with a second compatibility
execution lifecycle. Measure the final diff during implementation; preserving
behavioral coverage matters more than a projected line-count reduction.

## Rules for suspended work

These apply from PR 4 on, and reviewers should check each await against them.

1. The loop's select contains only drop-safe waits; handlers run after it.
2. The runtime owns each execution through completion and cleanup, independent
   of its result receiver. An abort wakes RPC and lock waits; rechecking a table
   only after an unrelated reply arrives is insufficient. A terminal outcome
   retires task, RPC, waiter and admission registrations exactly once. A task
   failure or cancellation must transfer cleanup to the runtime, not depend on
   that future continuing or on sending its normal reply.
3. No ambient `Manager` state is pushed before an await and popped after it.
   Computation frames and cycle markers have explicit owners and are removed
   on every exit. In PR 5, callbacks retain task 12's actual-read clock semantics
   and cannot pop another execution's frame or lose its bookkeeping.
4. After every await, an execution re-checks its transaction through `txn_mut`
   before accessing shared state. Owned interpreter locals survive suspension;
   assumptions about transaction phase or locks must still be valid after an
   intervening abort or cleanup. No manager borrow survives an await.
5. Before commit, an abort prevents further mutation and has one cleanup owner.
   Once `begin_commit` succeeds, caller abandonment or cancellation cannot roll
   back installed writes; the runtime drives commit and its cleanup to an outcome.
   Existing commit-phase failure limitations remain #191's responsibility.
6. Define the transaction-state/message transition table in PR 4 before enabling
   concurrent commit handlers: an active execution must not be committed out
   from under its outstanding work; repeated commit/abort messages must not
   start duplicate forwarding or resurrect a finished execution. Include #302's
   cyclic participant graph and state what an acknowledgement of an already
   committing transaction guarantees. Early acknowledgement is a candidate,
   not a validated solution; downstream completion/failure semantics must agree
   with #191. If #302 remains deferred, record its observed outcome explicitly.
7. Preserve task 07's downward-commit ordering and locks for transactional reads
   through propagation/release. Reactive evaluation consumes compatible pairs
   without reacquiring locks; watches may observe intermediate stored values.
   Do not move propagation ahead of participant commits just to hide those
   intermediate values from debugging watches.

## Interleavings to test first

Write these tests before the code they cover, in PR 4 or PR 5:

- **Read-back served.** A is suspended waiting on B, and B calls back into A
  under the same transaction id. The callback sees A's buffered writes, memos
  are invalidated, and clocks are recorded. PR 4 retains rejection; PR 5 enables
  this test. Include an outer A calling B, B writing back into A, and A then
  waiting on a lock: the callback's write survives and the composed effect
  occurs exactly once. Also cover nested def computation and frame cleanup.
- **Abort of a suspended participant.** Acknowledged at once; the task wakes
  with an error; cleanup happens exactly once; no reply is sent afterwards.
- **Commit while an execution for the same id is still running or suspended.**
  Assert the transition policy above, including duplicate messages and #302's
  cyclic forwarding reproduction; never install a partial active execution.
- **Lock grants.** A release and a registration in the same turn; three waiters
  woken oldest first; a doomed waiter removed from the queue.
- **Update admission** under interleaving, including two peers using the same
  request ID, and #213's cancellation regression: the peer's full quota is
  restored exactly once along with RPC/transaction cleanup. Separately drop
  only a command result and verify that execution still completes.
- **Between local install and propagation**, across `commit_participants`,
  another task runs. Transactional readers respect the held locks; propagation
  still consumes compatible pairs without RPCs or lock acquisition. A watch
  runs without waiting for those locks and may show intermediate values.
- **Shutdown** with a command that finishes late, including a dropped result
  receiver and an outstanding completion event. Two submissions to one session
  preserve bindings, clock, output and prompt order; a different session proceeds.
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
which should wait instead of giving up on a wait-die wait after PR 5. PR 4
retains the old wait/retry behavior. #320's message losses under load may have
a separate cause.

## Out of scope

- #336: RPC deadlines based on arrival time.
- Slice W: full browser command/render migration; PR 4 makes only the ownership
  adaptation needed to keep the existing browser functional.
- #306: dynamic dependency sets during propagation.
- New general admission limits, a public command-cancellation API, and CPU
  preemption/yield budgets. Existing quotas and execution cleanup remain in scope.
- #20 parts 1b and 2.
