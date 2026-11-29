# 12 — Compute derived members on read inside a transaction

**Depends on:** 02, 06, 10, 11 (and therefore, transitively, 05 and 07–09),
#217 (vector clocks) and #294 (each `@test` and REPL statement in its own
transaction). Land #257 before or with this task: compute-on-read widens the
locks a failed code update leaks.
**Reference:** `cli-test-fixes` — `recompute_def_in_txn` (`manager/mod.rs`
~line 1022) is the piece to **salvage**. `propagate_in_txn` (~line 908),
`refresh_remote_cross_deps_in_txn` (~line 985) and the `propagate_in_txn` call
in `assign` (~line 730) are the pieces **not** to reproduce.

*Revised 2026-11-27 for #217, #294, and the
[sequential code updates design](../docs/design/sequential-code-updates.md).
Line numbers on `main` are as of `60d95e1`.*

## Rationale

A `def` is an eagerly evaluated, cached value, so a plain lookup inside a
transaction returns whatever the last committed propagation stored. Task 11
states the contract this breaks.

PR #189 solved it by **pushing**: `assign` walked the listener graph and
recomputed every dependent def into `txn.read_cache`. That was rejected. Its
entire durable product is cache entries and read locks — `recompute_def_in_txn`
writes to `txn.read_cache` and never to `txn.written`, so no def value is ever
committed by it, and commit (`commit_txn`) stores vars only. If the def is
never read, all of that work is discarded at commit. Worse, it is not cheap
work: a purely local write to `x`, where some `def y = x + remote.z` exists,
forces a network round trip and a remote read lock — per assignment, so once per
iteration of a loop.

**Pull instead.** Compute a def when it is read, under the transaction, from the
transaction's own view. Work and locks then scale with what the transaction
actually observes, and propagation is left to do what it is for: notifying
listeners outside the transaction.

The semantics this implements: inside a transaction, reading a def evaluates
its current code against the transaction's view, the "logically latest value"
of the draft semantics' client-transaction rule (§3.3.1). A cache is allowed
only if it always gives the same answer.

Four consequences worth stating, because they are the point:

- Unread defs cost nothing and lock nothing.
- A def spanning a touched service and an unavailable one no longer aborts a
  transaction that never reads it. Note *how*: by not doing the work, not by
  weakening serializability. Do not reintroduce `dep_cache` fallback to achieve
  this.
- Pull evaluates in dependency order by construction, so glitch-freedom stops
  depending on the listener graph and a `changed` flag.
