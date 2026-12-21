# Implementation plan: suspendable execution (#213)

Status: complete. PR 1 (#346), PR 2 (#347), PR 3 (#350), PR 4a (#352),
PR 4b (#361), PR 4c (#364) and PR 5 (#369) are merged. Originally drafted
2026-12-06 after #28 completed with slice F (#335).

The design is [Suspendable execution](../design/suspendable-execution.md),
step 4. This plan records the target architecture, the order of work as seven
pull requests (PRs 1–3, PRs 4a–4c, and PR 5), the rules that keep suspended
work safe, and the evidence each step needs. The step-3 scaffolding it removes
is listed in the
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
an older transaction waits under contention instead of giving up. Waiting is
not yet bounded: a steady stream of younger readers can keep an older writer
waiting, and fairness that bounds it is #345.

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
  commit. A public explicit-cancellation API and REPL Ctrl-C interruption are
  deferred to #344.
- Responsiveness is promised while executions await network replies or locks.
  Long CPU-only evaluation still occupies the single thread; preemption or an
  interpreter yield budget is not part of #213.
- Preserve existing per-peer update admission limits. Defer new general
  resource, admission and isolation limits on suspended executions to the
  eventual Meerkat Distributed Virtual Machine (DVM; #343, as with the
  authorization boundary in [code-updates.md](../design/code-updates.md)). Task
  accounting and cleanup are required now; a new quota system is not. Do not
  gate callbacks, replies, commits or aborts behind a global execution limit
  that their waiting callers could exhaust.
- Code updates wait on contention like actions, with their admission slot and
  keepalives retained while they wait. Post-install failures remain distinct
  from failures that can abort an unapplied update.
- Browser UI events submit stateless `Command::Action`s that run concurrently
  per event, so a slow server action does not freeze unrelated controls while
  wait-die serializes conflicting state. Sessionful commands (`Statements`,
  `Input`, `Watch`, `Declaration`, `Imports`) serialize per session FIFO.
- Each transaction has one sequential execution chain, including nested remote
  calls and callbacks. Independent commands, including concurrent browser
  actions, start distinct transactions; parallel branches sharing a `TxnId` are
  outside #213. Audit the supported entry points and test this invariant before
  enabling read-backs; do not infer it just from the transaction table.
- Cyclic commits (#302) use immediate acknowledgement on already-`Committing`
  transactions (Option A): when `Commit` arrives for a transaction already in
  `Committing` (or already completed/absent), reply
  `CommitResponse { success: true }` immediately without re-forwarding; never
  commit or early-ack an `Active` entry with `active_execs > 0`. An idle
  `Active` participant (`active_execs == 0`) starts its normal commit. This is
  required in PR 4c because
  PR 5's read-backs (`A -> B -> A`) create 2-node participant cycles.
- A `Commit` for an `Aborted` transaction is refused with
  `CommitResponse { success: false }`, and an `Aborted` entry is kept until its
  abort forwarding finishes and no execution of it remains (`active_execs ==
  0`), so a commit racing an abort is reported rather than acknowledged. An absent transaction still answers success, as today: a
  diamond (`A -> B -> D`, `A -> C -> D`) delivers a second `Commit` to `D` after
  `D` has committed and removed its entry. Absent therefore cannot distinguish
  "already committed" from "aborted and removed" or "lost in a restart";
  retaining short-lived outcome records so that only a known commit answers
  success belongs with commit retry in #191.
- Writer-starvation fairness under wait-die (rejecting younger readers when an
  older exclusive waiter is queued) is deferred to #345 so PR 5 stays focused
  and read-heavy retry/backoff tradeoffs can be tuned separately.
- Move `meerkat-wasm` directly onto `Runtime` in PR 4c so no temporary
  `serve_network_events`/`dispatch_network_events` adapter is carried; leave
  push-based DOM rendering and richer handler binding to slice W after #213.

## Target architecture

**`impl Manager` is synchronous.** It holds node state, the transaction table,
locks and their waiters, reply routing (`pending_replies`), active served
requests, update admissions and the codec. Session queues, watches and output
remain with the driver. Once PR 4c moves `meerkat-wasm` onto `Runtime` (with
direct test and CLI callers already behind the PR 4a fixture), there are no
`async fn`s under `runtime/manager/`, and no suspended execution retains a
manager borrow.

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

**The evaluator has two sources** (`EvalSource` in `interpreter/evaluator.rs`):

- `Snapshot { &Manager, policy }` for synchronous evaluation (PR 2). It
  borrows the Manager immutably, so it cannot await a lookup or take a lock.
  Under `Snapshot::Inputs`, propagation reads only its selected paired inputs;
  a missing input is `InputNotReady`. Under `Snapshot::Local`, watches read
  currently stored local values without locks and refuse remote services
  (#317). Both run through one `eval_now`, which polls the future once with
  `now_or_never`. An unexpected `Pending` is an invariant violation, not an
  ordinary missing-input result. Every evaluator helper carries the policy.
- `Txn { &mut ManagerHandle, TxnId }` for actions, replacing today's
  `Live { &mut Manager, Option<&mut Transaction> }`. Compute-on-read becomes a
  synchronous `begin_read` returning `Read::{Done, Compute(code),
  Remote(ReplyWait), Wait(grant)}`. The evaluation of a computed def, and every
  await, happen outside any borrow.

**One transaction table**, `Manager.txns: HashMap<TxnId, TxnEntry>`, with
`state: Active | Committing | Aborted`. `Active` includes both executing work
and an idle participant holding its writes and locks for the decision;
`active_execs` distinguishes them. Executions hold only a `TxnId` and
re-check the entry through `txn_mut(tid)` after every await. It replaces
`pending_txns`, `RunningTransactions`, `Registration`, `RunningTransaction` and
the rest of `running.rs`. The entry retains the transaction's shared writes,
locks, read history and participants, plus `active_execs` (so a failed nested
request or callback does not discard an outer execution's locks/entry), its
cleanup ownership and its abort notification. Changing `state` alone does not
wake a suspended task. A nested `LockRequest`, a `Commit` and an `Abort` find
that entry; PR 5 also enables read-backs. Computation frames have explicit
execution ownership: each execution accumulates its own def read receipts on
`EvalContext::Txn` (so concurrent or nested executions of the same `TxnId`
cannot record reads into or pop another execution's frame), while `TxnEntry`
tracks a keyed set of in-progress defs, removed on every exit. This set is
valid under the single-chain invariant: re-entering an unfinished def from a
nested dependency is a cycle, not an independent overlapping computation.
Different transactions have separate sets. Audit interpreter calls, network
request dispatch and embedding entry points before PR 5 relies on this rule.
Do not add general same-transaction parallelism or make a recursive read wait
for its own unfinished computation. If an existing supported entry point can
fork independent branches under one ID, resolve that mismatch before enabling
read-backs; a keyed set alone would then be insufficient.

**The runtime loop** owns the handle and the inbox, which moves out of
`Manager`. On native targets, `Runtime` splits its `LocalSet` from its inner
driver state (`Runtime { local_set, state }`, `#[cfg(not(target_arch = "wasm32"))]`)
so `local_set.run_until(...)` borrow-checks cleanly and `bootstrap` preserves
spawned peer tasks across calls; the browser uses
`wasm_bindgen_futures::spawn_local`. The loop selects only on the drop-safe
`inbox.recv()` and `sleep_until(maintenance_due)`, runs synchronous handlers
inside `with`, and spawns work that may wait: local commands, and network
requests that run actions, reads, lock groups, updates, or forward commits and
aborts. The runtime owns task completion accounting on both platforms, even
when a caller drops its result receiver.

**Reused from #28:** `send_request` and `ReplyWait` already split an RPC into
register-and-send and an await that needs no `Manager`; `release_locks` is
already the single point where locks are released; the inbox, `Event`, the
message classifier in `dispatch_event`, the persistent per-request mailboxes
(#307), `maintenance_due` and `owes_peers` all survive.

## Order of work

Seven pull requests: PRs 1–3, preparatory PRs 4a and 4b, core suspension PR 4c,
and PR 5. PR 1, PR 3 and PR 4a preserve behaviour; PR 2 deliberately fixes
reactive reads (following PR 1's synchronous sends) and PR 4b fixes latent
update/admission hazards ahead of suspension. PR 3 changes transaction access
throughout the interpreter; coordinate those edits with PR 2 rather than
assuming independent changes. PR 4a and PR 4b peel mechanical test/harness
migration and independent update/admission fixes out of the core suspension
PR with zero throwaway scaffolding. PR 4c needs PRs 1–3, 4a and 4b; PR 5 needs
PR 4c. Each PR deletes what it replaces, updates this plan and the design page,
and marks #213's checklist items complete only with merged code and its
evidence.

Landing the handle refactor before spawning (splitting PR 4c itself in two) was
considered and still rejected. It would need a temporary
`Access { Held(&mut Manager), Shared(&mut ManagerHandle) }` type, written and
then deleted, because the step-3 pump must hold the `Manager` across its
awaits. Instead, PRs 4a and 4b clear out the independent churn beforehand so
PR 4c introduces the handle and spawning together in a focused diff, organised
as commits a reviewer can follow one at a time.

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

Evidence: CI (including its `wasm32-unknown-unknown` check of `meerkat-lib`)
plus the separate required `cargo check -p meerkat-wasm --target
wasm32-unknown-unknown` check from Verification, with tests unchanged.

### PR 2: synchronous reactive path

Fixes a latent bug; otherwise no behaviour change.

- `propagate`, `recompute_def`, `advance_batch`/`advance_def`,
  `handle_update`, `deliver`, `first_values`, `install_graphs`,
  `complete_code_updates` and watch evaluation become synchronous, evaluating
  through `Snapshot` and `eval_now`.
- The bugs:
  - `lookup_name` (`interpreter/evaluator.rs`), which serves field access and
    the table reads of `fold` and `map`, ignores the batch's `inputs` and falls
    through to `Manager::lookup`. A recomputation during propagation can
    therefore send a remote lookup. Snapshot reads answer from `inputs` or
    return `InputNotReady`.
  - `Expr::Fold` in `runtime/graphs/effects.rs` visits `operation` and
    `identity` without calling `self.apply` on `operation` (for both 2-arg and
    curried 1-arg reducers). Once `eval_fold` and `call_closure` enforce
    `Snapshot` mode, a `fold` whose operation reads a service member will fail
    with `InputNotReady` unless `effects.rs` applies `operation` to record its
    reads in `graphs.inputs`.
- `Manager::watching` goes: a watch's read of a remote service fails in
  `Snapshot` mode, before any RPC.

Evidence: fix `Expr::Fold` in `effects.rs` and confirm that the dependency
graph's inputs cover reads made through closures, `fold` and `map`. Cover
record/tuple elements, fold operations (including reducers that read local or
remote service members, both 2-arg and curried) and identities, map
predicates/bodies, and both closure-call paths: these helpers currently can
bypass `inputs`. A def recomputed during propagation must use the selected
pairs, produce the correct value and clock, and send no lookup RPC or acquire a
transaction lock. Watches remain nonblocking local observations. Do not expand
this into #306's dynamic dependency work.

### PR 3: one transaction table

No behaviour change.

- `Manager.txns` and `TxnEntry`; transaction access by `TxnId`.
  `execute_transaction` and `execute_action_participant` stop taking their
  transaction out of the table while they run (`checkout_transaction` goes), so
  a nested `LockRequest` adds to the entry directly, and `Commit` and `Abort`
  find a running participant.
- Delete `running.rs`'s reservation hand-back: `State`'s `locked`,
  `service_locked` and `participants`, `collect_reservations` and `park_locks`.
  The doomed and aborting marks become `TxnEntry.state`, and active-execution
  counting moves to `TxnEntry.active_execs` so a failed nested `LockRequest`
  rolls back only its own newly acquired locks and preserves outer reservations
  without discarding the entry. A marker for an executing transaction keeps the
  read-back rejection working through PR 4c. Preserve existing dispatch policy
  in this preparatory PR; making a transaction reachable does not yet authorize
  concurrent commits or read-backs.
- Keep cancellation-safe execution counting: a small scope guard decrements
  the entry's counter when a future is dropped, without borrowing `Manager`
  or releasing locks. A nested lock request rolls back only its own
  acquisitions, keeping locks a completed callback reused. A code update under
  the ID of a transaction executing here is refused: no current message flow
  sends one, and it would install values read from uncommitted writes. Refuse
  new reads, actions and code updates once the entry is committing or
  aborted. Refuse lock requests once it is aborted, or committing with no
  execution left (a participant's commit decided elsewhere), or once the
  owner freezes its commit recipients. While an update forwards its code, the
  owner of the updated service locks the inputs of the
  def it replaces again, under the update's ID, at the committing originator.
  Close lock admission before copying those recipients, without yielding; an
  execution guard held during commit acknowledgements does not keep it open.
  PR #350 also pulls forward the lock-release routing below.

Evidence: `registration_lifecycle`,
`failed_nested_lock_request_preserves_outer_reservations`,
`nested_wait_allows_later_network_lock_request` and
`abort_ack_precedes_cleanup_while_child_is_parked`, rewritten against the table
with the same outcomes.

### PR 4a: persistent test fixture and `--test-locks` migration

No behaviour change; pure test and harness refactoring so PR 4c changes only
the fixture's internals rather than ~150 test call sites and `meerkat/src/main.rs`.
Land it after PR 3, whose transaction-access changes touch the same call sites.

- Introduce a shared test fixture (e.g. `TestNode` / `TestRuntime`) backed by
  today's owned `Manager`, and migrate the direct async `Manager` call sites
  across the library and integration tests (`manager/mod.rs`,
  `read_back_tests.rs`, `txn_reactivity_test.rs`, `update_integration_test.rs`,
  `commit_failure_test.rs`, `participant_commit_order_test.rs`,
  `parked_replay_test.rs`, `originator_wait_test.rs`).
- **Closure-only manager access from day 1:** expose
  `fixture.with(|m: &mut Manager| ...)` plus async operation methods
  (`execute_action`, `execute_statement`, `create_service`, `lookup`, etc.)
  rather than returning `&mut Manager`. Over today's owned `Manager`, `with` is
  `f(&mut self.manager)`; in PR 4c the fixture internals switch to
  `self.handle.with(f)` and `Runtime`, and most call sites stay as they are.
- The fixture is `runtime::testing::TestNode`, compiled for the crate's own
  tests and under a `test-support` feature that a self dev-dependency enables
  for the integration tests. Wrappers are added only as migrated tests need
  them, and none for task 09's parking internals, which PR 5 deletes.
- Tests that poll an operation's future and drop it to check cleanup stay on a
  bare `Manager`: after PR 4c, dropping a command's result does not cancel the
  work, so through the fixture they would silently test something else.
- PR 4c's fixture must drive the runtime while an operation is awaited, keep
  tasks an operation leaves suspended alive across calls, tear them down when
  the node is dropped, and keep inbox injection deterministic for tests that
  need a delivery enqueued before a reply. Tests race `TestNode::serve`
  against other work in `select!` and drop it, so dropping it must be safe:
  it stops driving the runtime without destroying suspended tasks, which the
  fixture keeps until they resume or it cleans them up.
- Migrate `--test-locks` (`run_lock_test_client` in `meerkat/src/main.rs`) off
  direct `Manager::send_and_await_reply` onto a thin `NetworkActor` harness or
  the shared fixture.

Evidence: CI and `python3 scripts/test_mkn.py` (including the lock-group
integration suite), with test assertions unchanged.

### PR 4b: update/create_service concurrency fixes and keyed admissions

Fixes latent update and admission bugs ahead of suspension; zero throwaway
scaffolding.

- **Concurrent `update.rs` and `create_service` safety.** Do not patch a copy
  of `unified_ast` before awaiting initializers and overwrite `unified_ast` and
  all services' `defs` on commit: two concurrent updates to disjoint services
  (or an update interleaved with `create_service`) would silently erase each
  other. Re-patch/merge into the current `manager.unified_ast()` and re-run
  `check_program` / `check_graphs` synchronously at commit time, and do not
  mutate `unified_ast` before `create_service`'s awaits.
- **Lock releases in `update.rs` (pulled forward to PR 3, #350).** Direct
  member/service lock resets are removed; releases go through `release_locks`
  when the update finishes forwarding, so parked requests are woken. Preserve
  this routing when changing update execution.
- **Keyed update admissions.** Replace `applying_updates: Vec<UpdateRequest>`
  and `completing_updates: Vec<Completing>` with an admission map keyed by
  `(peer, request_id)` (`Applying` or `Completing`), inserted on admission and
  retired once on completion or error. Request IDs are counters local to each
  process, so two peers can use the same ID. (PR 4c then wires the `Drop`
  cancellation guard for spawned update tasks into this map.)

Evidence: CI, `python3 scripts/test_mkn.py`, a regression for two peers using
the same update request ID, and unit/integration tests covering disjoint
`update.rs`/`create_service` AST preservation and lock-release routing. The
overwrite is likely reachable before PR 4c: the RPC pump serves an incoming
`UpdateServiceRequest` while another update awaits a remote reply. Reproduce it
that way if so, rather than only after suspension lands.

As built:

- An update checks its patch against the declarations installed before
  evaluating initializers, for early errors, then re-patches and re-checks
  against those installed when it commits, with no await in between, and
  installs that. It replaces the `defs` only of the services it declares, so
  a service initializing meanwhile keeps its own. `Transaction`'s staged `ast`
  goes.
- `create_service` computes its graphs from the installed declarations plus
  its own, and adds its own to `unified_ast` only on commit. A code update
  applied while it initializes cannot read the uncommitted service, and the
  failure path's removal and its debug assertion go. Once its participants
  have committed, it recomputes its graphs from the declarations installed
  then and, if an update changed them meanwhile, statically checks its own
  against them, publishing with no await in between. A failure discards the
  instance and restores any service it replaced: initialization only reads
  participants, so discarding it after their commit is as good as an abort.
  Nothing reached the replaced service while it was set aside, so it is
  restored with its graphs rebuilt, its remote inputs subscribed to afresh
  and its defs recomputed. The remote pairs initialization read seed each
  def's inputs for the graphs it is published with, keeping deliveries
  received meanwhile that they have not overtaken.
  What initialization read stays locked until then, but not what its
  closures would read when applied, nor the types it relies on.
- `admitted_updates: BTreeMap<(peer, request_id), Admission>` holds each
  admission as `Applying` or `Completing`. A peer repeating a request ID still
  pending is refused without touching the admission under it.
- Reproduced through the RPC pump:
  `update_applied_during_another_keeps_its_declarations` and
  `update_applied_during_service_creation_sees_only_installed_services` fail
  with their fixes reverted, as do
  `service_creation_is_refused_when_an_update_meanwhile_breaks_its_types`
  (an update during initialization or during the commit) and
  `service_created_during_an_update_follows_what_its_functions_read_now`,
  `service_created_during_an_update_keeps_the_remote_pairs_it_read` and
  `service_restored_after_a_failed_replacement_is_recomputed`.
  Also `updates_from_two_peers_under_one_request_id_are_admitted_apart` and
  `committed_update_reports_its_freed_locks_for_waking`.

### PR 4c: the handle and suspended execution

The behaviour change. With PRs 4a and 4b merged, this PR stays focused on the
core handle and spawning transition. Suggested commits: (a) `ManagerHandle`
and `Runtime { local_set, state }` owning the handle, inbox and `LocalSet`;
(b) the evaluator's `Txn` source and the read/remote-action operations;
(c) commit, abort and lock-group operations; (d) updates, imports and
`create_service` over the handle; (e) spawning, sessions/watches, `#302`
Option A, shutdown, `meerkat-wasm` on `Runtime`, fixture flip, deletions and
interleaving tests.

- **Sessions and browser concurrency.** Sessionful commands (`Statements`,
  `Input`, `Watch`, `Declaration`, `Imports`) serialize per session FIFO, with
  at most one active command per session; process its completion and restore
  its state before starting the next queued command, including on error. Keep
  the session's last committed `env` on `Session` (passing a clone into the
  running command and updating `Session.env` at statement boundaries) so watch
  checks triggered by mid-command deliveries never evaluate against an empty
  environment. Stateless `Command::Action`s (such as browser click handlers)
  run concurrently per event rather than serializing behind one tab-wide FIFO.
  Other sessions and the network proceed. Publish statement results and check
  watches at statement boundaries; do not postpone them until a multi-statement
  command finishes. `bootstrap` drives the loop until its command finishes,
  leaving any spawned peer tasks alive in `Runtime`'s `LocalSet`.
- **Dispatch** returns `Option<Work>`, one of `Lookup`, `Action`, `Lock`,
  `Update`, `ForwardCommit` or `ForwardAbort`, which the loop spawns through
  `exec::serve`. Replies, deliveries, source requests, already-`Committing` /
  unknown commits, and aborts of unknown or already-`Aborted` transactions are
  handled synchronously.
- **Transaction transitions (#302 Option A).** Define the full
  `TxnEntry.state` × message table in PR 4c before enabling concurrent commit
  handlers:
  - `Commit` for `Committing` or absent/already-committed returns
    `CommitResponse { success: true }` immediately without re-forwarding,
    breaking cycles (`A <-> B`, `A -> B -> C -> A`, diamonds). One such cycle
    exists before PR 4c: an update's forwarded code reaches back to its
    originator. The owner of the updated service locks the inputs of the def
    it replaces at the originator, so it commits the originator as a
    participant. Today the RPC pump defers that `Commit` until the forwarding
    returns, so both wait out the owner's reply timeout.
  - Lock requests for `Committing` are admitted only while its owner still
    forwards work under that ID. After forwarding returns, close lock admission
    and copy the participant list without yielding, before sending participant
    commits. Holding the owner's execution guard while awaiting acknowledgements
    does not admit more locks or participants (implemented in PR 3, #350).
  - `Commit` for `Aborted` returns `CommitResponse { success: false }` without
    forwarding. The entry stays `Aborted` until its `ForwardAbort` completes
    *and* `active_execs == 0`, then is removed. Both are needed: with no
    participants, forwarding finishes at once, and removing the entry while a
    local task is still unwinding from its wait would let that task find no
    entry rather than `Aborted`, and would turn a racing `Commit` into
    "absent", answered with success.
  - `Commit` for `Active` with `active_execs == 0` starts the normal participant
    commit: this is the first decision for a participant whose work finished
    and whose writes and locks remain held. Enter `Committing` and install
    validated local writes without yielding before forwarding the commit.
  - `Commit` for `Active` with `active_execs > 0` is rejected; never install
    a partial execution. An originator's own commit boundary must likewise
    establish that its execution work is finished before entering `Committing`.
  - `Abort` for `Active` marks `Aborted`, wakes RPC and lock waits, releases
    local locks synchronously, takes `participants` for runtime-owned
    `ForwardAbort`, and acknowledges immediately (breaking abort cycles and
    preserving `abort_ack_precedes_cleanup_while_child_is_parked`). `Abort` for
    `Aborted` or absent acknowledges immediately without duplicate forwarding.
  - `Abort` for `Committing` acknowledges receipt without changing the state,
    releasing locks, cancelling the commit owner or starting abort forwarding.
    The commit decision cannot be undone; its owner finishes the existing
    commit/cleanup path. This acknowledgement is not a promise of rollback,
    but the sender cannot tell: `AbortResponse` has no way to report a failed
    or refused abort (#54). Only lost messages or bugs send an abort to a
    committing participant, so the plan accepts this until #54 changes the
    wire format.
- **RPCs** await `ReplyWait::reply()` with the `Manager` released and with a
  transaction-abort notification able to wake the wait. Keep read-back rejection
  until PR 5 removes replay: rollback of an outer participant could otherwise
  erase a callback's writes, while replay skips the completed remote call that
  produced them.
- **Watches and held updates** are checked synchronously after each local
  commit, delivery and update install. Because `sessions`, `watches` and
  `output` live on `Runtime` while spawned tasks hold only `ManagerHandle`,
  spawned commits (statement commits, `ForwardCommit`, standalone remote
  actions, and code updates) send a driver notification event (e.g.
  `Event::StatementDone` / `Event::StateChanged`) so the loop publishes
  per-statement output, updates `Session.env`, and runs `check_watches` using
  the session's committed `env`. This keeps per-statement watch output and
  closes the gap in which deliveries handled inside the RPC pump triggered no
  watch check. A sessionful command awaits a driver acknowledgement of each
  statement-boundary notification before starting its next statement. The
  driver updates bindings, publishes output and checks watches before sending
  that acknowledgement, including after a failed statement. Merely enqueueing
  notifications lets a task execute `x = 1; x = 2` before either check runs,
  losing the first observation. This orders the command's own statements; it
  does not lock watches or promise a complete trace of concurrent transactions.
  A local update's first-value wait awaits a oneshot that
  `complete_code_updates` completes.
- **Admission cancellation cleanup.** Wire PR 4b's `(peer, request_id)`
  admissions into spawned update tasks with a `Drop` guard (run outside any
  `with` closure, per Rule 8) so normal completion and cancellation/failure
  retire each admission exactly once, even when no reply can be sent. This
  fixes #213's stale `applying_updates` slot without relying on a cancelled
  future to resume and pop bookkeeping. Dropping the result receiver alone
  leaves the admitted execution running.
- **Shutdown** refuses new commands and queued commands not yet started, and
  drives active executions and their completion events as well as peer work.
  Retain the existing policy of finishing started local commands before the
  bounded peer drain, while continuing to serve their required callbacks.
  Neither an empty inbox nor `owes_peers() == false` establishes that local
  tasks finished. At the peer-drain deadline, wake affected waits (including a
  `Committing` task's pending participant RPCs) with timeout errors; a waking
  `Committing` task finishes local propagation, releases its locks, sends its
  error reply if reachable, and exits cleanly before the network closes,
  leaving no detached tasks accessing a stopped runtime. Preserve the existing
  documented limitations for unresolved participants (#191), rather than
  silently inventing a commit-recovery protocol.
- **Deleted:** `serve_until` and the dispatcher's `serve` flag, the network
  part of `deferred_events`, `Manager::{inbox, receive_event, try_incoming,
  take_deferred_network, dispatch_events, serve_network_events,
  dispatch_network_events}`, and the `await_first_values` pump. Read-back
  rejection and its executing marker remain until PR 5.
- **Fixture flip and browser.** Switch PR 4a's test fixture internals from
  owned `Manager` to persistent `Runtime`/`ManagerHandle` without moving the
  manager into a temporary runtime (some work remains suspended until a later
  caller or event releases its lock). Move `meerkat-wasm/src/lib.rs` directly
  onto `Runtime` spawned on `wasm_bindgen_futures::spawn_local` (with clicks
  submitting concurrent `Command::Action`s and removing
  `#![allow(clippy::await_holding_refcell_ref)]` and the 20ms
  `try_borrow_mut` spin loops), avoiding any temporary dispatch adapter while
  leaving push-based DOM rendering and richer handler binding to slice W.
  Verify browser operation, not just compilation.
- Parking, replay and the originator retry still work in this PR, now without
  blocking the loop: their backoff releases the `Manager`. Freed keys are still
  recorded by `release_locks`; the loop, not a task or the dispatcher, calls
  `wake_freed` at its boundary, and each woken `ParkedRequest` is spawned as its
  own task in oldest-first order rather than run inline. PR 5 deletes this
  re-dispatch.

As built:

- `ManagerHandle` (`runtime/exec/handle.rs`) and the operations over it in
  `runtime/exec/`: `read.rs` (reads, compute-on-read, participant reads),
  `action.rs` (originator transactions and their retry, participant actions,
  composed actions), `commit.rs` (commit, abort and their forwarding),
  `lock.rs` (lock groups), `serve.rs` (`Work` and serving it, source fetches)
  and `service.rs` (service creation, imports, declarations, first-value
  waits). Each is `with`, await, `with` again, over synchronous `Manager`
  steps such as `begin_read`/`memoise`/`finish_lookup`,
  `send_remote_action`/`finish_remote_action`, `commit_stamp`/
  `install_writes`/`freeze_participants`, `lock_locally`, and
  `begin_creation`/`install_creation`/`add_def`/`check_creation`/
  `publish_creation`. `update::Transaction::{apply, poll}` take the handle; an
  update now installs and propagates locally before forwarding to remote
  owners, with no await between.
- The evaluator's live source is `Txn { handle, tid, frames }`. Each
  execution owns its computation frames, so `Transaction.computing` goes; a
  frame already on the stack is a cycle. `begin_read` returns
  `Read::{Done, Compute, Remote}`; `Wait` comes with PR 5's lock waits.
- A `ReplyWait`'s mailbox carries `Result<MeerkatMessage, EvalError>`, so the
  `Manager` can fail a wait it no longer serves: an abort fails the pending
  requests made for its transaction (reads, actions, lock requests), and the
  shutdown deadline (`stop_waiting`) and the network's closure fail them all.
  A wait that ends without a reply reports its transaction's abort, if that
  is why; a reply that came is decoded first, and only a success is refused
  under an aborted transaction, so a failure keeps its cause.
- `Manager::dispatch` returns `Option<Work>`: `Parked` (a lookup, action or
  lock request under a transaction, entered synchronously so an abort that
  arrives before its task runs finds it; it may still park), `Lookup` and
  `Action` outside a transaction, `Update` (admitted synchronously),
  `ForwardCommit` and `ForwardAbort`. `take_woken` starts the woken parked
  requests, oldest first, for the loop to spawn after each event.
- The transition table is `Manager::begin_participant_commit` and
  `Manager::abort_txn`. An originator's `check_commit` also refuses while
  another execution of its transaction runs, before anything is installed.
  A participant request still executing when its transaction is aborted
  answers with its error. An `Abort` of an `Aborted` entry forwards to the
  participants not yet told, so none is told twice and none is left out.
- Aborts flow down from the originator. A participant whose execution fails
  (`Manager::fail_txn`) marks its entry `Aborted` and releases its locks, but
  leaves its own participants to its originator's abort, which reaches them
  through that entry; the entry goes once they are told. Before, it aborted
  them itself, and along a cycle that abort reached a node above it and,
  under this PR's wake on abort, woke that node's wait for this very reply,
  replacing the failure's cause, such as a refused read-back, with
  "received an abort" on every node up the chain.
  `real_network_readback_cycles` covers this for five cycle shapes.
- A local update's first-value wait is an admission like a peer's, whose
  outcome goes to a oneshot (`UpdateReply::Local`), completed by
  `complete_code_updates` after each event or at its deadline. A peer's
  admitted update runs under an `Admitted` guard (`exec/serve.rs`) that,
  dropped unretired with its task, retires the admission and answers the peer.
- A task's `with` (through a forked handle) signals the loop
  (`ManagerHandle::changed`, a `Notify` beside its two waits), which then
  does what it does after every event: start woken parked requests, complete
  held updates, recompute its deadline and check watches. Without it, a lock
  released or a first-value deadline added by a task waiting on nothing the
  loop could see was noticed only when unrelated traffic arrived.
- A nested lock request that fails after its outer execution finished
  removes the `Aborted` entry it was the last execution of
  (`Manager::leave_txn`).
- A peer's update under a transaction is entered when admitted, like
  `Work::Parked`, so an abort arriving before its task runs stops it. One
  whose transaction is already committing or aborted is refused then: a
  commit could finish, and remove the entry, before the update ran.
- Smaller lifecycle edges, from review:
  - A woken waiter that ends without taking the lock it was woken for, such
    as one aborted before its task ran, passes the lock to the next waiter
    (`Manager::pass_on`).
  - Past the shutdown deadline, a request that would park is refused, and
    an update applied after the sweep is answered at once.
  - A held update past its deadline still takes the events already queued
    then, in one bounded pass, as the first-value pump did. Only that
    maintenance, and shutdown, time held updates out; handling another
    event, or holding another update, answers only those ready.
  - A second update under a transaction another update has joined is
    refused on arrival.
  - Imports do not count a service another session is still creating.
  - Registrations of waits dropped before their reply are reaped.
  - Operations on a forked handle are not safe to cancel midway: an
    embedder drives them to completion or spawns them, as the runtime does
    with commands.
- Rule 8's panics are fatal. A panic unwinding out of `with` poisons the
  shared `Manager`: every later `with`, through any handle, panics rather
  than reach a half-mutated state, even in a task that runs before the loop
  does. Each task also runs supervised, its panic kept for the loop, which
  raises it at its next event, so the node stops, and shutdown is not left
  counting the task. Embedders' tasks from `Runtime::spawn` are supervised
  alike.
- `Runtime` is `{ local_set, state }`. A sessionful command runs as a task
  with a copy of its session's bindings and clock and sends a `Boundary`
  after each statement; the loop records them, shows the output, checks
  watches and acknowledges. A `Watch` command is handled by the loop when its
  turn comes. Commands submitted during `bootstrap` run then; a stop waits for
  `run`. `Runtime::{with, fork, spawn, serve_until}` serve embedders and the
  fixture, `Runtime::manager` goes, and `Node::on_manager_startup` became
  `on_runtime_startup`, returning the runtime.
- `meerkat-wasm` runs on a `Runtime`. A click submits
  `Command::Action { statements: [do <handler>] }`, so the server runs the
  handler as a participant of the click's transaction, committed by a
  `Commit`, where it was a standalone remote action. Checked in headless
  Chrome against `meerkat/tests/s1.mkt` served over WebSocket: loading
  `client_button.mkt` renders `z = 2`, a click re-renders `z = 4`, and two
  simultaneous clicks run as concurrent actions and both apply (`z = 8`).
- Deleted: `Manager::{serve_until, send_and_await_reply,
  serve_network_events, dispatch_network_events, dispatch_events,
  dispatch_runtime_event, receive_event, try_incoming, take_deferred_network,
  serve_request, run_and_reply_or_park, wake_freed, doom_running_txn,
  await_first_values}`, the `serve` flag, `deferred_events`, `inbox`,
  `Transaction.computing` and `TxnEntry::{can_commit, can_abort}`; in the
  fixture, `attach_runtime` and `testing::inbox`; in the browser client, the
  `try_borrow_mut` spin loops and its `await_holding_refcell_ref` allowance.
- Evidence: `exec::tests` covers the abort of a suspended participant (a
  racing `Commit` refused, its locks released while its abort forwarding
  waits, that forwarding sent once), Option A on a participant (refused while
  executing, first commit of an idle one, repeated and diamond commits
  answered without forwarding, an abort during commit), the two-node update
  cycle completing well within the reply timeout, a dropped update task
  retiring its admission, actions and peer reads proceeding while an action
  waits, sessions ordered beside each other with watches using their
  session's bindings, and shutdown with a dropped result and with a
  participant still committing at the drain deadline. Each was checked to
  fail with the behaviour it covers removed, except the update cycle, which
  guards against the deadlock the pump's deferral caused.
  `driver::tests` and `manager::read_back_tests` keep each earlier test's
  checks; those of the pump were rewritten for what replaces it (for
  example `rpc_wait_blocks_no_command_or_commit_and_an_abort_is_acknowledged_at_once`,
  `outer_request_resumes_while_a_nested_request_still_waits`,
  `abort_forwarding_keeps_the_entry_aborted_until_acknowledged`). A
  sessionful command queued behind its session's running one when the stop
  arrives is rejected, as for one behind the stop.

### PR 5: lock waits replace parking, replay and wait retries

- Enable successful read-backs with replay removal in this PR. A read-back
  joins the suspended transaction's shared state, seeing its buffered writes
  and retaining its reads, clocks, locks and participant membership (relying on
  PR 4c's Option A cyclic-commit rule for the `A <-> B` participant cycle that a
  read-back creates). A failed callback into an already-active `TxnEntry`
  (`active_execs > 1`) returns its error without discarding the outer
  execution's locks or entry. Delete the read-back rejection arms,
  `read_back_error`, and their temporary executing marker once the callback and
  contention regressions pass.
- The `acquire_*` functions return `Acquire::{Held, Wait(WaitKey), Die}`, and
  `EvalError::WaitOn` goes.
- Waiters: `HashMap<WaitKey, Vec<Waiter { tid, want: Want, grant: oneshot }>>`,
  oldest first, where `Want` is a single lock: `Read(svc, var) | Write(svc,
  var, allow_new) | Service(svc)`. A waiter registers in the same `with` as its
  failed acquire, so no release can fall between them.
- **Wait-Die invariant on every lock grant:** Whenever *any* lock is granted on
  key `K` — whether a fresh `acquire_read_lock` (joining a `ReadLocked` key),
  `acquire_write_lock`, `acquire_service_lock`, or a grant inside
  `release_locks` — sweep `waiters[K]` and send `Die` to every conflicting
  waiter younger than the new holder. No transaction may remain queued behind
  an older holder.
- `release_locks` grants oldest first by re-running each waiter's single-lock
  `want`:
  - It records a granted lock in the waiter's `TxnEntry` before sending the
    grant, so an abort releases it even if the waiter never runs again, and
    skips closed receivers.
  - If re-running `want` (specifically `Service(S)`, which scans all members)
    now blocks on a *different* key `B`, move the waiter from `waiters[A]` to
    `waiters[B]` so releasing `B` wakes it, and continue processing `waiters[A]`
    in oldest-first order.
  - If an older waiter remains blocked on the same key, continue examining
    the remaining waiters in age order. Grant oldest first among requests that
    can currently acquire their lock; do not introduce a FIFO dependency on a
    queued request. In particular, a holder's now-grantable read-to-write
    upgrade must proceed even when an older writer is waiting for that holder
    to release. The older writer still waits only on a younger holder, as
    wait-die permits. Continue the `Die` checks against actual holders as well.
    Writer-starvation policy remains #345's work.
  - Abort, doom and shutdown remove a waiter and send it an error.
- Originators, participants and lock groups, including updates, wait with their
  locks held. The die retry is wait-die itself and stays, with its existing cap.
  `WaitParked` keepalives pull `(request_id, reply_to)` targets from the active
  served-request registry (not `Waiter`) and cover served requests waiting on
  local locks or downstream RPCs.
- **Deleted:** task 09's re-dispatch (`ParkedRequest`, `wait_queue`,
  `freed_awaiting_wake`, `park_request*`, `take_ready_waiters`,
  `purge_parked_txn`, `refuse_parked`, `run_and_reply_or_park`,
  `dispatch_parked`, `wake_freed`, `parked_keepalive_targets`); #209's replay
  (`composed_done`, `composed_seq`, `ComposedCall`, `Manager::fingerprint`, the
  replay branch in `remote_action`, and the rollback and position check in
  `execute_action_participant`); `WAIT_ON_RETRY_BACKOFF_MS` and the wait arm of
  `execute_transaction`'s retry; and `handle_lock_request`'s rollback of a
  partial acquisition.
- **Nested lock-request failure at peers.** A failed nested `LockRequest`
  still sends a transaction-wide `Abort` to the peers it added. At a peer that
  also holds another request's reservations or buffered work under the same
  ID, that abort discards them too (raised on #350). Replace it with a
  release scoped to the request, or fail the whole transaction.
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

As built:

- `Manager::lock(tid, Want)` takes one lock, recorded in `tid`'s entry, or
  registers a `Waiter` for it in the same step and returns
  `Blocked::Wait(grant)`. The acquisitions return `Acquire::{Held, Wait}`; a
  die stays `EvalError::WaitDieAbort`. Every step that takes locks
  (`begin_read`, `begin_write`, `check_buffered_writes`, `lock_locally`,
  `begin_creation`) returns `Result<_, Blocked>`, and runs inside
  `ManagerHandle::locking`, which awaits the grant and runs the step again,
  finding the granted lock held. Steps are written to be run again: a
  repeated read lock is kept, not re-taken, and `assign` and
  `append_table_row` buffer only after `begin_write` has the lock, so a
  value is never cloned for a retry.
- Waiters are kept per service, not per `WaitKey`, oldest first, and
  `WaitKey` goes. `Manager::wake(service)` settles that service's waiters
  in age order, after any release (`release_all_locks`, now the one place
  locks are released) and after any grant (`lock`): each acquisition runs
  again, and is granted or told to die, or waits on. Settling the whole
  service at once covers a `Service` want waiting on one member after
  another, and member waiters behind a new service lock, with one rule, so
  no waiter moves between queues. A waiter whose receiver is closed is
  dropped, and one whose transaction no longer takes locks
  (`TxnEntry::accepts_locks`) is refused. `pass_on` and the loop's
  `take_woken` go: the grant wakes the task itself.
- `lock` refuses a transaction that no longer takes locks, aborted or past
  closing its lock admission, before acquiring or waiting. Closing it
  (`freeze_participants`) fails the transaction's waiters, so a lock request
  waiting under a committing transaction is never granted a lock nothing
  would release. A service lock weighs wait-die against the oldest holder
  of any member, not the first one met.
- The three ways a transaction is aborted here, a failed participant
  (`fail_txn`), its originator's own abort (`begin_abort`) and a peer's
  (`abort_txn`), share `Manager::doom`, which fails its executions' reply
  and lock waits; `stop_waiting` fails them all, and past the shutdown
  deadline `lock` refuses to wait.
- Keepalives come from `Manager::served`, the requests being served,
  registered when dispatch starts their work and removed by
  `finish_serving` when answered, for transactional and standalone requests
  alike. `owes_peers` no longer counts waiting work: it is a task the runtime
  counts.
- Defs being computed on read are marked on the transaction's entry
  (`TxnEntry::compute`, released by a guard on every exit), as well as each
  execution keeping its own frames of reads. A read reaching a def being
  computed, here or through a read-back from another node, is a cycle,
  which a transaction's own write of a function value can make across
  nodes; checking only the execution's frames let it recurse between them.
- Shutdown bounds the commands it lets finish by `REPLY_TIMEOUT`, as it
  bounds the peer drain: a command can now wait indefinitely for a lock,
  such as one a participant holds whose originator never decides, so past
  that deadline its waits end with an error and later ones are refused.
  The originator's old bounded retry used to end such a wait.
- `execute_transaction` passes every failure, including one from its
  commit's lock step, through `finish_txn`, so a doomed attempt is never
  retried.
- `ParkedRequest` became `TxnRequest` and `Work::Parked` became
  `Work::Joined`, answered by `Manager::answer`.
- Read-backs are served: the dispatcher's rejection arms,
  `read_back_error`, `refused_request_error`, `is_txn_executing` and
  `TxnEntry::is_executing` go, leaving `start_request`'s refusal of
  committing or aborted transactions. Memoised defs are forgotten whenever
  a request joins the transaction (`enter_txn`), not only from idle, and
  again when a composed action returns (`finish_remote_action`): a
  read-back may follow, or be followed by, a write its caller made to what
  an earlier read-back computed a def from.
- `Manager::lock` refuses an aborted transaction before acquiring or
  waiting, so a waiter granted its lock and aborted before it runs again
  fails rather than registering a wait its abort can no longer end.
- A participant request that fails (`ManagerHandle::finish_participant`,
  shared by reads, actions and lock requests) fails its transaction
  (`fail_txn`) only when it was the transaction's only execution here. One
  nested in another, such as a read-back or a lock request into a suspended
  execution, leaves the transaction to that execution, with the locks and
  participants it added: the failure reaches the transaction's originator
  through its reply, and the originator's abort releases them. This replaces
  the scoped rollback (`rollback_locks`, `adopt`, `TxnEntry::adopted`,
  `LockAcquisition`) and the transaction-wide abort a failed nested lock
  request sent the peers it added (raised on #350), and keeps the failure's
  own cause, rather than an abort, as the error on every node up the chain.
- Deleted as the plan lists, and also `WaitKey`, `describe_wait_key`,
  `all_locked_keys` and `release_locks`, and the update's rendering of a
  wait.
- Evidence: `manager::lock_tests` covers the lock-grant interleavings above
  (a release in the same step as the registrations granting the oldest and
  making younger waiters die, compatible readers granted together, an older
  reader making a younger waiting writer die, a `Service` waiter moving
  between member keys, the `T1 < T2 < T3` upgrade schedule, abort and
  shutdown ending waits, commits and aborts granting waiters), a waiting
  participant keeping its locks and writes and resuming without running
  again, and a lock request waiting with its locks held.
  `read_back_tests` serves the read-backs it rejected:
  `real_network_readback_cycles` (five cycle shapes, committed),
  `def_over_the_reader_is_served_as_a_read_back` (a read-back sees the
  reader's buffered write), `read_back_write_survives_a_later_lock_wait`
  (the callback's increment commits once), and
  `failed_read_back_keeps_its_cause_and_cleans_up`,
  `read_back_memo_is_forgotten_when_the_action_returns` and
  `repeated_read_back_sees_an_intervening_write`;
  `an_aborted_waiter_does_not_wait_again` covers the abort after a grant,
  `closing_lock_admission_ends_a_waiting_lock_request`,
  `an_originators_abort_ends_nested_waits` and
  `a_service_lock_dies_behind_any_older_member_holder` the review's other
  findings, `cross_node_def_cycle_is_reported` a cycle through a
  read-back, and `shutdown_ends_a_command_waiting_for_a_lock` the bounded
  command phase.
  `suspended_action_test.rs` replaces `parked_replay_test.rs`: composed
  actions before a lock wait run once, successive actions keep earlier
  writes, and an abort ends a waiting action and reaches its participants.
  `originator_wait_test.rs` has an older originator wait 600 ms, three times
  the old retry window, and commit. The update and service-creation paths
  wait too (`update_waits_for_a_lock_a_younger_transaction_holds`).
  #320's opposite-direction transfers pass.

## Rules for suspended work

These apply from PR 4c on, and reviewers should check each await against them.

1. The loop's select contains only drop-safe waits; handlers run after it.
2. The runtime owns each execution through completion and cleanup, independent
   of its result receiver. An abort wakes RPC and lock waits; rechecking a table
   only after an unrelated reply arrives is insufficient. A terminal outcome
   retires task, RPC, waiter and admission registrations exactly once. A task
   failure or cancellation must transfer cleanup to the runtime, not depend on
   that future continuing or on sending its normal reply. Since PR 3, dropping
   an execution only decrements `active_execs`: its entry, locks and
   participants stay in `txns`, and `owes_peers` stays true, until that
   cleanup runs.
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
6. Define the transaction-state/message transition table in PR 4c before
   enabling concurrent commit handlers: an idle `Active` participant starts
   commit, but one with outstanding executions must not be committed out from
   under its work; repeated commit/abort messages must not start duplicate
   forwarding or resurrect a finished
   execution. Resolve #302's cyclic participant graph in PR 4c with Option A:
   `Commit` on an already `Committing` (or absent) transaction replies
   `CommitResponse { success: true }` immediately without re-forwarding,
   accepting existing `#191` cross-branch commit-failure limitations. `Commit`
   on an `Aborted` transaction is refused, and an `Aborted` entry lives until
   its forwarding finishes and its last execution has unwound. `Abort` on
   `Committing` acknowledges receipt while leaving the commit owner and
   decision intact (the acknowledgement cannot say so until #54).
7. Preserve task 07's downward-commit ordering and locks for transactional reads
   through propagation/release. Reactive evaluation consumes compatible pairs
   without reacquiring locks; watches may observe intermediate stored values.
   Do not move propagation ahead of participant commits just to hide those
   intermediate values from debugging watches.
8. Never drop a handle-owning `Drop` guard inside a `with` closure: its drop
   calls `with` again, which double-borrows the `RefCell` and panics. Treat a
   panic inside a `with` closure as fatal to the node: unwinding releases the
   borrow but can leave the `Manager` half-mutated, so nothing may catch it and
   continue serving.

## Interleavings to test first

Write these tests before the code they cover, in PR 4b, PR 4c or PR 5:

- **Read-back served.** A is suspended waiting on B, and B calls back into A
  under the same transaction id. The callback sees A's buffered writes, memos
  are invalidated, clocks are recorded, and the resulting `A <-> B` cycle
  commits cleanly under PR 4c's Option A rule. PR 4c retains rejection; PR 5
  enables this test. Include an outer A calling B, B writing back into A, and A
  then waiting on a lock: the callback's write survives and the composed effect
  occurs exactly once. Also cover a failed callback preserving the outer
  execution's entry until the outer execution cleans up, plus nested def
  computation and per-execution frame cleanup. Establish the single-chain
  invariant at supported entry points: independent commands use distinct IDs;
  an acyclic nested callback succeeds; a same-chain def dependency cycle reports
  an error without waiting on itself; independent transactions computing the
  same def do not interfere.
- **Abort of a suspended participant.** Acknowledged at once; local locks
  release immediately; the task wakes with an error; cleanup and `ForwardAbort`
  happen exactly once; no reply is sent afterwards. With no participants to
  forward to, a `Commit` arriving while the woken task is still unwinding is
  refused (the entry is still `Aborted`), not answered as absent.
- **Commit while an execution for the same id is still running or suspended.**
  Assert the transition policy above, including duplicate messages, rejection
  of `Commit` on `Active` with outstanding executions, successful first commit
  of an idle `Active` participant, refusal of `Commit` on `Aborted`, `Abort`
  during `Committing` preserving installed writes and completing cleanup, a
  diamond whose second `Commit` reaches an already-committed participant, and #302's cyclic
  forwarding reproduction (`A <-> B` and 3-node cycles) succeeding under
  Option A; never install a partial active execution. Include the update
  cycle with two real nodes: B's `r.y` reads A's `s.x`, and A updates `r`.
  The update completes well within the reply timeout.
- **Lock grants.** A release and a registration in the same turn; three waiters
  woken oldest first; an older waiter granted a key sends `Die` to younger
  waiters queued behind it; a newly arriving older reader on a `ReadLocked` key
  sends `Die` to a younger queued writer; a `Service` waiter blocked on a
  second member key moves to that key's queue and wakes when it releases; a
  doomed waiter is removed from the queue. Include the upgrade schedule with
  ages `T1 < T2 < T3`: T2 and T3 hold reads, T1 queues for a write, T2 queues
  an upgrade, then T3 releases. T2 upgrades and completes; T1 then progresses.
  This must not deadlock behind the older queued writer.
- **Concurrent updates and service creation** (written in PR 4b). Two
  concurrent updates to disjoint services (and an update interleaved with
  `create_service`) preserve both services' `unified_ast` entries and `defs`,
  and release locks only via `release_locks` after commit.
- **Update admission** under interleaving, including two peers using the same
  request ID (written in PR 4b), and #213's cancellation regression: the peer's full quota is
  restored exactly once along with RPC/transaction cleanup. Separately drop
  only a command result and verify that execution still completes.
- **Watches and browser concurrency.** A delivery arriving while a session's
  command is suspended evaluates watches using the session's committed `env`
  (not empty); per-statement commits publish output and check watches at
  statement boundaries. Two immediately completing local statements setting
  `x = 1` then `x = 2` produce both watch observations before the final prompt,
  even when neither statement waits on a network request. Two concurrent
  `Command::Action` submissions proceed without head-of-line blocking each other.
- **Between local install and propagation**, across `commit_participants`,
  another task runs. Transactional readers respect the held locks; propagation
  still consumes compatible pairs without RPCs or lock acquisition. A watch
  runs without waiting for those locks and may show intermediate values.
- **Shutdown** with a command that finishes late (including a dropped result
  receiver and an outstanding completion event) and with a `Committing`
  transaction hitting the peer-drain deadline (finishing local propagation,
  releasing locks, and exiting before the network closes). Two sessionful
  submissions to one session preserve bindings, clock, output and prompt order;
  a different session proceeds.
- **A node idle at a REPL prompt** serves a peer's lookup while its own command
  awaits a reply.

## Verification

For every PR, run the checks in `.github/workflows/ci.yml`: formatting, Clippy
with `-D warnings`, the wasm check of `meerkat-lib`, all workspace tests,
and CLI `--help`; then
`cargo build -p meerkat` and `python3 scripts/test_mkn.py`.
Separately, run `cargo check -p meerkat-wasm --target wasm32-unknown-unknown`:
CI does not currently check that crate. Check #244 and #313 before attributing
a flaky failure to the change.

For PRs 4c and 5, also the interleaving tests above, the CLI test
`interactive_server_serves_peers_while_a_line_is_incomplete`, and #320's
contention reproduction (two clients transferring in opposite directions),
which should wait instead of giving up on a wait-die wait after PR 5. PR 4c
retains the old wait/retry behavior. #320's message losses under load may have
a separate cause.

## Out of scope

- #336: RPC deadlines based on arrival time.
- Slice W: push-based DOM rendering and richer handler binding in the browser
  frontend; PR 4c moves `meerkat-wasm` directly onto `Runtime` so no temporary
  dispatch adapter remains.
- #306: dynamic dependency sets during propagation.
- #343 (Meerkat DVM): general resource, admission and isolation limits on
  suspended executions. Existing per-peer update quotas and execution cleanup
  remain in scope.
- #344: public command-cancellation API and REPL Ctrl-C interruption.
- #345: wait-die writer-starvation fairness (rejecting younger readers behind
  an older queued writer).
- CPU preemption and interpreter yield budgets.
- #20 parts 1b and 2.
