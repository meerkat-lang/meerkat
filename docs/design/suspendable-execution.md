# Design for suspendable execution

The [implementation plan for #28](../plan/event-loop-plan.md) maps step 3 to
the code after task 12, proposes PR boundaries and acceptance tests, and
reconciles the older issue checklist with this design.

## Motivation

Two goals for Meerkat's runtime cannot be met by the current execution model.

**Wait-die should never kill an older transaction under contention.**  The
point of wait-die is that an older transaction waits for a younger one rather
than dying, so the oldest transaction in the system always makes progress.  If
an older transaction can fail because it waited too long, the scheme loses
that guarantee, and repeated failures and retries raise the possibility of
livelock.

**A node should stay responsive while its transaction runs elsewhere.**  When
an originator starts a transaction and the transaction moves on to execute an
action on another node, the originating node should suspend that execution and
get on with other work: receiving updates from the network, and handling input
from the REPL or a GUI.  Submitting a long-running request to a server should
not freeze the user interface.

Issue #28 asks for a related but smaller thing: a node that listens for input
and network events at the same time.  This document argues that the two goals
above need more than that, namely execution that can be suspended and resumed.
It then proposes an order for that work, for #28, and for task 10 (parked
action replay safety, PR #209, since merged).

## How execution works today

A node has one `Manager`, and a running action holds `&mut Manager` for as long
as it runs.  The interpreter reaches it through `EvalContext.manager`, and
every `await` inside an action, including the ones that wait for the network,
happens with that borrow held.  Nothing else can touch the `Manager` until the
action finishes, so nothing else can run.

The runtime works around this in three places.

**Remote calls process events inline.**  `send_and_await_reply` sends a
request, then loops calling `dispatch_network_events` until the reply arrives.
The node therefore keeps handling network messages during a remote call, but
only from inside that call, and it never reads user input.

**Participants park and replay.**  A participant is a node running part of
someone else's transaction.  When it must wait for a lock, the action returns
`EvalError::WaitOn`, the request is parked on `Manager::wait_queue`, and the
call stack unwinds.  When the lock frees, task 09's `wake_freed` re-dispatches
the request from its first statement.  Everything the first run did happens
again, which is the defect task 10 fixes: #209 restores the local buffers when
the action parks, and records each composed action (`do svc.action` on another
node) so the replay skips it rather than sending it twice.

**Originators retry.**  The originator's transaction is a local variable in
`execute_action_with_txn`, called directly from the CLI or the REPL.  It has no
event loop to return to, so it cannot park.  Before task 06 (#202), a `WaitOn`
failed the action outright.  #202 turns it into a retry with backoff, capped at
`MAX_WAIT_DIE_RETRIES`, so an older transaction gives up after about 200ms of
backoff.

## Why these fall short

The retry cap works against the first goal by design: it is a timeout on
waiting, applied to exactly the transactions that wait-die says should wait.

The inline event loop works against the second goal.  It handles the network
but not input, and only while a remote call is in flight.

The obvious way to make a node responsive is to wait in place, the way
`send_and_await_reply` does, handling other requests while the action waits.
That breaks wait-die's freedom from deadlock, because waits then nest on the
call stack and can only finish in the reverse order they started:

1. T1 waits in place for a lock held by a younger transaction.
2. While T1 waits, a request from an older T0 arrives.  T0 needs a lock that
   T1 holds, so under wait-die T0 waits, also in place, above T1 on the stack.
3. The younger transaction commits and frees T1's lock.  But T1 cannot resume
   until T0's frame above it returns.
4. T0 is waiting for T1.  Neither can move.

This cycle is not in the wait-for graph that wait-die reasons about; the call
stack creates it.  Parking exists to avoid it, by unwinding the stack instead
of waiting on it.

## What suspension requires

The first goal does not strictly need suspension.  An older transaction only
has to wait without failing, and parking plus replay already does that for
participants.  Originators could park too once there is an event loop, by
restarting rather than replaying, but step 4 would delete that, so step 3
keeps their bounded retry and step 4 lets them wait by suspending (see step
3).

The second goal does need it.  In principle replay could do this too: park at
every remote call, and re-run the action from the start when each reply
arrives, skipping recorded results.  But that means recording the value of
every remote read, re-running the action once per remote call, and making
replay the core execution model.  It is not a direction worth taking.

Suspension of any kind requires that a suspended action not hold `&mut
Manager`.  There are two ways to get there.

**Share the `Manager` and borrow it briefly.**  The interpreter keeps its
current recursive `async` structure, but holds a handle to a shared `Manager`
and borrows it only between awaits (see "How actions share the `Manager`"
below).  A suspended action is then an ordinary future, waiting on a channel.

**Make the interpreter a state machine.**  The interpreter becomes a step
function over an explicit stack of frames, and a suspended action's
continuation is data in a table.  This is closer to #28's description of a
table of continuations, but it means rewriting the evaluator and executor.

We propose the first.  The interpreter's contact with the `Manager` is narrow:
`lookup`, `assign`, a few reads of `services`, and the service name and id
conversions.  Synchronous accesses can be factored before step 4 where a
concrete caller benefits.  Async `lookup` and `remote_action` calls move
behind the handle alongside their split-phase implementations in step 4:
the closure-only interface below cannot return a future borrowing the
`Manager`.  An implementation backed by `&mut Manager` does not remove that
constraint, so a preparatory handle refactor is not a prerequisite.

The real work is in the `Manager` methods that await while holding `&mut self`:
`send_and_await_reply`, remote `lookup`, `remote_action`,
`commit_participants`, and `recompute_def`.  Each has to become: borrow, change
state, send, release the borrow, await the reply, and borrow again.  With the
handle described next, that is the only structure that compiles.

### How actions share the `Manager`

**Run on one thread.**  Meerkat's logic runs on tokio's single-threaded
runtime inside a `tokio::task::LocalSet`, and suspended actions are spawned
with `spawn_local`.  Tasks spawned that way need not be `Send`, so the shared
`Manager` is an `Rc<RefCell<Manager>>` on native and wasm alike.

**Reach the `Manager` only through a closure.**  The `Rc<RefCell<_>>` is a
private field of a `ManagerHandle`, whose only access is synchronous:

```rust
impl ManagerHandle {
    pub fn with<R>(&mut self, f: impl FnOnce(&mut Manager) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }
}

// in an action: borrow, release, await, borrow again
let reply = handle.with(|m| m.start_lookup(…));
let value = reply.await;
handle.with(|m| m.finish_lookup(value));
```

The compiler then rules out holding the `Manager` across an `await`.  The
closure is not `async`, so it cannot contain an `.await`, and its result
cannot borrow from its argument, so the `&mut Manager` cannot escape it,
not even inside a returned future.  Because `with` takes `&mut self`, a closure
cannot call `with` on the same handle again; each task gets exactly one
handle.  A nested borrow through a second handle would still panic, but it
panics every time that path runs, so any test of the path finds it.  Holding a
borrow across an `await` is the dangerous mistake: it only fails when another
task happens to run in the gap, and the handle makes it impossible.

Clippy's `await_holding_refcell_ref` lint, on by default and therefore an error
under CI's `-D warnings`, backs this up inside the handle's own module.  It
is not enough by itself: it sees a `Ref` or `RefMut` held directly in a
variable across an `await`, but not one wrapped in another type.

**What this buys.**  This is what meets the second goal: a node keeps
handling network messages and user input while its actions wait for replies.
Once step 4 is in place, a remote call goes like this:

1. The action sends its request and gets back the receiving end of a reply
   channel, `let reply = handle.with(|m| m.start_lookup(…));`.  The borrow
   ends with the closure.
2. The action awaits the reply.  As a local task, awaiting hands the thread
   back to the scheduler.
3. The event loop, another task on the same `LocalSet`, runs meanwhile.  It
   takes the next event from its channel (a request from another node, a REPL
   line, a GUI action) and handles it through its own `with` call.  Nothing
   blocks it, because no action holds the `Manager` while it waits.
4. When the reply arrives, the network layer completes the action's reply
   channel (see step 3 below), and the action resumes on its next turn on the
   thread.

A request from another node that starts an action, such as a participant
running part of a transaction, is spawned the same way, so it too can wait
without blocking anything.  Responsiveness comes at `await` points: on one
thread, a long stretch of pure computation, such as a large `fold` with no
network access, holds the thread until it finishes.  That is inherent to
cooperative scheduling, and sharing the `Manager` across threads would not
avoid it, since other tasks would still wait for the `Manager`.  If it ever
matters, the interpreter can yield periodically with
`tokio::task::yield_now()`.

**Why.**  The design removes the `Send` bounds that `#[async_recursion]` put
on `eval` and `execute`, the `SendWrapper`s that wasm needed to pass
browser timers through those bounds (`manager/mod.rs`), and most of the
`#[cfg]` splits for spawning.  Native and wasm then run the same code, so
native tests exercise wasm's paths too.  A single thread rules out data races.
It does not rule out interleaving: another action can run at every `await`,
so an action must re-check anything it relied on before an `await`.  That
holds for any design that releases the `Manager` while waiting.

**Cost.**  Meerkat's logic gets no parallelism, but it has none today: every
action holds `&mut Manager`.  What the multi-threaded runtime does
parallelise is libp2p's own work: connections, encryption and stream sends.
On one thread that competes with interpretation.  For Meerkat's small
messages this should not matter.  If it ever does, run the `LocalSet` with the
`Manager` on a dedicated thread and keep the multi-threaded runtime for
libp2p.  libp2p's tasks are already `Send`, and `.with_tokio()` spawns them
with `tokio::spawn`, which should work unchanged on a single-threaded runtime.

**Alternatives considered.**

- **`Arc<Mutex<Manager>>` on the multi-threaded runtime**, with
  `Rc<RefCell<_>>` on wasm, as this page first proposed.  It keeps the `Send`
  bounds and two code paths.  A `std::sync::Mutex` held across an `await`
  blocks the thread or deadlocks.  A `tokio::sync::Mutex` may legitimately be
  held across an `await`, so nothing enforces releasing it, and an action
  holding it would stall every other action.
- **A bare `RefCell` borrowed by convention, with the Clippy lint as the only
  check.**  The lint misses a borrow wrapped in another type, and a missed one
  fails only when tasks interleave.
- **The state machine** ("exterior" rather than interior mutability): suspended
  actions are data, and the loop lends `&mut Manager` to each step, so no
  `RefCell` is needed.  It costs a rewrite of the evaluator and executor as
  step functions; see Open questions.

The single-threaded runtime and the event-loop shape in step 3 were suggested
by Dustin Juliano; see the discussion on #28 and #213.

State that assumes one action runs at a time also has to change:

- Per-action evaluation state must live in each execution's context, not on
  the `Manager`. #217 removed `reactive_cache`, and task 12 placed read
  frames and memoised defs on `Transaction`. Once executions share a transaction
  entry, frame ownership and cleanup must also remain explicit.
- `execute_action_participant` takes its transaction out of `pending_txns`
  while it runs.  An `Abort` that arrives while the action is suspended would
  not find it.  The transaction has to stay addressable, with the running
  action told about the abort.
- `wait_queue` holds `ParkedRequest`s to re-dispatch.  It would hold wakers for
  suspended actions instead, woken oldest first as `wake_freed` does now.
- An abort must notify suspended executions and give cleanup one owner;
  dropping their futures alone does not release locks or abort participants.
  The runtime owns executions through cleanup even if the caller drops its
  result receiver. After the commit decision, caller abandonment cannot roll
  back installed state. Task 12's computation frames need explicit ownership
  when callbacks join the same transaction.

Reactive propagation consumes compatible value/clock pairs originating in
transactions that acquired locks. It does not reacquire those locks: that
separation is fundamental to the semantics and scalability. Debugging watches
read currently stored values without waiting for locks and may observe an
intermediate commit state.

Existing update admission limits remain. General resource, admission and
isolation limits on suspended executions are deferred to the eventual Meerkat
Distributed Virtual Machine (DVM; #343, consistent with the DVM authorization
boundary in [code-updates.md](code-updates.md)); tracking and cleaning up
suspended executions is part of step 4. Code updates wait on contention like
actions. Browser UI actions (`Command::Action`) run concurrently per event so a
slow server action does not freeze unrelated controls, while sessionful commands
serialize per session. Each transaction retains one sequential execution chain
with nested callbacks; independent commands use distinct transaction IDs.
General parallel branches under one transaction ID are outside step 4. Verify
this invariant before relying on a transaction's keyed def-cycle markers.
Successful read-backs land with removal of participant replay, so an outer
rollback cannot erase a callback's writes and then skip the call that produced
them. Lock waiters are examined oldest first among grantable requests; a queued
writer must not prevent its blocking reader from completing a grantable upgrade.
Explicit command cancellation (#344) and wait-die writer-starvation fairness
(#345) are tracked as follow-ons; until #345, an older transaction waits rather
than gives up, but its wait is not bounded. The
[implementation plan](../plan/suspendable-execution-plan.md) gives the PR
boundaries and required interleaving tests.

## Sequencing

Three pieces of work are involved:

- **Fixing task 10**, so a parked action does not repeat its effects when it
  replays.
- **Making execution suspendable**, as described above.
- **Listening to input and the network together**, which is #28 as written.

The dependencies run one way.  Suspension needs something to switch to while
an action is suspended: a loop that owns the dispatch of events, which is what
#28 builds.  And #28 is useful without suspension: an idle REPL serves
network traffic, and CLI modes share one dispatcher.  Originators retain
bounded retry until step 4; the browser adapter follows step 4 too.

We propose this order:

1. **Merge #209 (task 10).**  Parked participant actions replay correctly,
   and wait-die holds for participants.
2. **Tasks 06, 11 and 12.**  Compute-on-read lands, so an action that writes
   a var and then reads a def over it sees the new value.
3. **#28: one event loop.**  Input and network are handled together.
   Originators keep #202's bounded retry and can still fail under sustained
   contention.  No originator parking or restart scheduler is added.
4. **Suspendable execution.**  Nodes stay responsive during remote calls, and
   a park becomes a wait on a lock grant with locks retained.  This removes
   the originator wait cap; #209's replay and task 09's re-dispatch go away.

**Step 1: merge #209, not a simpler alternative.**  A simpler fix was
considered: when a parked action has already sent a composed action, abort the
transaction instead of parking it, and let the originator retry.  It is about
15 lines instead of 200, but it makes an older transaction fail under
contention, which is what the first goal rules out.  #209 keeps wait-die's
guarantee, and its changes are self-contained, so step 4 can delete them
cleanly.

**Step 2: do not hold compute-on-read for the refactor.**  Task 12 has landed.
It invalidates computed memos before remote-action dispatch or replay; it
does not add `touched_services` to `ComposedCall`.  An action that writes a
var and then reads a def over it now sees the new value: with
`def y = x + 1`, `action { x = 5; assert(y == 6); }` passes.
(`meerkat/tests/s1.mkt`, the regression that opened PR #189, no longer covers
this single-action case.  Since PR #201 each `do` in an `@test` is its own transaction, so its
writes commit between statements and it passes.)  #202's retry cap is a
temporary conflict with the first goal, but it stays through step 3 until
step 4 provides suspension.
Without it, a wait can hang the node.  The lock may be held by a participant
transaction on this node, which releases it only when its originator's
`Commit` or `Abort` arrives, and an originator in the retry loop may process
no network messages at all: with no participants to abort, it awaits nothing
but its backoff.  #202's comment on `retry_backoff` notes this case.  The cap
limits cumulative backoff to about 200ms, excluding evaluation, RPCs and
participant cleanup; it does not bound elapsed command time.  The restricted
RPC dispatcher would still defer ordinary commits/aborts that release locks.
Serving them recursively during backoff can deadlock as shown above.  Keep
the existing backoff behavior until step 4 lets the originator suspend while
the loop processes the release.

**Step 3: build the loop so that step 4 fits into it.**  Five choices matter:

- The loop is one channel, one deadline and a `match`.  Every source of
  events (the network actor, a thread reading stdin, later the GUI) forwards
  into a single channel.  Timers are not a source: each receive selects
  between `rx.recv()` and `sleep_until` on the earliest maintenance deadline
  (keepalives and first-value deadlines), recomputed on every receive.  Both
  waits are safe to drop, since a losing `recv` takes no message and a
  losing sleep holds no state, and the selected event is handled afterwards
  in the loop's body, never inside a `select!` branch, so no work is ever
  cancelled.  Events are handled in the order they arrived, with due
  maintenance first; the `match` over one `Event` enum is exhaustive; and
  tests can drive the loop by pushing events into the channel and pausing
  the clock.  Within step 3 an action still runs to completion in the loop's
  body; in step 4 the loop spawns it with `spawn_local` instead.

  Alternatives considered: a `tokio::select!` over the sources and their
  handlers, as #28 suggests, is safe only if every raced future can be
  dropped, since the branches that lose are cancelled mid-flight, and it is
  easy to break that rule later by adding a branch that does work.  Keeping
  the select to two drop-safe waits, with handlers run after it, makes the
  rule easy to check.  The wider select's one advantage, preferring one
  source over another, can be had with a second channel if ever needed.  A
  spawned timer task that sends maintenance events into the channel (slice
  B's first version) needed re-arming after every handler that changed a
  deadline, filtering of stale timer events, and handling of browser timers
  that fire early; the deadline in the receive needs none of that.  An actor
  framework (#28's other suggestion) gives the same shape with more
  machinery than this needs.
- Network replies arrive through the loop's channel, like every other event,
  and are routed by request id to the request's `pending_replies` entry: one
  persistent mailbox per request, kept across `WaitParked` keepalives until
  the terminal reply (#307). A reply cannot queue behind the action waiting
  for it: until step 4 that action drains the channel while it waits (next
  item), and in step 4 the loop itself does. One channel also keeps enqueue
  order between a reply and the deliveries and callbacks received before it;
  this does not impose send order across separate network streams.
- Incoming requests stay served during a remote wait, until step 4.  While an
  action runs inside the loop, nothing else handles them, and some are
  needed for its own reply: the request it sent may trigger a `LockRequest`
  back to this node, as cascading lock groups do
  (`acquire_lock_group_internal`), and that callback must be served before the
  reply can come.  So `send_and_await_reply` keeps serving, while it waits,
  what `dispatch_network_events` serves today: `LockRequest`,
  `RequestUpdates`, `Update`, `UpdateServiceRequest` and `ServiceCodeRequest`,
  now taken from the loop's channel.  Step 3 also preserves #300's dispatch
  exceptions: lookups and actions targeting a running transaction are
  rejected immediately; aborts targeting one mark it doomed and receive an
  immediate acknowledgement.  Lock requests for a doomed or aborting
  transaction are rejected.  Other lookups, actions, commits and aborts stay
  queued until the action finishes, as they do today; REPL input also waits
  for the loop.  Commits and aborts stay queued on purpose: serving a commit,
  or an abort for a transaction that isn't running, forwards it to the nodes
  below and waits for them, nesting one wait inside another, the waiting in
  place shown above to deadlock.

  A request that starts an action and calls back (an action on A composes
  onto B, which composes back onto A under the same transaction id) therefore
  still fails promptly.  Serving that callback waits for step 4, when the
  loop runs while A's action waits.
- The loop starts every local command through one function, which runs it to
  completion in step 3 and spawns it in step 4.  The command's running
  attempt stays checked out as a `RunningTransaction`, registered by id so
  it can reject read-backs and accept aborts into it (#300).  That does not
  let a read-back be served, which waits for step 4 (see "Cleanup"), when
  the transaction lives in a table and suspended actions reach it through
  the handle.
- Originators keep #202's bounded retry in step 3; they do not park.
  Parking would mean restarting the action after aborting its participants,
  releasing its locks and discarding its buffers, and closing a lost-wakeup
  race: the holder can release the contended key during that cleanup,
  before the originator registers to wait for it.  Step 4 replaces all of it
  with suspension that keeps the locks.  So until step 4 an older originator
  can still give up under sustained contention, as today.  The bound limits
  retries and backoff, not execution or cleanup latency.  (An earlier version
  of this design had originators park and restart in step 3; it was dropped when
  planning #28, because step 4 deletes it.)

The inbox, dispatcher, persistent reply mailboxes and command entry point
survive step 4.  Handlers spawn actions instead of running them to completion;
splitting the Manager's borrowing methods around awaits remains substantial
work, even though temporary pumps, replay and wait retries can be deleted.

**Step 4: make execution suspendable.**  Using the single-threaded runtime
validated in step 3 (see "How actions share the `Manager`"), actions
run as `spawn_local` tasks holding a `ManagerHandle`, and the `Manager`'s
awaiting methods are split around their awaits.  A park becomes a wait on a
lock-grant channel, and a remote call becomes a wait on its reply channel with
the `Manager` released.  #209's rollback and position records, and task 09's
re-dispatch, go away.  This step is tracked in #213; its implementation plan
is [suspendable-execution-plan.md](../plan/suspendable-execution-plan.md).

## Cleanup

Parking, replay and retrying are workarounds for execution that cannot be
suspended.  Each step above makes some of them unnecessary, and removing them
is part of that step, not follow-up work.  Otherwise the runtime ends up with
two mechanisms for the same thing, and the old one keeps constraining changes
to the new.

**After step 3**, when there is one event loop:

- The separate places that handle network messages outside the loop: the
  `--watch` loop and the server loop in `main.rs`, and the REPL's lack of
  any. Done: #316 put every CLI mode on the runtime (#28 slice E).

**After step 4**, when execution is suspendable:

- Task 12's rejection of read-backs into a running transaction (#300), which
  becomes routing them to the suspended execution.  Step 3's table makes the
  transaction reachable by id, but a lookup or action that calls back into it
  is still queued until its execution finishes, so without the rejection it
  waits until the reply timeout.  Serving lookups during the wait in step 3
  would not help: with compute-on-read a lookup can call out to another node,
  nesting one wait inside another, the deadlock step 3 avoids for `Commit`.
  Done: #213 PR 5.
- The hand-back of a nested lock request's reservations to the running
  execution that owns its transaction (`running.rs`, #300).  A nested request
  adds to the transaction in the table directly.  Done: #213 PR 3, and the
  rollback of a failed nested request's acquisitions in #213 PR 5.
- #209's replay machinery: the rollback of buffers on a park, the records of
  completed composed actions, and the checks that a replay matches them, along
  with their tests.  Task 12's additions to it go too.  Done: #213 PR 5.
- Task 09's re-dispatch of parked requests, which becomes waking suspended
  actions.  Done: #213 PR 5.
- #202's backoff and retry cap for a waiting originator, kept through step 3.
  A waiting originator suspends with its locks held, as a participant does.
  The die retry stays: that is wait-die itself.  Done: #213 PR 5.
- `send_and_await_reply` serving incoming requests while it waits, from
  step 3.  The loop itself runs during the wait now, so it serves them.
  Done: #213 PR 4c.
- A local update's wait for its first values on the caller's stack, which
  keeps the `Manager` borrowed and serves the dispatcher in place after
  commit, kept through step 3.  A suspended command waits for them instead.
  Done: #213 PR 4c.

The itemised checklists, with the names of functions, constants and tests, are
on #28 for step 3 and on #213 for step 4.  Code that is scaffolding for a later
step should say so in a comment naming the issue that removes it, as #202's
comments on `MAX_WAIT_DIE_RETRIES` already do.

## Open questions

- **Shared `Manager` or state machine.**  This document recommends the shared
  `Manager`, reached only through a `ManagerHandle`; the state machine deserves
  a closer look if a table of continuations turns out to be needed for other
  reasons, such as persisting them.
- **libp2p on one thread.**  Validate in #28 slice B that `.with_tokio()`
  works in the intended current-thread runtime with a `LocalSet`, exercising
  TCP, WebSocket and cascading callbacks.  This is pending evidence, not a
  consequence of choosing `LocalSet`.  Reassess with suspended actions in
  step 4 whether libp2p's work competes with interpretation enough to need
  the `LocalSet` on a thread of its own.
- **Abort of a suspended action.**  What the action is told, and how its
  partial state is discarded.  Resolved in #213 PR 4c and PR 5: an abort
  wakes its reply and lock waits with an error, and releases the
  transaction's locks and buffered writes.
- **Results that arrive later.**  Once a REPL command or a GUI action can
  finish after other input has been handled, the interface needs a way to
  report its result asynchronously.
- **Fairness of wakeups.**  Waking oldest first matches wait-die; it should be
  checked that nothing else undoes that.  #213 PR 5 grants each released
  lock to its waiters oldest first; a stream of younger readers can still
  keep an older writer waiting, which is #345.  A single channel at least handles
  events in arrival order, with no random choice between sources.