- The reads of one transaction form one snapshot. Today `install_recomputed`
  can overwrite a def's stored value while a transaction waits on a remote
  read, so `a + remote.r + b` can combine an old `a` with a new `b` (found in
  #294's review). A def computed from read-locked inputs cannot change under
  the transaction.

Transactional and non-transactional reads can see different values of the same
def at the same moment: a transaction sees the logically latest value, while a
`watch` or a remote subscriber sees the propagated value, which may lag. That is
the difference between transactional semantics and non-transactional
propagation, and it is intended.

## Specification

### 1. Hook the read path

`Manager::lookup` (`manager/mod.rs:1390`) resolves a local member inside a
transaction in this order: the transaction's own buffered write
(`txn.written`, read through `BufferedWrite::read`), then `txn.read_cache`,
then the stored value under a read lock. Defs live in `vars` too, so it cannot
currently tell them apart.

Inside a transaction, when the member is a def (`service.defs.contains_key`):

1. **Take the read lock on the def member itself**, exactly as the current code
   does before returning a stored value — `(service_net_id, name)` recorded in
   `txn.locked`. Do not drop this step on the grounds that §2 locks the
   dependencies: an `update` transaction write-locks **defs as well as vars**
   (`runtime/update.rs:156-166` puts both `Decl::VarDecl` and `Decl::DefDecl`
   into the lock group's write set), so without it a concurrent update can
   replace the def's *expression* while this transaction is evaluating and
   memoising it. Locking dependencies protects the inputs; this protects the
   definition.
2. Serve from `txn.computed`, the transaction's memo of computed defs, if
   present (see §3 on what invalidates it).
3. Otherwise recompute it (§2), insert the result into `txn.computed` with
   the clock and Sources of §1a, and return it.

Once #293 lands, a def is never in `txn.written`, because an action cannot
write one. Until then, a def an action wrote is served from the buffer like
any written member, which is #293's bug, not this task's.

Read the def's code through one accessor that takes the transaction, for
example `Manager::def_code(service, def, txn)`, returning `service.defs[def]`
today. Do not read `service.defs` directly in the recompute. Unit I of the
[sequential code updates plan](../docs/plan/sequential-code-updates-plan.md)
makes that accessor return code staged by an update in progress (§6).

Outside a transaction, behaviour is unchanged: return the stored value. Since
#294 every `@test` and REPL statement runs in a transaction, but this path
still has other callers: `watch` evaluations, propagation, subscription
replies, and ordinary non-transactional remote reads (`remote_lookup` sends a
`LookupRequest` with `txn_id: None`, which `serve_request` answers through
`lookup_with_clock(…, None)`).

`remote_read_participant` already routes through `lookup`, so a participant
serving a transactional read of one of its defs gets this for free. Confirm with
`test_participant_transactional_read_sees_buffered_def`; do not add a second
path.

#### 1a. The clock and Sources of a computed def

A def has no clock dimension of its own. The pair a recompute returns is a
receipt for the value it computed, and it must be a pair that propagation's
batch check accepts, because initialization feeds it to that check (below).
So build it, and a def's first pair at initialization, with **one rule**
(`input_pairs`), over the def's **static inputs** (`graphs.inputs`), not just
the reads this evaluation made:

- an input the evaluation read contributes **the pair that read returned**,
  as recorded in the recompute's frame (below): for a local var, its snapshot
  pair; for a remote member, the pair in the lookup reply; for a def, its own
  receipt; for this transaction's buffered write, no clock and its own name
  as a Source;
- an input the evaluation did not read, such as one in a branch not taken,
  contributes the pair this transaction read or computed earlier, if any
  (`read_cache`, which keeps remote pairs only during initialization, or
  `computed`); else a local one contributes its current state
  (`vars[member].entry()`);
- a remote input neither read contributes no clock and makes the receipt's
  Sources unknown, without a network read. Do not use a `dep_cache` delivery
  for it: a delivery would give known Sources with a clock unrelated to
  anything this transaction read.

The receipt's clock is the join of those clocks and its Sources the union of
those Sources (`join_receipts`). Do not build it with `input_candidates`,
which serves propagation: for an unread remote input it returns any
`dep_cache` delivery. Do not apply `close_batch`'s rejection to the receipt
itself: the receipt only reports what the value is consistent with, and the
batch check happens where it is consumed.

Why the unread inputs count: with `def a = if s.flag then s.x else s.y;` and
`flag == true`, a receipt with only the reads made would have no clock for
`s.y` while `a`'s Sources include it. If `s.y` had been updated, a downstream
`def b = a + s.y;` would then fail `close_batch`, because `a` would appear
not to have caught up on `s.y`. Including `s.y`'s current state is sound: `a`'s
value is the same for any value of the branch it did not take, so it agrees
with `s.y`'s current value too.

The commit stamp covers what the transaction **read**, not the receipt. A
computed def's reads are recorded on their own: a local var's snapshot in
`read_cache`, a remote member's clock in `participant_history`
(`remote_lookup`). An unread input cannot affect the value, so its clock would
only make the stamp larger than the reads require, and a later batch check
would then wait for history the value never used. So `transaction_history`
does not join a def's receipt, and §3 memoises defs apart from `read_cache`.
The receipt includes unread inputs only to agree with the def's static
Sources, as above.

The receipt is consumed in two places:

- **A participant answering a transactional read of a def.**
  `remote_read_participant` returns the receipt through `lookup_with_clock`,
  and the originator merges its clock into `txn.participant_history`
  (`remote_lookup`, `manager/mod.rs:3057`). Without it, `x = remote.d + 1`
  would not carry the history of what `d` was computed from, which is the
  guarantee #262 added for statements. The reply carries one clock, so this
  also merges the clocks of `d`'s unread inputs: conservative, and tracked in
  #304. During initialization the originator also keeps the pair to seed the
  def that read it.
- **Service initialization.** Initialization evaluates each def as a
  recompute does, in a frame, and builds its first pair with `input_pairs`
  from that frame, then checks that the pairs form a batch (`is_batch`:
  `close_batch` with one candidate per input). An input that is a def
  contributes the receipt its read computed, not its stored pair, which can
  lag behind its inputs until propagation catches up: the stored pair would
  give a fresh value an old clock, or fail the batch check when the def's
  input is also read directly.

As with initialization today, the current state of an unread input is sampled
without a read lock, so an input updated between that sample and a later
locked read can still make a downstream batch check fail. That is today's
behavior, not a new failure; locking unread inputs would give up "unread
defs and branches lock nothing".

Record a recompute's reads in a frame on `Transaction`, pushed on entry and
popped on every exit. The frame maps each member read during the recompute
to the pair that read returned, remote reads included, so the rule above
builds the receipt from exactly what was read. The stack of frames is also
§4's in-progress set.

### 2. The recompute

Reuse the body of `recompute_def_in_txn` from the reference branch. It is most
of the work and each part of it is load-bearing:

- Evaluate with an **empty environment**, so every same-service dependency goes
  through `lookup` and takes a read lock. An earlier version seeded `env` from
  the service's members; `Expr::Variable` then resolves from `env` and never
  reaches `lookup`, which is the only thing that takes a lock. The members a
  derived value rests on are part of the transactional view it commits under, so
  under 2PL they must be held.
- **Pass `inputs: None`** to `eval_with_inputs`
  (`interpreter/evaluator.rs:109`). Since #217, propagation evaluates a def
  against a selected batch passed as `inputs`, and `lookup_input` answers a
  member from that batch before falling back to `lookup`. A batch answers
  without a read lock and from pairs delivered to the def, so a transactional
  recompute must never receive one. With `None`, every member read reaches
  `lookup`.

  This replaces the reference branch's `reactive_cache` handling, which #217
  removed. Because the batch is now a parameter rather than state on the
  `Manager`, an inbound `Update` that re-enters non-transactional propagation
  while this recompute awaits a remote read cannot leak its inputs into it, and
  there is nothing to save and restore.

  Memoisation is not lost: `lookup` serves from `txn.computed` (§3), which is
  transactional and rests on the locks its reads took.
- Distinguish two kinds of error from a recompute:
  - **An evaluation error** (a runtime error in the def's code) **aborts** the
    transaction. This holds even when the def has a stored value: a def whose
    last propagation failed keeps its old value outside transactions
    (propagation logs the failure), but a transaction that reads it fails
    rather than reading a value that does not follow from its view.
    Swallowing it would commit a state whose derived member does not follow
    from it.
  - **A transaction-control error** (`WaitOn`, `WaitDieAbort`) from a read
    inside the recompute **propagates unchanged** into the existing park and
    retry handling (task 06 for originators, parking for participants). It is
    not an evaluation failure and must not be turned into one. The one
    exception is a doomed transaction (§3c): there it becomes a terminal
    abort error, and the execution neither parks nor retries.

  Either way, §1a's read frame and §4's in-progress marker are popped on the
  way out, including when the error is `WaitOn` and the action parks.

Inside a transaction, then, a cross-service dependency is **always** read from
its owner under the shared transaction id. `remote_lookup` pre-registers the
owner in `txn.participants`, so `Commit`/`Abort` releases the read lock it takes.
`remote_lookup` does not cache the value outside initialization; the def's own
memo entry is what saves the round trip on a second read.

### 3. Memoisation and invalidation

Without memoisation, every read of a def costs one round trip per remote
dependency. Read locks make a remote read stable against *other* transactions,
so the cache in §1 is sound — with one exception, which is why `remote_lookup`
deliberately never caches: **this transaction's own composed action** can
write, on the owner, a member this transaction already read.

There is a second, entirely local version of the same problem, and it is the
common case: a transaction reads `def y = x + 1`, then writes `x`, then reads
`y` again. The write is buffered in `txn.written`, so a later read of `x` sees
it, but the memoised `y` from the first read is served unchanged and the
transaction sees a `y` that does not follow from its own `x`. Read-your-own-
writes, broken by the very cache that makes pull affordable.

Two rules apply to every invalidation below:

- **Only memoised defs are removed.** They live in `txn.computed`, apart from
  the var snapshots in `read_cache`. A var's snapshot is held under a read
  lock; removing it would not make a later read more current, and buffered
  writes live in `txn.written`, which invalidation never touches.
- **Removing an entry forgets no read.** `transaction_history` joins
  `read_cache`, not `computed` (§1a): the reads a def was computed from are
  recorded on their own, so removing its entry leaves them in the commit
  stamp.

#### 3a. Invalidate on local write

`assign` and `append_table_row`, inside a transaction, must **remove from
`txn.computed` every def transitively downstream of the member they wrote**,
after buffering the write. Both are synchronous since #294 and only buffer;
the walk keeps them that way.

Walk `service.listeners` from the written member, transitively, and drop each
def's entry. This is the "mark dirty" half of the pull design, and the
distinction from the eager approach we rejected is the whole point: this walk
**evaluates nothing, takes no locks, issues no network reads and cannot fail**.
It is a `HashMap::remove` per dependent. Do not recompute here; the next read
will, if there is one.

Transitivity is required (`z` derives from `y` derives from `x`), as is
following listeners into other services on this node.

#### 3b. Invalidate on composed action

A composed action can write, on another node, a member that a memoised def
here was computed from, directly or through nested composed actions further
down. Start conservatively: **after a successful composed action, remove every
memoised def entry**, following the two rules above (def entries only, and
removing one forgets no read). Var snapshots and accumulated history stay. A def read again afterwards is recomputed; unread
defs still cost nothing.

The **replay** branch from task 10 must do the same: when a replayed run
skips a composed action recorded in `composed_done`, it clears memoised def
entries exactly as the original run did after that action. Otherwise the
replay keeps entries the original run had dropped and serves stale values.

This replaces the reference branch's `touched_services` protocol and the new
response field, transaction set, validator and replay record that an earlier
draft of this spec reintroduced. They are not needed:

- Nested writes are already reported. `ActionResponse.writes` carries the
  participant's whole write set (`transaction_history`, which includes its own
  participants' writes), built in `Manager::dispatch_parked`, and
  `remote_action` merges it into `txn.participant_writes`. Every node sends
  it, so there is no "not reported" case to carry upward.
- Clearing every memoised def is correct without any of that information. It
  costs recomputation of defs read again after a composed action, which
  already costs a round trip itself.

If profiling later shows that recomputation matters, a more precise
invalidation can seed §3a's walk from the members in `ActionResponse.writes`:
memoised defs whose `graphs.cross_deps` name a written member, and everything
downstream of them. Do that as a separate change, from the existing field,
not with a new protocol.

This transaction's own buffered writes cannot be evicted: since #294 they live
only in `txn.written`, which `lookup` checks before its caches, and
invalidation removes memoised defs only. Test 7 keeps that true.

Clear the memo where `remote_action` claims the action's dispatch position,
before it sends: that one place covers both the original dispatch and a
replay that skips a completed one, and nothing reads under the transaction
until the action returns.

#### 3c. A participant invalidates on its own requests

§3a and §3b both run on the node that writes or composes, and neither can reach
a **participant's** `pending_txns[tid].computed`. That memo has the mirror
problem: with `def b.y = a.x` on B and the transaction originating at A, A reads
`b.y`, writes `x`, reads `b.y` again — and B serves the `y` it memoised from the
pre-write `x`.

A participant can only act on the one event it sees, so: **when a request
arrives under a transaction id already in `pending_txns`, forget the memo
before running it.** `checkout_transaction`, which every such request goes
through, clears `computed`. Defs derived only from this node's members could
stay, since their inputs are read-locked by this transaction and this node's
own writes invalidate them through §3a, but recomputing them costs no round
trip, so keeping them is not worth a walk.

A parked participant action needs nothing more: its replay checks the
transaction out again, so it starts with an empty memo, and anything it
memoises reflects the composed actions the parked run completed, whose
effects are already buffered on the other nodes.

That is sufficient whenever the writer is another *participant* — its buffered
write is in its own `pending_txns` entry and the forced re-read finds it.

⚠️ **It does not cover a read-back into a transaction that is running on
the node it reads from.** A node's transaction state is out of `pending_txns`
while it runs there: the originator's live transaction is a local in
`execute_transaction` and never enters the map, and
`execute_action_participant` and `remote_read_participant` remove a
participant's transaction from the map for as long as they run. Such a
transaction is usually waiting on a reply from the very node that reads back.

**What happens today.** While a node waits on a reply (`send_and_await_reply`
dispatches through `dispatch_events(false)`), it queues incoming
`LookupRequest`, `ActionRequest`, `Commit` and `Abort` messages until the wait
ends (`manager/mod.rs`, since commit `4bc7816`). A read-back for the waiting
transaction is never served: the requester waits for a reply that cannot come
until its own reply arrives, and both sides fail when `REPLY_TIMEOUT` (15s)
expires. Nothing stale is read, but the failure is slow and its message says
only that a reply timed out. Today this needs an action composed back onto
the waiting node, for example `client → A → B` where B's action reads `a.x`.

**What compute-on-read adds.** Today a participant answers a read of its def
with the stored value. After this task it recomputes the def, so a def on B
whose inputs include a member of A becomes a read-back whenever A reads it
inside a transaction: an `@test` on A asserting on B's `def d = a.x + 1`
would wait until the timeout, where today it returns `d`'s stored value.

**Rule for this task: reject such read-backs and unwind promptly.** Track
counted registrations per transaction id on this node (for example,
`Manager::running_txns: HashMap<TxnId, usize>`) for **every execution that
holds a transaction outside `pending_txns` across an await**. Today that is:

- an originator in `execute_transaction`;
- a participant in `execute_action_participant` or `remote_read_participant`;
- service initialization in `create_service`, whose transaction awaits
  remote lookups while initializers run;
- `handle_lock_request`, which takes a participant's transaction out of the
  map while `acquire_lock_group_internal` awaits other nodes;
- abort cleanup: `abort_participants`, including when called from
  `abort_participant` (which takes the transaction out of the map while it
  forwards the abort to sub-participants) and from a commit-clock failure;
- a code update (`update::Transaction::apply`), whose lock transaction
  awaits remote reads before installing the staged changes.

Rather than add a registration at each of these by hand, route them through
one checkout helper that takes the transaction (from `pending_txns`, or new),
registers it, and returns a value that unregisters when the transaction is
put back or dropped, with an explicit exit at the commit boundary below.
A future path that runs a transaction outside the map
then cannot forget to register. Audit for others by searching for
`pending_txns.remove` and `Transaction::new`. Commit paths (`commit_txn`,
`commit_participant`) are deliberately not registered; see "The commit
boundary" below. When `dispatch_events(false)`
would queue a `LookupRequest` or `ActionRequest` whose `txn_id` has a
registration, reply at once with an error naming the transaction and saying
that a read-back into a running transaction is not supported until #213. Requests
for other transactions are queued as before. Rejecting the request must also
let the original operation return the named error and complete abort cleanup
without waiting for `REPLY_TIMEOUT`, assuming responsive peers.

**Lock requests are the exception.** An eager `LockRequest` may reenter a
running transaction without executing its code, so it is served rather than
rejected. Its reservations and participant relationships stay owned by that
running transaction and join its eventual park, commit or abort; they must
not be left in an independent `pending_txns` entry, which the running
execution would overwrite or overlook. Lock acquisition is reentrant by
transaction id, so a nested request can "acquire" keys the running
execution already holds. It must record and release only the reservations
it newly acquired: when a nested request parks or fails, releasing by
transaction id would otherwise free the running execution's own locks while
it is still running. Once an abort is accepted or cleanup begins, reject
further lock requests for that attempt.

**Rejection must not create an abort wait cycle.**
An immediate error reply alone does not meet that contract. In `A → B → A`,
B pre-registers A in `txn.participants` before sending its read-back. On
failure, `discard_failed_participant_txn` awaits `abort_participants` before
returning B's error to A. B therefore sends A an `Abort` and waits for its
acknowledgement, while A still queues `Abort` until B's original reply
arrives. The operation can still time out despite the immediate rejection.

**Mechanism, validated by a spike: a node never queues an `Abort` for a
transaction it is running.**

Aborts can reach a waiting node by routes other than the request it
rejected, so the cycle must be broken where it closes, at the waiting node,
not by the requester. Two examples, where A is running the transaction and
waiting:

- **An earlier participant relationship.** B read from A earlier, while A
  was idle between requests, so A is in B's `txn.participants`. In
  `A → B → C → A`, C's read-back is rejected. When C's error reaches B, B's
  failure path aborts its participants, including A, though B never saw the
  rejection.
- **Abort forwarding.** `abort_participant` forwards an abort to the
  aborted node's own participants and awaits each acknowledgement, so a node
  with an earlier relationship to A forwards an abort to A. Concretely, under
  one transaction:
  1. The originator calls D, which reads A. Both return; D keeps A in its
     participant set.
  2. The originator then calls A, which calls B. B calls D successfully, then
     attempts a read-back into A.
  3. A rejects the read-back. B's failure path aborts its participants,
     including D.
  4. D forwards the abort to A and awaits the acknowledgement. A is waiting
     for B, B for D, and D for A.

  The same happens during A's own failure cleanup: A aborts B, B forwards the
  abort back to A, and A is waiting for B's acknowledgement.

A set of nodes that each requester skips cannot cover these, because the
nodes that send the abort never saw the rejection.

The rule:

- **Acknowledge at once and doom the transaction.** When `dispatch_events`
  receives an `Abort` whose `txn_id` has a registration on this node (an
  execution is running it, including during that execution's asynchronous
  failure cleanup), reply with the acknowledgement immediately and record the
  id as doomed (for example `Manager::doomed_txns: HashSet<TxnId>`), instead
  of queuing the message.
- **A doomed execution fails and cleans up through its normal path.** The
  running execution checks the doomed set when its wait returns and before it
  commits or returns success. If its pending call failed with a terminal
  error, it keeps that error unchanged, including a typed rejection, so the
  rejection still reaches the originator as itself. `WaitOn` and
  `WaitDieAbort` are parking/retry outcomes, not terminal errors: when doomed,
  replace either with a terminal abort error rather than parking or retrying
  the execution. If its pending call succeeded, it also fails with a terminal
  abort error, so its work cannot commit. Its failure path releases its
  locks and aborts its participants as for any failed transaction. Clear the
  doomed mark when the id's last registration on this node exits.
- **Check for doom before choosing the outcome.** If the execution has
  already chosen to discard its attempt and retry under a fresh transaction
  id, an abort forwarded back during that attempt's cleanup does not cancel
  the retry; the old attempt still cannot commit. An abort received before
  the outcome is chosen remains terminal. Parking under the same id is
  different: recheck after any asynchronous cleanup before keeping that
  attempt for resumption.
- **The commit boundary.** Every registered execution checks the doomed mark
  and exits its execution registration before crossing its commit boundary,
  with no await between the check and that transition. For the originator
  and service initialization, this is immediately before `commit_txn`. For
  a code update, it is immediately before `update::Transaction::commit`
  installs the staged declarations and values. The update stays unregistered
  during subsequent graph installation, propagation, and remote forwarding;
  these steps cannot promise to undo the installed changes. A read-back into
  the updating node while it forwards to remote owners is therefore queued
  and times out as it does today; serving or rejecting it belongs with remote
  participation in updates (unit J of the sequential code updates plan). Commit paths
  (`commit_txn`, `commit_participant`) are not registered, so an `Abort` that
  arrives during commit keeps today's handling. That is deliberate:
  `commit_stamped` installs local writes before it awaits participant commits,
  so a doomed check there could not undo them. Abort cleanup after a failed
  commit-clock calculation still registers through `abort_participants`.
  Failures during commit remain #191's; this task does not resolve them.
- **Why that is safe.** An `Abort` for a transaction means some part of it
  failed. Errors cannot be caught in the language, and a failing participant
  reports its error up the call chain, so the transaction as a whole fails
  and the originator does not commit it. A wait-die retry runs under a new
  attempt id (`TxnId::retry`), so aborts of an earlier attempt never match
  it. Acknowledging early therefore never lets an executing transaction's
  work commit; an `Abort` after the commit boundary is handled as today.
- **What the acknowledgement promises.** For a running execution, an early
  acknowledgement means the abort is accepted and the execution will not
  commit. It does not mean its locks are already released: they are released
  when the execution's current wait returns. This task guarantees prompt
  unwinding only for read-back rejection chains and abort-forwarding cycles,
  where the wait returns as soon as the failing chain replies. Other waits
  can last longer. If the doomed node is waiting on a child parked on another
  transaction's lock, it stays in that wait until the lock is released, and
  `WaitParked` keepalives can extend the wait; an abort caused by an upstream
  timeout is one way that case arises. That is no worse than today, where the
  same `Abort` is queued until the same wait returns and its sender also
  blocks until its own timeout. Prompt cancellation of an arbitrary wait,
  and its cleanup obligations, is #213's suspendable-task work; do not infer
  it from the doomed mark or from unregistering when a future is dropped.
- **Rejected requests still fail fast.** A `LookupRequest` or `ActionRequest`
  for a registered id is still answered at once with the typed rejection
  error, an `EvalError` variant with a display prefix that `remote_error`
  recognizes (as it does for `WaitDieAbort`). The error names the
  transaction and the rejecting node in its text and is forwarded unchanged
  up the chain, for a clear message. Cleanup does not depend on who
  rejected, so no node needs to preserve or act on that identity.
- **Aborts stay idempotent.** A node that has already discarded the
  transaction acknowledges and does nothing, as today.

Nothing here adds a message. A spike (branch `task12-abort-spike`) built
the mechanism, about 170 production lines with no new messages or
transaction fields, and tested it on real nodes over real network
connections: lookup and action read-backs, a longer chain, an earlier
participant relationship, the four-step forwarded-abort sequence above, and
an abort cycle between idle participants with no read-back at all. Each
failed operation completed with its cleanup in 0.13–0.36s, with writes
discarded, locks released, no participant state left behind, and a later
transaction able to write. It also showed that a doomed execution does not
always unwind promptly (the parked-child case above), which is why the
contract is the narrower one stated there, and it led to the commit boundary.
If implementation finds a path the contract does not cover, revisit the
split with #213 rather than extending this slice.

Commit forwarding may have the analogous cycle: `commit_participant` takes
the transaction out of the map and awaits each forwarded `Commit`, and a
`Commit` arriving meanwhile is queued, so two participants with mutual
participant relationships could wait on each other until `REPLY_TIMEOUT`.
That would be an existing problem on main, independent of read-backs, and is
outside this task; it is to be confirmed and tracked separately.

Keep membership correct on every exit: success, failure, and parking (a
parked participant's transaction goes back into `pending_txns`). Keep the
registration through asynchronous failure cleanup, while the execution still
holds its transaction outside the map; PR #300's participant exit calls
currently precede that cleanup and cannot carry over unchanged. If nested
executions use the same id, each releases only its own registration, and the
id remains registered until the last one leaves. This lifecycle invariant
does not enable nested requests through the dispatcher. Prefer a guard that
also unregisters when its future is dropped, in preparation for #213's
cancellable tasks. Unregistering alone does not make cancellation safe:
releasing transaction locks and aborting participants are separate obligations.

This is a deliberate, visible limitation until #213: a transactional read of
a cross-node def whose inputs include a member of the reading node fails with
this error, instead of returning a stored value that may not follow from the
transaction's view.

**Serving read-backs is #213's work.** Once a waiting execution is suspended
rather than blocking the node, a read-back can be served while the
transaction runs. It must then still not read around that transaction's
buffered writes, so #213 needs one of:

- making the running transaction's state reachable by id, so the read-back
  sees its writes;
- or a finer guard that allows read-backs which reach no buffered write and
  rejects those that do. PR #300 prototyped this: a stack of registrations per
  transaction id, each seeded from the writes already buffered, recording
  each later write, and popped only by its own execution, with the check in
  `lookup` consulting only enclosing registrations.

Either approach must preserve transaction state and establish who owns
commit/abort cleanup. The finer guard alone does not do this: a nested
execution can insert its transaction into `pending_txns`, only for the
enclosing participant to overwrite that entry when it returns, losing the
nested execution's lock and read bookkeeping. Shared or explicitly merged
state must retain buffered writes, locks, read snapshots, accumulated history,
and participant membership. Preserve PR #300's prototype for reference, but
do not treat it as sufficient to enable read-backs under #213.

Since #294 every `@test` and REPL statement is an originator transaction, so
the limitation is reachable from ordinary code. The implementation PR records
it in `meerkat/tests/README.md` next to task 11's scenarios: inside a
transaction, reading a def on another node whose inputs include a member of
the reading node, or composing an action back onto it, fails with an error
until #213.

### 4. Cycle detection

Push terminated cascades with `recompute_def_in_txn`'s `changed` return value.
Pull recurses instead, so a cyclic def is infinite recursion rather than a
terminating fixpoint.

The stack of §1a's frames is the in-progress set: each names its def, and is
pushed before evaluation and popped after. Re-entering a def already in
progress is an `EvalError` naming the def.

**Put the set on `Transaction`, not on `Manager`.** A recompute awaits remote
reads, and `send_and_await_reply` pumps network events while it waits, so a
second transaction can begin evaluating the same def on this node while the
first is suspended. A manager-wide set would report that as a cycle — a
spurious, load-dependent failure on a perfectly acyclic program. `Transaction`
already owns the rest of the per-transaction evaluation state (`read_cache`,
`locked`, `written`), and this belongs with it.

Leave the set on every exit from the recompute, including an evaluation
error and a `WaitOn` that parks the action (§2); a marker left behind would
make the next read of that def report a cycle.

This is a new failure mode, not a ported one; give it its own test.

### 5. Do not reintroduce

- `propagate_in_txn`
- `refresh_remote_cross_deps_in_txn`
- the `propagate_in_txn` call in `assign` — `assign` buffers the write into
  `txn.written`, then runs §3a's invalidation walk, and nothing more. No
  recompute, no lock beyond the write lock, no network read happens in
  `assign`
- the `touched_services` protocol (`ActionResponse.touched_services`,
  `Transaction.remote_writes`, `touched_services_for_txn`,
  `validate_touched_services`). §3b clears memoised defs instead, and
  `ActionResponse.writes` already reports nested writes.
- a propagation batch (`inputs`) passed to a transactional recompute (§2).

The non-transactional path is unchanged: defs remain stored values, and
commit-time `propagate` still recomputes and still notifies remote listeners.
Push outside a transaction, pull inside, is a deliberate asymmetry — say so in
the code, because the reference branch's parallel `propagate`/`propagate_in_txn`
naming will otherwise invite someone to restore the symmetry.

### 6. Code updates

Under the sequential code updates design, an update's var steps buffer their
values in the transaction's ordinary write buffer. Compute-on-read therefore
covers an unchanged def read during an update with no update-specific hook:
§3a invalidates it when a step writes one of its inputs. This replaces the
requirement, from #266's review, that compute-on-read treat
`Transaction::staged` as the transaction's writes; `Transaction::staged` exists
only on #266's branch, which was closed.

Defs that an update adds or replaces are unit I of the plan, not this task.
Unit I uses §1's code accessor to read staged code, and the same recompute for
the evaluation of each declared def before commit. This task only has to leave
those two hooks in place.

## Tests

1. **Un-ignore everything task 11 ignored.** That suite is the acceptance
   criterion: `test_local_def_chain_refreshed_within_transaction`,
   `test_aborted_txn_leaves_def_unchanged`,
   `test_def_over_another_service_refreshed_within_transaction`,
   `test_participant_transactional_read_sees_buffered_def`,
   `test_failed_recompute_aborts_the_transaction`,
   `test_remote_dependency_is_never_served_from_dep_cache`,
   `test_uncached_cross_service_dependency_is_read_under_the_transaction` and
   `test_recompute_in_txn_read_locks_same_service_dependencies`, all in
   `meerkat-lib/tests/txn_reactivity_test.rs`. The last two and
   `test_remote_dependency_is_never_served_from_dep_cache` most directly
   constrain this design.
2. **The test task 10 could not land stays unlanded.** §3b is pure cache
   removal and cannot park, so nothing here reintroduces a park *after* a
   successful dispatch within the same `do`. Do not manufacture one to land
   `test_a_park_inside_the_do_statement_does_not_re_send_the_child_action`; say
   in the PR that it is still uncovered.
3. **New — read, write, read again.** With `def y = x + 1`: read `y`, write
   `x`, read `y` again in one transaction; the second read reflects the write.
   This is the test for §3a, and it is the one that fails if memoisation is
   added without local invalidation. Add the transitive form too (`z` over `y`
   over `x`), because a non-transitive walk passes the two-level case. Since
   #294, also cover it from a `@test` block: a `for` loop is one statement and
   one transaction.
4. **New — cycle detection:** a cyclic def read inside a transaction returns an
   error naming the def, and does not hang or overflow the stack.
5. **New — memoisation:** a def with a remote dependency, read twice in one
   transaction, issues one remote lookup.
6. **New — invalidation on a composed action:** the same def, read before and
   after a composed action that writes its remote dependency, returns the
   updated value on the second read. This is the test for §3b. Include the
   transitive form (`def y = remote.x`, `def z = y + 1`, read `z` first), and
   check that var snapshots and the transaction's accumulated history survive
   the clearing. (A participant that parks and replays starts its replay with
   an empty memo, §3c, so the replay needs no case of its own.)
7. **New — a composed action does not evict this transaction's own writes.**
   Write a local member, compose an action, then read that member back; it must
   still be the buffered value. Since #294 this holds by construction; the test
   keeps it so.
8. **New — nested writes.** In a `client -> mid -> rc` chain where only `rc`
   is written, a `client` def over `rc`, read before and after the composed
   action, sees the new value on the second read.
9. **New — §3c.** A participant's def over a *second participant's* var, read
   before and after a composed action that writes it, sees the new value. A
   read-back into a transaction running on the node it reads from makes the
   original operation fail promptly (well under `REPLY_TIMEOUT`) with the
   error naming the transaction, in both forms: an `@test` on A asserting on B's
   `def d = a.x + 1`; and, in `client → A → B`, B's action reading `a.x` while
   A's action is still running. Exercise the actual network dispatch and
   participant abort paths, not only the immediate rejection reply. Verify
   cleanup completes, buffered writes are discarded, and a subsequent
   transaction can acquire the affected locks. Include earlier participant
   work and a downstream participant so rejection cannot silently abandon
   their state. Cover `A → B → A` and `A → B → C → A`, and the indirect
   routes: B with an earlier read from A (so A is in B's participants) when
   C's read-back is rejected; a node with an earlier relationship to A
   forwarding an abort to A; and A's own failure cleanup receiving an abort
   forwarded back to it. For nested lock requests, check that their reservations join the running
   transaction's park, commit or abort; that a nested request which parks or
   fails while covering a key the running execution already holds leaves that
   key held; that lock requests are rejected once abort is accepted; and that
   an abort reflected during a fresh-id retry's cleanup does not cancel the
   retry or cause a second abort round. Include the four-step sequence from §3c as a named
   acceptance test: the originator calls D, which reads A; the originator
   then calls A, which calls B; B calls D, then reads back into A; A rejects,
   and B's abort of D is forwarded to A. In each, no wait reaches
   `REPLY_TIMEOUT`, the running
   node acknowledges the `Abort` at once, its execution fails and releases its
   state (including earlier work under the same id), and a later transaction
   can take the affected locks. Also check that a doomed execution whose
   pending call returns success still fails rather than committing, and that
   the doomed mark is cleared after the id's last registration exits. A
   doomed execution whose pending call failed with the typed rejection
   reports that rejection, not an abort error. A doomed execution returning
   `WaitOn` or `WaitDieAbort` instead takes terminal cleanup and cannot park
   or retry. Cover read-backs into the other
   registered paths: a peer's def computed while `create_service` awaits a
   remote lookup, and a request arriving while `handle_lock_request` or abort
   cleanup holds the transaction (the composed-action forms can land in the
   first slice; the def forms follow with compute-on-read). Include an abort
   cycle between idle participants with no read-back, and that dropping a
   registered future removes its registration (but not its locks). At the
   commit boundary, check that an `Abort` arriving after the originator has
   entered `commit_txn` is handled as today and cannot roll back installed
   writes. Cover the registration boundary for service initialization and
   code updates too: an abort observed before the boundary prevents commit,
   and the execution registration is absent during post-boundary awaits.
   As a documented limitation rather than an acceptance test, cover
   the parked-child case: the doomed execution acknowledges at once, does not
   commit when the child's success arrives, and cleans up only once the
   child's lock is released. The composed-action case can land in the first slice; the
   def case follows with compute-on-read. A request for a *different*
   transaction arriving during the wait is still queued and served afterwards.
   Check registrations through success, failure (including asynchronous
   cleanup), and parking, plus guard drop if implemented. A nested
   registration's exit must leave the enclosing one present; after the last
   exit, a later request for the same id is no longer rejected by this guard.
10. `meerkat/tests/s1.mkt` still passes. It has passed since PR #201 made each
    `do` in an `@test` its own transaction, so it no longer exercises
    read-your-own-writes and is only a regression check. Tests 1 and 3 are
    the ones that show compute-on-read working.
11. **New — a participant's read of a def locks the def's inputs.** A
    transactional read of a def on another node read-locks, on that node, the
    inputs the def was computed from, and `Commit` or `Abort` releases them.
    (Carried over from #266's review.)
12. **New — two nodes, §3b through the transaction's own lookup.** Write through
    a remote action, then read the remote def through the transaction's own
    `lookup` in the same transaction, and see the write. Deferred from #229's
    review, whose participant test calls `remote_read_participant` directly.
13. **New — one snapshot under a concurrent delivery.** A transaction evaluates
    `a + remote.r + b`, where `a` and `b` are local defs over a shared remote
    source, and a delivery for that source arrives while it waits on
    `remote.r`. The result combines `a` and `b` from the same snapshot.
14. **New — history through a def (§1a).** `x = d + 1`, with `d` a local def over
    `u`, gives `x` a clock that includes `u`'s history; the same with a remote
    `d` includes the history of what the owner computed `d` from. And a
    memoised def invalidated by a later write still leaves its inputs' history
    in the commit stamp. An input of a local `d` in a branch not taken is not in
    the stamp.
15. **New — initialization.** A service whose def `b` reads an earlier def `a`
    initializes, with the same Sources for `b` as before this task. Cover:
    - an unconditional chain;
    - `a` choosing between local `x` and `y` with a condition, one branch not
      taken: both stay in `b`'s Sources;
    - the case where the untaken input is also read directly downstream and
      has an advanced clock: with an existing service `s` where
      `flag == true` and `s.y` has been updated, a new service declaring
      `def a = if s.flag then s.x else s.y;` and `def b = a + s.y;`
      initializes `b` without a batch error;
    - `a` choosing between a local input and a remote one, with the remote
      branch not taken: `b`'s Sources stay unknown, as today.
16. **New — tables.** A def that folds over a table sees rows inserted earlier
    in the same transaction (`BufferedWrite::Append`), including in a `for`
    loop in a `@test` block.
17. **New — a def that fails is not read stale.** A def whose last propagation
    failed keeps its old stored value; a transaction that reads it aborts with
    the evaluation error instead of returning that value.
18. **New — waiting inside a recompute.** A recompute that meets a held lock
    returns `WaitOn` (or `WaitDieAbort`) unchanged: an originator retries and a
    participant parks, rather than aborting with an evaluation error, and the
    read frame and in-progress marker are gone afterwards, so the retried or
    resumed read succeeds without a spurious cycle error.

## Notes

- Expect this PR to be large. It is the one place where that is the right
  answer: the mechanism has to change in one step, and everything it leans on
  has already landed.
- Performance to state in the PR description: first read of a def with N remote
  dependencies costs N round trips; subsequent reads in the same transaction
  cost nothing until a local write to one of its inputs or a composed action
  (which, for now, clears every memoised def). Reading a
  remote def read-locks the def and every input it reaches, on every node
  involved, which since #294 includes every `@test` assertion that reads one.
  That is the price of fully transactional semantics (the draft semantics
  accepts it in §3.3.1) and it was accepted deliberately.
- `meerkat/tests/README.md` describes current behavior, so this spec revision
  leaves it unchanged: its statement that a local def keeps its cached value
  until a loop commits stays true until task 12 lands. The implementation PR
  updates it: remove that limitation, record §3c's boundary, and state that a
  transaction reads a def's logically latest value while a `watch` shows the
  propagated one.
