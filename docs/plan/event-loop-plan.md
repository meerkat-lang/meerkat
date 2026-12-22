# Implementation plan: one event loop (#28)

Status: slices A, B, D and E merged; slice F, the final cleanup and
acceptance audit, is recorded under "Slice F: audit and evidence" below.
Merging F completes #28's slices. Two RPC timing gaps from §2 remain open and
are deferred to #336 so that #213 can start promptly. Slice W, the browser
frontend, followed #213 and is recorded under "Slice W: as built and
evidence". Originally based on the
code at `90108cc` (main after PR #305), the
[suspendable-execution design](../design/suspendable-execution.md),
and the current discussions on [#28](https://github.com/meerkat-lang/meerkat/issues/28)
and [#213](https://github.com/meerkat-lang/meerkat/issues/213).
The acceptance criteria below remain the completion contract. Merged slices
and their regression coverage are recorded below, with slice F's removal
audit, retained #213 scaffolding and final regression run.

## Outcome and scope

A node accepts input and network events through one runtime dispatcher.
An idle REPL continues serving subscriptions and code updates. Server, watch
and REPL clients use the same dispatch policy.

Originators do not park in #28 (decided 2026-11-29). Parking by abort and
restart is step-3 scaffolding that #213 replaces with suspension that keeps
its locks, and it carries the hardest races in step 3. A local originator
keeps today's bounded retry until #213, so an older transaction can still
give up under sustained contention, as it does today; waiting without
failing arrives with #213. Keep the inbox, dispatcher, reply mailboxes and
command entry point reusable in #213, and follow #28 with #213 promptly.
Splitting the Manager's borrowing methods around awaits remains substantial
work in #213. Slice W later integrates the browser frontend; it is
not required to close #28.

This is step 3 of the design. An executing action still owns `&mut Manager`
across its remote calls. During those calls the existing limited set of
callbacks remains serviceable; arbitrary commands and actions wait. Full
execution interleaving, successful read-backs into running transactions,
`ManagerHandle` and removal of participant replay are #213. Slice B validates
the native driver in a `LocalSet`; #213 adds suspended local tasks. Do not
change the evaluator into a state machine for #28.

Task 12 is merged. #306's dynamic propagation is independent. Slice E carries
forward #283's interactive/watch behavior and channel-based logging, and #211's
REPL duplicate-declaration guard. Credit: João Costa Seco (#211, commits carried
by #283) and Matthew Milunic (#283). The shared runtime supplies dispatch and
watch rechecks, including recomputed local defs (#125); no frontend poll loop
is retained. A watch that reads a remote service, directly or through a
function, is refused when it tries the read, before any RPC, with guidance to
watch a local def, whose existing subscription supplies changes. Watches
therefore never wait on the network. Until #213, deliveries that the
restricted RPC pump handles while a command awaits a reply do not trigger
watch checks: their changes show once the command finishes, and a change
undone within that wait is not shown. Once #213 removes the pump, the loop
handles those deliveries and checks watches after each one. Watching remote values
through value propagation is #317.

## What the current code requires

| Area | Current implementation | Work for #28 |
| --- | --- | --- |
| Network input | `net/actor.rs`: the swarm already runs independently; `NetworkActor` exposes `event_rx` | Forward every event, replies included, into the one ordered runtime inbox. Keep the existing swarm and transports. |
| RPCs | `Manager::send_and_await_reply`: sends, registers a one-shot that a `WaitParked` consumes, pumps messages with `try_recv` and sleeps for 10 ms | Keep one registration per request until its terminal reply (#307); await inbox/reply/deadline readiness without polling. |
| Dispatch | `dispatch_events(serve)` plus server and watch matches in `meerkat/src/main.rs` | One message classifier and handler implementation, with explicit boundary and RPC-wait modes. |
| Originators | `execute_transaction`: action, cleanup, bounded retry and sleep | Unchanged until #213, apart from entering through the runtime's one start-operation function. |
| Participants | `pending_txns`, `ParkedRequest`, `wait_queue`, `wake_freed` | Wake parked participants from the runtime loop; retain participant rollback/replay and running-transaction guards. |
| Updates | `update::Transaction::apply/try_apply`: retries die outcomes during locking; local `WaitOn` becomes an error | Unchanged contention behavior until #213. |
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
records and session state. Network events and local commands enter a single
channel; the receive that waits on it also waits on the next maintenance
deadline. Frontends receive results and change notifications;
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
RPC deadline. Preserve existing wire messages and timeout values. Not yet met:
a keepalive extends the deadline from when it is processed, and a reply
received before the deadline but processed after it times out (#336).

### 3. Dispatch during remote waits

| Event | At a request boundary | While awaiting an RPC |
| --- | --- | --- |
| Registered response / `WaitParked` | Route to the request's mailbox | Route to the request's mailbox |
| `Update`, `RequestUpdates` | Serve | Serve |
| `ServiceCodeRequest` | Serve | Serve |
| `UpdateServiceRequest` | Serve inline as today, contention errors included; completion of first values is held, not awaited in place | Same |
| `LockRequest` | Serve or park | Preserve nested-lock handling; reject doomed/aborting transactions |
| Lookup/action targeting a running transaction | Reject if still running | Reject promptly with the existing read-back error |
| `Abort` targeting a running transaction | Doom and acknowledge | Doom and acknowledge immediately; owner performs cleanup |
| Other lookup/action/commit/abort | Serve | Defer |
| New user command | Start when its session is ready | Defer |
| Maintenance deadline / keepalive | Process | Process only maintenance that does not start an execution or recursive commit/abort |

Do not dispatch ordinary commits/aborts inside an RPC wait to fix a timeout:
their forwarding can introduce the nested-wait deadlock described in the
design. Preserve #300's exceptions and reservation hand-back until #213.
Waking a parked participant request schedules it at a safe boundary; it does
not start an arbitrary action recursively inside a callback.

### 4. Commands and originators

Route every local command (a REPL line, an `@test` block, a watch
evaluation, a bootstrap or embedding call) through one start-operation
function. In #28 it runs the command to completion inside the loop's
handler; in #213 it spawns the command as a task. A command record holds
only its session identity and result destination; there is no table of
parked attempts. The running attempt is checked out into the existing
`RunningTransaction`, registered by id; keep the running registry and
nested reservation hand-back. Slice B provides the shared command entry point;
slice E moved frontend and server bootstrap callers onto it: `Runtime::bootstrap`
runs commands through the same private entry point, with the runtime already
receiving, before `run`. Bootstrap consumes and returns the runtime so cancelling
it cannot leave a reusable, partially initialized manager.
Embedders drive the owning `Runtime::run` future and submit through its handle.
Timing out a `CommandReply` does not cancel execution; cancelling the driver
itself interrupts transactions and their cleanup.

Originators keep `execute_transaction`'s bounded retry (#202): on `WaitOn`
or `WaitDieAbort` before the commit decision, clean up, back off briefly
and retry under `TxnId::retry`, up to `MAX_WAIT_DIE_RETRIES`, with today's
diagnostics (`describe_wait_key`). The bound limits retries and cumulative
backoff, not command latency: evaluation, RPCs and participant cleanup take
additional time, and remote keepalives can extend an RPC wait. Preserve the
existing backoff behavior until #213. Pumping the restricted dispatcher during
backoff would still defer ordinary commits/aborts that may release the lock;
serving those recursively risks the nested-wait deadlock. Name #213 beside
the retained loop. A remote `WaitParked` is a live RPC wait, not a local key.

Publish `ExecuteEffect`, REPL bindings and session clocks only after
successful commit, once. Commands from one session run in order, each to
completion; a multi-statement input or `@test` block runs statement by
statement, each in its own transaction, as today.

Async library entry points drive the same runtime until their submitted
command completes; do not implement a second dispatch loop. Bootstrap and
tests need this path too, not only the CLI.

### 5. Code updates and maintenance

Update execution and its contention behavior are unchanged until #213:
locally originated and forwarded updates keep their current errors, and no
update parks. Slice D changes only how completion and maintenance wait:
`await_first_values`, `completing_updates` and the admission and keepalive
paths around `apply_service_update`, not update execution itself. That keeps
it clear of sequential-update E2, which rewrites update execution;
coordinate the two, but D need not wait for E2.

After `begin_commit`/installation, neither an ordinary transaction nor an
update may abort and restart because a reply or first value is late. Preserve
the error that says an update committed but its first values are unavailable.
For local `await_first_values`, keep the caller's stack and Manager borrow
until #213. Slice D replaced its 10 ms polling: the wait serves the node one
event at a time with its existing post-commit dispatch permissions (broader
than the restricted RPC pump), awaiting the inbox and its own deadline, and
rechecks the defs after each event, so a producer that keeps submitting
commands (which the wait only defers) cannot postpone the deadline. At the
deadline, one bounded `serve_network_events` pass, with a read budget of the
inbox events queued when it starts, serves what has already arrived before
the wait reports a timeout. The caller still awaits the result before
executing the next statement; do not introduce a command continuation or
report success before first-value completion. Remote updates retain their
existing held `completing_updates` records.
#213 releases the Manager borrow during the local wait.

Maintain one scheduling mechanism for keepalives and first-value deadlines,
using the native/browser `sleep_until` adapter: the runtime's receive selects
on the inbox and the earliest maintenance deadline, recomputed on every
receive, so no handler schedules or rearms a timer and no stale timer events
exist. Each RPC waiter keeps its own reply deadline (slice A); the retained
retry backoff is outside this mechanism. In #213 the loop computes the
deadline, then awaits without holding the Manager. Recheck held first values
after events that can change them (deliveries, code/graph changes and relevant
commits), and at their deadline. Start with a conservative scan on these
events; add an index only if necessary. Do not scan on every input line or
periodic poll.

Preserve `MAX_PENDING_UPDATES_PER_PEER`: admitted, applying and
first-value-waiting updates count once each. Moving between phases must not
lose or double-count admission. Keepalives cover remote requests in every
held phase. Maintenance is also serviced during nested RPC waits.

### 6. Frontends and shutdown

Slice E implements the shutdown contract below. Slice B's `RuntimeHandle::stop`
only stopped dispatch at a command boundary and rejected unstarted commands.
After E it shuts down: it rejects commands, closes session outputs, and drains
participant transactions awaiting their originators' decisions, parked and
deferred requests, and held updates, for up to `REPLY_TIMEOUT`. This absolute
deadline also bounds nested RPC waits and is not extended by keepalives.
Meanwhile it serves only what peers are owed: replies, deliveries, decisions,
and requests of transactions already pending or running. A request that would
start new work (a new transaction, a code update or a source request) is
refused, and a new subscription is dropped. At the deadline the runtime
answers held code updates as at their own deadlines (success if the first
values have arrived, else the committed-without-first-values error) and
refuses requests still parked. A participant transaction still awaiting its
originator's decision is dropped unresolved: the node forwards no abort, so
locks it took on other nodes stay held and the originator's decision goes
unanswered. Aborting and forwarding instead could leave a transaction partly
committed if the originator commits; the policy belongs with #191. Dropping the network actor then lets
the swarm finish queued sends and gracefully close connections, within a further
`REPLY_TIMEOUT`; at that deadline it drops stalled streams. Stream futures belong
to the swarm loop, so they cannot outlive it. `run` waits for network closure.
Stop is ordered in the inbox: commands ahead of it finish, and those behind it
are rejected. Enqueueing Stop does not immediately stop admission.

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
the browser. W follows #213: a click can start while another action awaits,
subject to the suspension design's transaction and session ordering rules.
Until W lands, retain compatibility with the existing browser adapter through
the shared library's entry points; closing #28 does not remove that adapter.

EOF exits a client REPL; on an interactive server it detaches input and leaves
the server running. Input errors produce a failing client exit status; servers
report them and detach input. Prompt completion bypasses terminal printing, so
rustyline's bounded printer queue cannot block the next read. Logs use the same
terminal output worker, with stderr fallback before and after the editor and
when input is piped. Accepted output drains on normal client shutdown, except
that rustyline may discard a line queued just as Ctrl-D closes the editor.

On Unix, rustyline disables terminal SIGINT while editing: Ctrl-C clears the
partial input even on an interactive server. Outside the editor, Ctrl-C, or
SIGTERM, requests Stop, so a server or watching client drains as above; a
second signal exits at once. EOF, explicit runtime Stop,
and a client that finishes its file use the shutdown contract above; forced
process exit does not promise cleanup.

Slice B's current-thread transport tests establish that libp2p works with the
native executor inside a `LocalSet`; they do not exercise suspended local action
tasks, which #213 introduces with `spawn_local`. Blocking served-file reads
(#253) and long synchronous evaluations can now stall the swarm on that thread;
record this limit in B's final review. Slice D arms maintenance only while a
request is parked or an update is held, so an idle node sets no timer.

The slice B reviewer also observed `diamond_topology` fail during a startup RPC
once in four branch runs and once in five runs on main (`6d955b3`). This is
tracked separately in #313; those counts are reviewer evidence, not a confirmed
diagnosis. The existing `cascade_lock_wait` diagnostic remains #244.

## Risky interleavings to test first

With one inbox, reply ordering needs no spike. Write these cases as the first
regression tests of the slice that needs them, using the real TCP helpers
from `read_back_tests.rs` and scripted peers. A throwaway spike branch is
optional, for the shape of the runtime driver:

- A's remote operation on B triggers a lock callback to A; A services it and
  receives its reply while the outer handler retains `&mut Manager` (A).
- A keepalive immediately followed by the final response in one dispatch
  pass is never lost. Cover a nested wait separately: an outer request stays
  live while an inner callback waits, and its final response remains
  available. Late replies leave no state (#307, A).
- A queued ordinary commit remains deferred during the RPC, while an abort
  of the running transaction gets an immediate acknowledgement and cleanup
  (B).
- The existing task 12 delivery-during-computation and initialization tests
  still exercise their intended interleavings (A, B).

Use barriers/scripted peers to control ordering, not sleeps intended to win a
race. If a slice turns out to need sharing `Manager` across awaits, serving
all requests during RPCs, or parking or replaying originators, stop and
revise the plan: those approaches cross the #213 boundary.

## Implementation slices

Progress as of 2026-12-05:

- Prerequisites: #307 fixed by merged PR #310; delivery-order tests fixed by #308.
- A merged in #311; B in #312; D in #314.
- **E complete:** #316 merged Dec 5 (`957c0f1`). CLI, server, watch and REPL
  adapters use the shared runtime, including bootstrap, session output and
  bounded shutdown. Regression coverage includes statement/clock isolation,
  per-statement and idle watch updates, blocked-printer prompt completion,
  unused import URLs, shutdown admission and reply delivery, piped EOF and
  SIGTERM. Contributions carried from #211/#283 retain credit to João Costa
  Seco and Matthew Milunic. #283 is closed; #211 is superseded and can close.
- **F:** audit and evidence below. It removes dead dispatch code, adds the
  end-to-end test for the first acceptance criterion, and records the #213
  scaffolding that remains. No originator parking was added. Browser W
  remains after #213 and does not gate closing #28. The RPC timing gaps in
  §2 are deferred to #336.

Each slice must compile on native and wasm and preserve existing behavior
except for its stated change. #316 incorporates the relevant #283 work.
Rebase the source map as sequential-update work lands. Keep refactoring and
behavioral changes reviewable.

| Slice | Change and principal files | Evidence required before merge |
| --- | --- | --- |
| A: awaited inbox — merged #311 | `manager::send_and_await_reply`, `dispatch_events`, `net/actor.rs` receive API, bootstrap handoff; #307's persistent mailbox first if not already landed. Split `send_and_await_reply` into register-and-send (needs `Manager`), awaiting the mailbox and deadline (needs no `Manager`), and the step-3 pump around them, so #213 deletes the pump and releases the borrow at the await | Callback, keepalive/final-response and registration-cleanup tests above; no polling; existing real TCP and import tests. Old frontend loops can still consume unhandled events. |
| B: runtime dispatch — merged #312 | Library runtime/inbox module; factor `dispatch_events` into one classifier; deferred queue and maintenance deadlines; the start-operation function (§4). Run the native driver on a current-thread runtime in a `LocalSet`, validating the design's libp2p assumption before #213 adds `spawn_local`. Library entry points use the caller's runtime rather than starting a nested runtime | Same messages handled in idle and RPC modes according to the table; deferred FIFO, no busy polling, held-update deadlines and keepalives during otherwise idle periods and nested waits. Preserve read-back/abort-cycle tests. Exercise TCP, WebSocket and cascading callbacks in the intended native runtime configuration; retain embedding coverage. |
| D: completion and maintenance — merged #314 | Awaited local `await_first_values` with its caller stack retained; remote held `completing_updates`; `apply_service_update`'s admission and keepalives; timers (§5) | No restart after installation or early local success; update contention and post-commit dispatch behavior unchanged; admission accounting, keepalives and first-value deadlines correct in all phases; a continuously refilled inbox cannot postpone a local first-value deadline; no polling. |
| E: CLI frontends — merged #316 | `meerkat/src/main.rs`, `repl.rs`; client/watch/bootstrap adapters | Server with interactive input serves subscriptions, lock/action requests and code updates while a line is incomplete; watches update without Enter; commands from one session run in order; EOF/shutdown contract. |
| F: cleanup and completion | Remove obsolete production loops, except the browser adapter's loop and the library entry points it uses, which stay until W; adapt tests/docs, reconcile issue checklists | Full regression evidence below; removal audit; explicit accounting of retained #213 scaffolding and unrelated failures. |
| W: browser frontend | `meerkat-wasm/src/lib.rs` | Browser commands and rendering work without manager polling or borrow retries; the browser smoke evidence below. After #213, not B: the browser already shares the `Manager` through `Rc<RefCell<…>>` on one thread, the shape step 4 adopts, so port it once, to the handle. Not required to close #28. |

Order: #307 → A → B → D → E → F; E needs only B and can land before D. W
follows #213. If a helper extraction is too small to justify a separate PR,
include it with its first consumer. Do not land an unused second dispatcher.
A/B's compatibility entry points delegate
to the new implementation and are removed or retained as thin library
wrappers in F.

## Acceptance and completion evidence

In addition to each slice's tests, the final review must demonstrate:

1. A node idle at a REPL prompt receives deliveries, answers subscriptions,
   serves source and applies remote code updates. Include
   `--server --interactive`, a partial input line, and a remote action.
2. Originator contention behaves as today: bounded retries with today's
   diagnostics and unchanged backoff. This bounds retries, not elapsed command
   time or responsiveness while a command executes.
3. A discarded attempt's local and remote writes do not publish; its def
   memo/history do not leak into the next attempt. Two statements in one
   input still commit separately, and an earlier statement is not repeated.
4. RPC callback, running read-back rejection, doom/abort, lock-reservation
   ownership and participant replay tests retain their behavior. Add a nested
   wait with keepalives and a terminal reply arriving back to back.
5. An update's contention behavior is unchanged, for an incoming update with
   no transaction ID and a forwarded one with an inherited ID alike. A
   failure after installation reports committed state and never reruns its
   effects. A missing first value times out even with no incoming traffic; a
   later delivery completes it without polling. Admission slots are released
   exactly once. Uncontended updates still execute inline during an RPC wait.
6. Native and wasm use the same runtime policy; the library builds for wasm.
   Slice W, not #28's final review, adds browser smoke evidence: loading via
   WebSocket, a pushed render update without polling, a click invoking an
   action, and a queued click while another RPC is pending.
7. After slice E, shutdown closes frontend/result channels, resolves queued
   commands and completes protocol cleanup, including parked participants, without
   dropping an active transaction future. No owned background task survives
   an explicitly shut-down runtime in an embedding test.

Prefer existing suites: `originator_wait_test` (unchanged behavior until #213), `parked_replay_test`,
`participant_commit_order_test`, `commit_failure_test`,
`update_integration_test`, `txn_reactivity_test`, manager `read_back_tests`,
CLI tests and `scripts/test_mkn.py`. Keep the wait-cap tests until #213 replaces the cap; preserve diagnostic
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

## Slice F: audit and evidence

### Removal audit

**Event loops.** #316 removed the CLI's server loop, its `--watch` loop and
the REPL's polling; every CLI mode now runs `Runtime::run`. There is one
dispatch implementation, `Manager::dispatch_events`, which the runtime and
the browser adapter (through `serve_network_events`) share. Three loops
remain besides the runtime's:

- The browser adapter's render loop (`meerkat-wasm/src/lib.rs`), which calls
  `Manager::serve_network_events` and retries its `RefCell` borrow. Retained
  until slice W.
- `Node::fetch_network_imports`, which resolves `-i` imports before the runtime
  exists. It consumes only import replies and source requests, checking every
  `IMPORT_POLL_INTERVAL_MS`, and hands every other event to the runtime
  through `NetworkActor::requeue` (§1). This startup polling is outside #28's
  acceptance criteria; awaiting the network there is a possible follow-up.
- The debug-only `--test-locks` client in `meerkat/src/main.rs`, a harness
  that `scripts/tests/integration/lock_group` drives.

**Entry points kept until slice W**, as thin wrappers over `dispatch_events`:
`serve_network_events` (the browser adapter, a first-value wait's final pass
at its deadline, and tests) and `dispatch_network_events` (tests that drive a
`Manager` without a runtime). The direct network intake of a `Manager` with no
attached inbox (`receive_event`, `try_incoming` and `network_closed`) serves
the same callers and goes with them.

**Removed in F:**

- The messages that `serve_request` and `serve_reactive` handed back to their
  callers. Only the removed frontend loops used them; both methods are now
  private.
- The protocol variants `Pong`, `Announce`, `Transaction` and `Propagation`,
  which nothing constructed, and their arms in the reply classifiers. `Ping`
  remains as a test message.
- Comments that described the removed server loop, and the browser adapter's
  reference to the earlier rework discussion (#154) instead of slice W.

### Scaffolding retained for #213

| Scaffolding | Where | Replaced in #213 by |
| --- | --- | --- |
| Restricted RPC pump: while an action owns `&mut Manager`, an RPC wait handles replies, keepalives, reactive traffic, lock requests, source requests and code updates; it acknowledges an abort of a running transaction and rejects a read-back into one at once, and defers other lookups, actions, commits and aborts to a request boundary | `Manager::send_and_await_reply`, `serve_until` | Suspending the caller and releasing the borrow at the await |
| Rejection of a lookup or action into a running transaction | `dispatch_event`, `read_back_error` ("not supported until #213") | Routing it to the suspended execution |
| Running-transaction registry and the nested reservation hand-back | `manager/running.rs` | One table entry per running transaction |
| Originator retry: abort and rerun on a wait-die wait, up to `MAX_WAIT_DIE_RETRIES`; code updates likewise | `execute_transaction`, `update.rs` | Waiting without failing |
| Participant park and replay | `ParkedRequest`, `wait_queue`, `run_and_reply_or_park`, `Transaction::composed_done`/`composed_seq` | Suspending and resuming instead of rerunning |
| A first-value wait keeps its caller's stack and `Manager` borrow | `await_first_values` | Releasing the borrow while it waits |
| Deliveries handled inside the RPC pump do not trigger watch checks | the driver's watch rechecks | The loop handling those deliveries |

### Acceptance evidence

1. Idle REPL: `interactive_server_serves_peers_while_a_line_is_incomplete`
   (`meerkat/tests/frontend.rs`, added in F) runs `--server --interactive` with
   a partly typed line while peers fetch its source, subscribe, apply a remote
   code update and run a remote action; the line then completes. Runtime-level
   coverage: `incomplete_input_runs_once_completed`,
   `watches_update_without_input_until_shutdown`,
   `watch_reports_local_def_recomputed_by_peer_action`.
2. Originator contention: `originator_wait_test`, unchanged.
3. Discarded attempts and statements: `originator_wait_test`,
   `txn_reactivity_test` (`test_block_carries_committed_history_between_statements`,
   `failed_statement_keeps_the_previous_bindings_writes_and_clock`),
   `repl_input_commits_each_statement_in_order`, and the memoised-def tests in
   manager `read_back_tests`.
4. Callbacks, read-back rejection, doom/abort, reservations and replay:
   manager `read_back_tests`, `parked_replay_test`,
   `participant_commit_order_test`, `commit_failure_test`. A nested wait:
   `outer_request_resumes_with_a_reply_that_arrived_during_a_nested_wait`;
   keepalives and a terminal reply in one dispatch pass:
   `keepalives_and_reply_in_one_dispatch_pass_reach_the_waiter` (both in
   manager `read_back_tests`).
5. Updates: `update_aborts_before_retry_but_not_after_installation` (manager
   `read_back_tests`), `test_update_requests_held_for_first_values_are_limited_per_peer`
   (`update_integration_test`), and the driver tests `first_value_wait_times_out_without_traffic`,
   `first_value_wait_completes_on_delivery`,
   `refilled_inbox_cannot_postpone_first_value_deadline` and
   `keepalives_cover_updates_being_applied`.
6. Native and wasm: `cargo check` of `meerkat-lib` and of `meerkat-wasm` for
   `wasm32-unknown-unknown`. Browser smoke evidence belongs to slice W.
7. Shutdown: `shutdown_drains_participants_then_closes_the_network`,
   `shutdown_refuses_requests_still_parked`,
   `shutdown_refuses_new_work_while_draining`,
   `stopping_runtime_releases_ingress_tasks`,
   `stopping_runtime_preserves_queued_commit_reply`, and the CLI test
   `sigterm_shuts_a_server_down_gracefully`.

### Deferred

- #336: the RPC timing gaps in §2. A reply received before its deadline but
  processed after it is reported as a timeout, and a keepalive extends the
  deadline from when it is processed rather than when it arrived. Both
  predate #28's slices; the first was recorded on #28 during the review of
  #311. Deferred so that #213 can start.
- The startup import polling and the browser adapter's loop, described in the
  removal audit above.

### Final regression run

On 2026-12-06, on `main` at `2583a3f` plus slice F, every check in
`.github/workflows/ci.yml` passed: formatting, warnings-as-errors Clippy, the
wasm check of `meerkat-lib` (and of `meerkat-wasm`), all workspace tests with
the `multiple_message` exclusion (678 passed, 0 failed), and CLI `--help`.
After `cargo build -p meerkat`, `python3 scripts/test_mkn.py` passed 37/37.
The known flaky tests, `cascade_lock_wait` (#244) and `diamond_topology`
(#313), passed in this run.

## Slice W: as built and evidence

#213's PR 4c (#364) already moved `meerkat-wasm` onto `Runtime`, spawned on
the browser's executor: clicks submit `Command::Action`s that run beside each
other, and the `try_borrow_mut` retries, `serve_network_events` and
`dispatch_network_events` are gone. W removes the last browser loop, the
100 ms render poll.

- `Runtime::observe(expr)` returns `Observations` of the expression's value,
  sent at once and then on each change. It keeps only the newest value (a
  `tokio::sync::watch` channel), so a slow reader holds one value, not a
  backlog. Observers are checked where session
  watches are, after every event the loop handles, including `Changed` from a
  task's commit, so a change arrives with the commit or delivery that makes
  it. Like watches they read only stored local values, refuse a remote read
  (#317), and close at shutdown with session outputs; a dropped receiver
  stops being checked. An observer is sent the value as of each check, not
  every intermediate value: changes committed before the loop next runs
  arrive as one, which suits rendering. Per rule 7 of the suspendable plan
  it may see a var's new value before propagation recomputes a def; the
  def's change follows. Sessions' watches still report each statement.
  Observing one def is consistent because the def's own evaluation is
  glitch-free; an expression reading several members, or several observers
  combined, is not, so a frontend renders one def (`html`).
- The browser observes the `html` def of the first service it loaded, in
  declaration order, that declares one (else the first service's, so a code
  update adding it renders), and renders each value it is sent, attaching
  that value's handlers. When `html` is missing or not HTML it says so on
  the status screen (shown again over an earlier render) and in `#out`,
  and a later render puts the load summary back. Loading again, from the
  page's Load button, gives the page to the new load once it succeeds: the
  earlier load's runtime is stopped, its renderer stops writing, and its
  view and listeners are cleared. A service the file declares is served by
  the browser even if the file also imports that name, as a native node
  ignores an `-i` import of a service it declares. The
  body's `data-load` attribute counts loads, and
  `data-clicks-{submitted,finished,failed}` count clicks. The render loop,
  its `view` handle and `meerkat-wasm`'s `gloo-timers` dependency go.
  `meerkat-lib` keeps `gloo-timers` for its wasm timers.
- Handler semantics are unchanged: an `onclick` binds to the first button,
  other events to the first input. Element-to-handler binding, value-carrying
  events and reactive handler bindings remain #271.

Evidence:

- Driver tests: `observer_receives_each_change_until_shutdown` (an action's
  change arrives, an unchanged value sends nothing, shutdown closes the
  receiver), `observer_receives_a_change_a_peer_makes`,
  `observer_reports_errors_refuses_remote_reads_and_stops_when_dropped`, and
  `observing_a_def_sees_only_its_consistent_values` (a var ahead of its
  defs moves its own observer but not the page's).
- `scripts/test_browser.py`, run in CI, now covers the four smoke checks of
  criterion 6: loading over WebSocket; a render update pushed after another
  client's change; a click on `client_button.mkt` invoking `s1.inc_x` on the
  server, re-rendering both open pages; and two clicks dispatched in one
  JavaScript turn, so the second is submitted while the first's request is
  pending, both committing; the test waits for all three clicks to finish
  before checking none failed. It then loads the button page again and
  checks a click still runs its action once, loads `html_not_html.mkt` into
  the same page and checks the earlier controls are gone and the diagnostic
  is shown, and loads `html_local_shadows_import.mkt` and checks its local
  `s1` renders. Each fails without its fix. With observers left unchecked, it fails at the
  pushed update; with the page writing the summary over `#out` again, at the
  diagnostic check.
- On 2026-12-20, on `main` at `b94f687` plus W, every check in
  `.github/workflows/ci.yml` passed, as did `cargo check -p meerkat-wasm
  --target wasm32-unknown-unknown` and `python3 scripts/test_mkn.py` (40/40).

## Sequencing with other work

- **Before or with slice A:** #307 (the reply dropped after a keepalive)
  and #308 (the delivery tests' receipt order).
- **Alongside #28/#213:** investigate #302's commit-forwarding cycle and
  preserve its regression as a #213 acceptance case; it need not block
  starting suspension work. Early acknowledgement is an unvalidated candidate,
  whose downstream completion/failure semantics need agreement with #191;
  do not assume a small fix or serve ordinary commits recursively. Prefer
  landing #86's closure-capture fix early and coordinate evaluator changes,
  but it is not a global prerequisite for #213.
- **Optional preparation during #28:** factor synchronous interpreter access
  to `Manager` only where a concrete caller benefits. A closure-only handle
  cannot return a future borrowing the manager: `lookup` and `remote_action`
  must move behind it alongside their split-phase implementations in #213.
  Do not gate #213 on a speculative facade or call that conversion mechanical.
  #306's step 1 also touches `eval_with_inputs`; coordinate overlapping edits
  with short rebases rather than making either whole task depend on the other.
- **Slice E supersedes #283/#211:** preserve their behavior and attribution as
  described above. Coordinate/rebase #219's REPL parsing changes;
  landing #219 is not required for E's server/input behavior.
- **Sequential code updates:** slice D does not restructure update execution,
  so it needs no ordering against E2; coordinate shared completion APIs.
  Unit J (#180) needs #213 as well as its sequential-update prerequisites;
  a prompt #213 removes the suspension dependency.
- **After #213:** slice W, the browser frontend (done; see above).
- **#244:** after #307 lands, run `cascade_lock_wait` repeatedly. Keepalives
  run on the runtime's maintenance deadline (`Manager::maintenance_due`), armed
  while a request is parked, so a two-second park can receive one, and #307
  remains a plausible cause.
  Establishing causation needs logging of request IDs, keepalives and
  terminal-reply routing; passing repetitions alone do not show #244 is
  fixed. This is a separate diagnostic follow-up, not a #28 requirement.

## Scope boundaries and checklist reconciliation

The [older #28 checklist](https://github.com/meerkat-lang/meerkat/issues/28#issuecomment-5902662536)
must be revised to match the newer design before implementation. These are
the replacement meanings; this plan does not post changes to GitHub:

| Earlier wording | Reconciled requirement |
| --- | --- |
| The loop delivers every reply | The dispatcher routes every reply from the one ordered inbox to its request's persistent mailbox; the caller's own RPC pump drains that inbox, so a reply cannot queue behind its caller. |
| Remove `send_and_await_reply` processing events | Remove reply polling and duplicated handlers. Retain the restricted callback pump until #213. |
| Remove `active_txns`; reads can succeed once transactions are in a table | `active_txns` is now the running registry. Retain rejection and doom/abort handling; successful read-backs and reservation hand-back removal belong to #213. |
| `execute_action_with_txn` retry loop | The current driver is `execute_transaction`. Its bounded retry stays in #28; #213 replaces it with suspension, so a waiting originator no longer fails. |
| Update retry loop | Unchanged in #28; moves to #213 with the originator retry. Do not turn forwarded updates into replaying participants. |
| Remove held-update polling | Include both remote `completing_updates` and local `await_first_values`, with event-driven checks and deadlines. |
| Server REPL | Add `--server --interactive`, preserving server message coverage; reconcile #283 rather than copying its client polling loop. |

The deadline-ordering follow-up recorded on #28 during the review of #311, and
§2's arrival-time keepalive requirement, move to #336.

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
the restricted RPC pump, the bounded originator retry, the local first-value
wait on the caller's stack, participant replay and nested reservation
hand-back. Name #213 beside retained scaffolding so it is
not mistaken for the final suspension design.
