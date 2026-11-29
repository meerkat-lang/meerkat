# Implementation plan: one event loop (#28)

Status: proposed, 2026-11-28; revised after review 2026-11-29. Based on the
code at `90108cc` (main after PR #305), the
[suspendable-execution design](../design/suspendable-execution.md),
and the current discussions on [#28](https://github.com/meerkat-lang/meerkat/issues/28)
and [#213](https://github.com/meerkat-lang/meerkat/issues/213).
The tests and acceptance evidence below are planned work, not completed evidence.

## Outcome and scope

A node accepts input and network events through one runtime dispatcher.
An idle REPL continues serving subscriptions and code updates. A local
originator that encounters a lock wait discards its attempt, returns control
to the dispatcher, and restarts when the lock changes. Waiting no longer
fails because a retry budget ran out. Server, watch and REPL clients use the
same dispatch policy. Slice W later integrates the browser frontend; it is
not required to close #28.

This is step 3 of the design. An executing action still owns `&mut Manager`
across its remote calls. During those calls the existing limited set of
callbacks remains serviceable; arbitrary commands and actions wait. Full
execution interleaving, successful read-backs into running transactions,
`ManagerHandle`, `LocalSet` migration and removal of participant replay are
#213. Do not change the evaluator into a state machine for #28.

Task 12 is merged. #306's dynamic propagation is independent. PR #283 is
still open as of this plan; coordinate the CLI slice with its author and
rebase on its final behavior if it lands first. #28 does not require its
particular polling implementation.

## What the current code requires

| Area | Current implementation | Work for #28 |
| --- | --- | --- |
| Network input | `net/actor.rs`: the swarm already runs independently; `NetworkActor` exposes `event_rx` | Forward every event, replies included, into the one ordered runtime inbox. Keep the existing swarm and transports. |
| RPCs | `Manager::send_and_await_reply`: sends, registers a one-shot that a `WaitParked` consumes, pumps messages with `try_recv` and sleeps for 10 ms | Keep one registration per request until its terminal reply (#307); await inbox/reply/deadline readiness without polling. |
| Dispatch | `dispatch_events(serve)` plus server and watch matches in `meerkat/src/main.rs` | One message classifier and handler implementation, with explicit boundary and RPC-wait modes. |
| Originators | `execute_transaction`: action, cleanup, bounded retry and sleep | One-attempt execution plus an owned operation record that can return to the runtime scheduler. |
| Participants | `pending_txns`, `ParkedRequest`, `wait_queue`, `wake_freed` | Reuse the lock-release wake mechanism; retain participant rollback/replay and running-transaction guards. |
| Updates | `update::Transaction::apply/try_apply`: retries die outcomes during locking; local `WaitOn` becomes an error | Add pre-installation parking for locally originated updates; discard all attempt state on restart. Distinguish forwarded updates below. |
| First values | `completing_updates`, `complete_code_updates`, `await_first_values` | Event-driven completion and real deadlines; preserve post-commit failure reporting. |
| Input | `repl::run_repl` owns `Manager` and blocks in `readline` | A blocking input thread sends text/control events; runtime owns parsing, session state and execution. |
| Browser | `meerkat-wasm/src/lib.rs`: render polling and click tasks compete for a `RefCell` borrow | One runtime owner; clicks enqueue commands; render after relevant state changes. |
| Bootstrap | `Node::fetch_network_imports` consumes raw events before handing the network to `Manager` | Define a single receiver handoff and preserve buffered events and import responses. |

Paths in this table are under `meerkat-lib/src/` unless a crate is named.
`RunningTransaction` currently owns the checked-out transaction; its
registration in `manager/running.rs` tracks doom, abort and nested lock
reservations. A new table must not create a second mutable copy of that state.

## Decisions and invariants

### 1. Ownership and event intake

Use one library runtime driver that owns `Manager`, its inbox, operation
records and session state. Network events, local commands and timer events
enter a single channel. Frontends receive results and change notifications;
they do not execute against a shared `Manager` themselves. Use concrete enums
and existing channels, without adding an actor framework or generic scheduler.

The normal loop awaits an event and performs its handler in the loop body.
While that handler awaits an RPC, a narrow pump borrows the same inbox and
uses the same dispatch implementation. There is one receiver owner at a time.
Ineligible events move to an ordered deferred queue, consumed only at a
request boundary. Never feed that queue back into the RPC pump and repeatedly
defer the same event. Once eligible, deferred events cannot be starved by a
continuing stream of new input.

The RPC wait may select over drop-safe receives and a timer. Execute handlers
after selection, never as losing select branches. Do not cancel an action,
update or cleanup future to make the loop responsive. This does not promise
preemption during long synchronous evaluation; that remains outside #28.

Network setup and imports must have an explicit receiver handoff. Either keep
the raw receiver through import resolution, then attach the runtime before
service initialization, or migrate import requests to the same reply router.
Prefer the handoff for the first slice. Transfer already buffered events
exactly once. Unregistered bootstrap responses must not be silently dropped
by a router intended for Manager RPCs. The standalone network test API may
remain available, but cannot compete with an attached runtime for its inbox.

### 2. Reply routing and liveness

Replies arrive through the same ordered inbox as every other event, and the
dispatcher routes them by request id to the waiter's registration, as
`pending_replies` does today. Do not add a separate reply path beside the
network ingress in #28. In step 3 a reply cannot queue behind the action
waiting for it, because that action's RPC pump is what drains the inbox, and
a nested pump routes an outer request's reply the same way. One inbox keeps
enqueue order between a reply and the deliveries and callbacks received
before it, which task 12's delivery-during-computation and
delivery-during-initialization tests rely on; two delivery paths would need
a drain rule to restore it. Revisit a separate registry in #213 only if
suspended tasks need replies while the loop is busy.

This preserves the order observed at ingress, not send order across separate
network streams. Tests must establish the intended receipt order explicitly,
using injected inbox events or acknowledgements/barriers at the receiver.
Task 12's two delivery tests sent their `Update` and reply as separate
network messages; #308 makes them inject the delivery first. Slice A relies
on them only after that lands.

Use one persistent per-request mailbox for `WaitParked` and the terminal
response; the terminal response completes and removes the registration.
Today a `WaitParked` consumes the one-shot, and the waiter re-registers only
when its own loop runs again. If one dispatch pass drains both the keepalive
and final reply, the final reply is dropped even without a nested RPC (#307;
confirmed with a deterministic dispatcher probe). A nested RPC extends the
same vulnerable interval. Fix that first, on its own, with tests for both
one-pass delivery and a back-to-back keepalive/final reply during a nested wait.

Late replies, duplicate replies, send failure, timeout and normal completion
must leave no registration. A guard can unregister a dropped waiter, but is
not permission to drop an executing transaction without its cleanup.
Keepalives update that request's liveness using arrival time, including while
its caller is inside a nested callback. Unrelated traffic cannot extend an
RPC deadline. Preserve existing wire messages and timeout values.

### 3. Dispatch during remote waits

| Event | At a request boundary | While awaiting an RPC |
| --- | --- | --- |
| Registered response / `WaitParked` | Route to the request's mailbox | Route to the request's mailbox |
| `Update`, `RequestUpdates` | Serve | Serve |
| `ServiceCodeRequest` | Serve | Serve |
| `UpdateServiceRequest` | Attempt inline; on actual `WaitOn`, clean up and park only an originator-owned update (no supplied transaction ID). An inherited-ID update retains its contention error | Same attempt policy; schedule a parked originator-owned update at a boundary. Never wait in place or defer merely because an update acquires locks |
| `LockRequest` | Serve or park | Preserve nested-lock handling; reject doomed/aborting transactions |
| Lookup/action targeting a running transaction | Reject if still running | Reject promptly with the existing read-back error |
| `Abort` targeting a running transaction | Doom and acknowledge | Doom and acknowledge immediately; owner performs cleanup |
| Other lookup/action/commit/abort | Serve | Defer |
| New user command | Start when its session is ready | Defer |
| Maintenance deadline / keepalive | Process | Process only maintenance that does not start an execution or recursive commit/abort |

Do not dispatch ordinary commits/aborts inside an RPC wait to fix a timeout:
their forwarding can introduce the nested-wait deadlock described in the
design. Preserve #300's exceptions and reservation hand-back until #213.
Waking a parked operation schedules it at a safe boundary; it does not start
an arbitrary action recursively inside a callback.

### 4. Originator lifecycle

Separate a single transaction attempt from the driver that retries it. The
owned operation record contains the action/statement, starting environment,
service, original age, current attempt ID, die-retry count, session identity
and result destination. A local command ID stays stable across attempts;
transaction IDs retain the existing `TxnId::retry` semantics.

The runtime indexes active/parked originator operations and current attempt
IDs. During execution, the attempt is checked out into the existing
`RunningTransaction`; the operation's table entry records that it is running.
After a lock wait, the attempt is discarded and only its restart description
remains. This refines the design's phrase "transactions live in a table while
they run": #28 needs owned scheduling records, not simultaneous mutable
access to an executing transaction. #213 moves transaction access behind its
handle. Keep the current running registry and nested reservation hand-back.

On `WaitOn` before the commit decision:

1. Finish the doom check, abort participants, release local locks, and discard
   writes, read snapshots, computed-def memo, observed history and tentative
   bindings. Await the established cleanup path; do not invent stronger abort
   delivery guarantees than the current protocol provides.
2. Prepare a fresh attempt ID with the same timestamp. Keep the user's
   original environment/session clock; failed work must not advance either.
3. Recheck the local contended key and register its waiter with no await
   between those operations. If the contention has gone, enqueue a restart
   immediately. Otherwise return to the outer runtime loop.
4. On a release, enqueue eligible waiters oldest first. Recheck on restart;
   a wake notification is not a lock grant. Deduplicate ready notifications.

Reuse `wait_queue`/`freed_awaiting_wake` through a waiter variant referring to
the owned originator operation. Do not clone the action into both tables.
Service-level and member-level locks both need this path. Reuse normal lock
compatibility checks; do not approximate a read conflict as "any lock exists".

Wait restarts do not consume a die-retry budget. `TxnId::iteration` still
increments, so the budget must be a separate count of die outcomes, not an
iteration comparison. Preserve bounded die retries and their backoff; their
delay should be a scheduled retry so an idle runtime can serve other events.
Keep `describe_wait_key` for diagnostics. A remote `WaitParked` is a live RPC
wait, not a local key to insert in this node's lock queue.

Publish `ExecuteEffect`, REPL bindings and session clocks only after successful
commit, once. Commands from the same session execute in order even if an
earlier command parks; independent network work can progress. A multi-statement
REPL input or `@test` keeps a statement index and resumes at the next statement
after the current one commits. Do not rerun earlier committed statements or
move all statements into one transaction. This small command continuation
does not change the interpreter's execution model.

Async library entry points may drive the same runtime until their submitted
operation completes. They must unwind the attempt before dispatching unrelated
work; do not implement a second wait-in-place transaction loop. Bootstrap and
tests need this path too, not only the CLI.

### 5. Code updates and maintenance

Sequence slice D after unit E2 of the
[sequential code updates plan](sequential-code-updates-plan.md), which
rewrites update execution with ordered steps and staged vars; D then adds
parking to E2's attempt, or E2 defines the restart seam D uses. Do not
restructure `update.rs` twice in parallel.

Locally originated updates use the same pre-commit scheduler. Expose a typed
attempt outcome before `apply` renders `WaitOn` as a user error. On restart,
rebuild the update transaction from its immutable update statements, clearing
its patched AST and initializer values as well as its lock transaction.
Revalidate against the then-current installed code. Keep all temporary views
owned by the operation, never ambient on `Manager`.

An incoming update with no supplied transaction ID can use this originator
path with a network result destination. A forwarded update with a supplied
ID belongs to the sender's transaction and may follow the sender's local
installation. Do not independently mint a retry ID or add participant update
replay for it. Preserve its current contention/error behavior in #28 and
document that limit; coordinated remote update execution belongs to #180/J
after #213. Any change to that policy requires a protocol design first.

After `begin_commit`/installation, neither an ordinary transaction nor an
update may abort and restart because a reply or first value is late. Preserve
the error that says an update committed but its first values are unavailable.
Turn local `await_first_values` into a held completion, like remote
`completing_updates`, so it returns control to the runtime rather than pumping
another full dispatcher on a 10 ms loop.

Maintain one scheduling mechanism for keepalives, RPC deadlines, die-retry
delays and first-value deadlines, using native/browser timer adapters. Only
the timer source waits; it sends events without borrowing the manager. Ignore
obsolete timer generations. Recheck held first values after events that can
change them (deliveries, code/graph changes and relevant commits), and at
their deadline. Start with a conservative scan on these events; add an index
only if necessary. Do not scan on every input line or periodic poll.

Preserve `MAX_PENDING_UPDATES_PER_PEER`: admitted, parked, applying and
first-value-waiting updates count once each. Moving between phases must not
lose or double-count admission. Keepalives cover remote requests in every
held phase. Maintenance is also serviced during nested RPC waits.

### 6. Frontends and shutdown

Keep rustyline/history/prompt handling on a dedicated input thread. Send raw
input to the runtime so interning, parsing and execution have one owner. Return
parse-incomplete/prompt and output events to the frontend; use a terminal-safe
output path for asynchronous watch updates. A partial line must not stop the
server. Do not spawn an uninterruptible `readline` on the async worker pool and
then wait forever for that worker at shutdown.

In slice W, browser DOM callbacks enqueue existing action-closure commands and
the runtime emits render changes; remove the borrow-retry and render polling
loops. Keep existing supported handler semantics; richer handlers are #271.
Use the existing wasm spawn/timer facilities, with no new Tokio runtime in
the browser. A click can be accepted while an RPC is pending, but execution
of that command waits until a safe boundary under step 3's execution model.
Until W lands, retain compatibility with the existing browser adapter through
the shared library's entry points; closing #28 does not remove that adapter.

Define EOF and shutdown explicitly: EOF exits a client REPL; on an interactive
server it detaches input and leaves the server running. Ctrl-C at an idle
prompt clears partial input as today; server termination requests stop new
work and drain current protocol work rather than cancelling its future.
Parked originators have already discarded their attempts and can be removed
with one terminal result. Finish in-flight cleanup/commit paths before normal
shutdown; do not claim recovery from a forced process exit. Record a separate
decision if existing CLI signal conventions require different behavior.

## Risky interleavings to test first

With one inbox, reply ordering needs no spike. Write these cases as the first
regression tests of the slice that needs them, using the real TCP helpers
from `read_back_tests.rs` and scripted peers. A throwaway spike branch is
optional, for the shape of the one-attempt originator driver:

- A's remote operation on B triggers a lock callback to A; A services it and
  receives its reply while the outer handler retains `&mut Manager` (A).
- A keepalive immediately followed by the final response in one dispatch
  pass is never lost. Cover a nested wait separately: an outer request stays
  live while an inner callback waits, and its final response remains
  available. Late replies leave no state (#307, A).
- A queued ordinary commit remains deferred during the RPC, while an abort
  of the running transaction gets an immediate acknowledgement and cleanup
  (B).
- After an originator returns `WaitOn`, a holder releases during abort
  cleanup, before waiter insertion. The originator restarts rather than
  sleeping forever. Exercise both release-before-insertion and release-after
  (C).
- The existing task 12 delivery-during-computation and initialization tests
  still exercise their intended interleavings (A, B).

Use barriers/scripted peers to control ordering, not sleeps intended to win a
race. If a slice turns out to need sharing `Manager` across awaits, serving
all requests during RPCs, or replaying originator remote effects, stop and
revise the plan: those approaches cross the #213 boundary.

## Implementation slices

Each slice must compile on native and wasm and preserve existing behavior
except for its stated change. Rebase the source map after #283 or sequential
update work lands. Keep refactoring and behavioral changes reviewable.

| Slice | Change and principal files | Evidence required before merge |
| --- | --- | --- |
| A: awaited inbox | `manager::send_and_await_reply`, `dispatch_events`, `net/actor.rs` receive API, bootstrap handoff; #307's persistent mailbox first if not already landed | Callback, keepalive/final-response and registration-cleanup tests above; no polling; existing real TCP and import tests. Old frontend loops can still consume unhandled events. |
| B: runtime dispatch | Library runtime/inbox module; factor `dispatch_events` into one classifier; deferred queue and timer intake | Same messages handled in idle and RPC modes according to the table; deferred FIFO, no busy polling, held-update deadlines and keepalives during otherwise idle periods and nested waits. Preserve read-back/abort-cycle tests. |
| C: originator parking | `execute_transaction`, operation records, `wait_queue`/wake scheduling; adapt top-level statement/test drivers | The lost-wakeup cases above; older originator waits beyond the former budget and succeeds; remote effects from discarded attempts are aborted; die retries remain bounded independently; bindings/session clock advance only on successful commit. |
| D: update lifecycle (after sequential-update E2) | `update.rs`, `apply_service_update`, `await_first_values`, `completing_updates` | Local update lock/initializer waits discard all state before restart; no restart after installation; inherited-ID forwarding behavior retained; admission accounting, keepalives and first-value deadlines correct in all phases. |
| E: CLI frontends | `meerkat/src/main.rs`, `repl.rs`; client/watch/bootstrap adapters | Server with interactive input serves subscriptions, lock/action requests and code updates while a line is incomplete; watches update without Enter; session order survives a park; EOF/shutdown contract. |
| F: cleanup and completion | Remove obsolete production loops, except the browser adapter's loop and the library entry points it uses, which stay until W; adapt tests/docs, reconcile issue checklists | Full regression evidence below; removal audit; explicit accounting of retained #213 scaffolding and unrelated failures. |
| W: browser frontend | `meerkat-wasm/src/lib.rs` | Browser commands and rendering work without manager polling or borrow retries; the browser smoke evidence below. Follows B; not required to close #28. |

Order: #307 → A → B → C. D follows C and sequential-update E2; CLI slice E
follows C and can land before D, preserving existing update behavior until
D lands. F follows both D and E, so completion of #28 (and then #213) still
depends on E2, but CLI integration need not wait for it. W can follow any time
after B; it has separate evidence and does not gate #28. Frontend adapter
work can be prepared after B. If a helper extraction is too small to justify
a separate PR, include it with its first consumer. Do not
land an unused second dispatcher. A/B's compatibility entry points delegate
to the new implementation and are removed or retained as thin library
wrappers in F.

## Acceptance and completion evidence

In addition to each slice's tests, the final review must demonstrate:

1. A node idle at a REPL prompt receives deliveries, answers subscriptions,
   serves source and applies remote code updates. Include
   `--server --interactive`, a partial input line, and a remote action.
2. An older originator parks on a member lock and on a service lock; the
   loop handles the release, then restarts with the same age and fresh
   buffers. Repeat more waits than the former cap, then exercise die handling
   separately. No local wait terminates just because time or attempts passed.
3. A discarded attempt's local and remote writes do not publish; its def
   memo/history do not leak into the next attempt. Two statements in one
   input still commit separately, and an earlier statement is not repeated.
4. The wait-queue registration race is deterministic in both directions;
   duplicate wake events do not execute an operation twice. A ready waiter
   contending again re-parks without blocking the dispatcher.
5. RPC callback, running read-back rejection, doom/abort, lock-reservation
   ownership and participant replay tests retain their behavior. Add a nested
   wait with keepalives and a terminal reply arriving back to back.
6. An originator-owned update blocked before installation restarts cleanly,
   including an initializer that acquired remote locks. A failure after installation
   reports committed state and never reruns its effects. A missing first
   value times out even with no incoming traffic; a later delivery completes
   it without polling. Admission slots are released exactly once. Test an
   incoming update with no transaction ID and a forwarded update with an
   inherited ID separately: only the former parks on `WaitOn`; the latter
   preserves its contention error. Uncontended updates still execute inline
   during an RPC wait.
7. Native and wasm use the same runtime policy; the library builds for wasm.
   Slice W, not #28's final review, adds browser smoke evidence: loading via
   WebSocket, a pushed render update without polling, a click invoking an
   action, and a queued click while another RPC is pending.
8. Shutdown closes frontend/result channels and removes parked work without
   dropping an active transaction future. No owned background task survives
   an explicitly shut-down runtime in an embedding test.

Prefer existing suites: `originator_wait_test`, `parked_replay_test`,
`participant_commit_order_test`, `commit_failure_test`,
`update_integration_test`, `txn_reactivity_test`, manager `read_back_tests`,
CLI tests and `scripts/test_mkn.py`. Replace tests whose asserted behavior is
the removed wait cap with progress/cleanup assertions; preserve diagnostic
coverage. Task 10's explicitly unlanded park-inside-`do` test is not evidence
for #28 and should not be manufactured here.

Before the final merge, run the checks in `.github/workflows/ci.yml`:
formatting, warnings-as-errors Clippy, the wasm library check, all workspace
tests with the existing `multiple_message` exclusion, CLI `--help`, then
`cargo build -p meerkat` and `python3 scripts/test_mkn.py`. Also compile the
`meerkat-wasm` crate for wasm. Slice W records the browser smoke results: the
library check alone does not validate the frontend adapter. Use ephemeral ports in
new network tests. Check #244 before attributing a `cascade_lock_wait` failure
to the change. No need to run these suites for this documentation-only plan.

## Scope boundaries and checklist reconciliation

The [older #28 checklist](https://github.com/meerkat-lang/meerkat/issues/28#issuecomment-5902662536)
must be revised to match the newer design before implementation. These are
the replacement meanings; this plan does not post changes to GitHub:

| Earlier wording | Reconciled requirement |
| --- | --- |
| The loop delivers every reply | The dispatcher routes every reply from the one ordered inbox to its request's persistent mailbox; the caller's own RPC pump drains that inbox, so a reply cannot queue behind its caller. |
| Remove `send_and_await_reply` processing events | Remove reply polling and duplicated handlers. Retain the restricted callback pump until #213. |
| Remove `active_txns`; reads can succeed once transactions are in a table | `active_txns` is now the running registry. Retain rejection and doom/abort handling; successful read-backs and reservation hand-back removal belong to #213. |
| `execute_action_with_txn` retry loop | Current common driver is `execute_transaction`. Separate wait restarts from die retry accounting, including top-level statements. |
| Update retry loop | Include local pre-installation waits and initializer cleanup. Do not turn forwarded updates into replaying participants. |
| Remove held-update polling | Include both remote `completing_updates` and local `await_first_values`, with event-driven checks and deadlines. |
| Server REPL | Add `--server --interactive`, preserving server message coverage; reconcile #283 rather than copying its client polling loop. |

Add a link to this plan when updating the issue. Mark each item complete only
with merged code and its verification evidence. Update #213's stale references
to `reactive_cache`/`touched_services` against the then-current code rather than
creating those structures for the sake of its checklist.

Design interfaces with #191 and #180/J in mind: operation identity, explicit
pre-commit/committed phases, timer scheduling and result ownership must not
assume a single RPC constitutes durable completion. Keep state after the
commit decision distinguishable from a retryable attempt. No prepared-update
messages, durable log or new commit-recovery protocol are part of #28. The
design of those protocols can proceed alongside it; J's implementation still
follows #213.

#302's commit-forwarding cycle is a separate confirmed protocol problem; do
not hide it by serving ordinary commits recursively in the RPC pump. #73 is
a separate swarm-progress issue: current `actor.rs` already spawns stream
sends, so its historical diagnosis must be reproduced against current code
before claiming a fix or removing the test exclusion. #253's blocking served
file I/O can use a worker/completion event if needed for the measured latency
contract, but a new file-serving design is not a prerequisite to consolidate
dispatch. Track any remaining blocking I/O explicitly at final review.

The final architecture has one ordered inbox, one reply routing table, one
runtime message policy and one lock-release scheduling path. #213 removes
the restricted RPC pump, originator abort-and-restart, participant replay and
nested reservation hand-back. Name #213 beside retained scaffolding so it is
not mistaken for the final suspension design.
