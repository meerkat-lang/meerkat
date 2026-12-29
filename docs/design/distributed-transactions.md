# Distributed transactions

Status: design direction agreed on 2026-12-27, for review before
implementation. This describes intended behavior, not what the runtime does
today.

Related work: [#191](https://github.com/meerkat-lang/meerkat/issues/191),
[#180](https://github.com/meerkat-lang/meerkat/issues/180),
[#267](https://github.com/meerkat-lang/meerkat/issues/267),
[#390](https://github.com/meerkat-lang/meerkat/issues/390) (unit J),
[#54](https://github.com/meerkat-lang/meerkat/issues/54),
[#302](https://github.com/meerkat-lang/meerkat/issues/302),
[#295](https://github.com/meerkat-lang/meerkat/issues/295),
[#297](https://github.com/meerkat-lang/meerkat/issues/297),
[#372](https://github.com/meerkat-lang/meerkat/pull/372),
[#385](https://github.com/meerkat-lang/meerkat/issues/385),
[#397](https://github.com/meerkat-lang/meerkat/issues/397),
[#104](https://github.com/meerkat-lang/meerkat/issues/104),
[#166](https://github.com/meerkat-lang/meerkat/issues/166) and
[#343](https://github.com/meerkat-lang/meerkat/issues/343).

This document covers how data transactions and code updates commit across
nodes. It proposes one transaction layer for both, a decision protocol, how
that protocol extends to DVM boundaries, and the shape the in-memory design
needs so that durability can be added later without redesigning it. What a
code update means is specified in
[Sequential code updates](sequential-code-updates.md). This document supplies
the protocol that its "Remote participants" section leaves to #180.

## Summary

Transactions and code updates should eventually have all four ACID
properties. Today neither stays atomic across nodes when something fails, and
nothing is durable. #191 (a data transaction left partly committed when a
participant fails during commit) and #180 (a code update committed locally
first, then forwarded to remote owners) are two instances of one missing
piece: a decision phase that every participant reliably carries out.

The design is standard two-phase commit with presumed abort. Data writes and
code changes are buffered in the same per-transaction state and decided by
the same messages. The decision goes directly from the coordinator to every
participant (flat). A sub-coordinator at a DVM boundary is the planned
extension point (interposition). Durability is not implemented yet, but every
structure that exists after a participant votes is plain, serializable data,
so it can later be written to storage at the points the protocol needs.

## Decisions

1. **Standard mechanisms first.** Use two-phase commit, presumed abort and
   the usual optimizations. Depart from them only for a stated reason.
2. **One transaction layer for data and code.** A transaction's buffered
   state at a node holds data writes and code changes. Prepare, vote,
   decision, delivery and recovery are written once ("The shared transaction
   layer").
3. **Owners evaluate their own steps of a code update.** The owner of each
   service evaluates that service's steps as a participant and buffers the
   results. Reads during the update are answered from that buffered state
   ("Code updates as prepare work").
4. **A participant's commit cannot fail.** Every check runs before the
   participant votes, and the locks it holds keep the checks valid until the
   decision. Checks that read code on other nodes are protected by definition
   read locks ("Commit cannot fail").
5. **Every transaction ends with an explicit `Prepare`.** Execution ends,
   the participant set is frozen, and `Prepare` collects votes. Code updates
   first run a finalization phase, because their final checks and final def
   evaluations need the state after the last step. A one-participant
   shortcut is deferred ("Code updates as prepare work", "Implicit votes and
   an explicit prepare", "Alternatives considered").
6. **Participants are discovered as the transaction runs** and reported
   upward with each reply ("Discovering participants"). A participant that
   is never reported, or never hears the decision, asks the coordinator
   ("The decision as an obligation").
7. **The decision is delivered flat,** and the coordinator retries until
   every participant acknowledges it ("The decision protocol").
8. **Interposition is the extension point for DVM boundaries** ("DVM
   boundaries").
9. **Design for durability now, implement it later** ("Designing for
   durability").
10. **Disconnected operation is staged:** first only local services are
    writable offline, then CRDTs, then possibly more ("Browser and
    local-first nodes").

## Where things stand

**Data transactions.** An `ActionRequest` or `LookupRequest` carrying a
`txn_id` leaves the participant holding locks and buffered writes. A
successful `ActionResponse` is its vote. The originator then sends `Commit`
(carrying the transaction's clock) or `Abort`. Each participant forwards the
decision to the nodes it called itself (`decide` in
`meerkat-lib/src/runtime/exec/commit.rs`), so the decision travels down the
call tree. Each decision is sent once, to one participant after another, and
never retried. Nothing expires a participant's held transaction. #191
describes the result: a participant that misses its `Commit` leaves the
transaction partly applied, and once locks are released, other transactions
can read that state.

**Code updates.** `try_apply` in `meerkat-lib/src/runtime/update.rs` takes
locks under a `TxnId` (with `LockRequest` for remote services), evaluates
every initializer on the updating node, and installs and commits the update
locally. Only then does it send `UpdateServiceRequest`, as source text, to
each remote owner. The owner (`admit_update`) joins the transaction id, then
installs and commits the update on its own. Remote owners never vote, so a
failure or refusal there leaves services on different versions (#180). A
remote owner also can't serve the update's staged state to reads during the
update (#267, piece 3).

The code-update path already shares `TxnId`, the lock manager, wait-die,
`LockRequest`, and `Commit`/`Abort` for participants that only hold locks.
What it lacks is a way to prepare a code change at a remote owner, and
reliable delivery of the decision.

## Goals and scope

- **Now:** atomicity, consistency and isolation while the coordinator stays
  alive. This covers a participant that refuses, is slow or unreachable, or
  restarts before voting, and a network that drops a decision or its
  acknowledgement. A participant that restarts after voting yes loses its
  prepared writes and locks. Other participants may already have committed,
  so atomicity can't be kept. Until durable prepared state exists, that case
  is detected and reported as a fault (an **unknown** reply to `Commit`), not
  recovered. Because every participant votes only at `Prepare`, a restart
  at any point during execution is a restart before voting.
- **Designed for, built later:** durability. A node can restart, restore its
  state from storage and continue, including a coordinator that restarts
  partway through delivering a decision.
- **Out of scope:**
  - commit that never blocks (a coordinator replicated by consensus, as in
    Spanner);
  - trust and authorization policy across DVM boundaries (#343);
  - writes to shared state while disconnected.

## The shared transaction layer

### Write sets with kinds

A transaction's buffered state at a node, today `Transaction::written`,
becomes a set of staged writes, each of one kind:

- a value written to a var (`BufferedWrite::Set` today);
- rows appended to a table (`BufferedWrite::Append` today);
- staged code: member bindings, types and dependency graphs for a service.

Commit applies every kind. Reads inside the transaction see every kind. A
read of a var sees the staged value, and a read of a def computes it from the
staged code and values (task 12's compute-on-read). A read from another node
during a code update's steps or finalization sees staged bindings, types and
code as well as staged values, so per-step and final checks run against the
update's view. Aborting discards every kind.

Once data and code share a transaction, an `atomic` block that mixes data
actions and code updates (#297) needs no extra protocol. Neither does a
migration that reads an old var and writes a new one.

### Code updates as prepare work

The coordinator executes the update's steps in source order. Each step on a
remote service goes to that service's owner as a request that joins the
transaction. The owner evaluates its steps, buffers the staged values and
code in its transaction, and replies. A later step, on any node, sees every
earlier step. A sequence that visits owner A, then B, then A again works the
same way as a data transaction that calls back into a node it has already
called.

**Finalization, then prepare.** No reply to work is a vote: every
transaction votes at an explicit `Prepare`. Code updates need one more phase
before it. [Sequential code updates](sequential-code-updates.md) requires
work that needs the update's final view, after every step on every node:
- each def the update introduces or replaces, and whose binding survives to
  the final view, is evaluated against that view, and the update aborts if
  that fails ("A def step"). A def that a later step replaces again, or turns
  into a var, isn't evaluated in its earlier form;
- the final state is validated ("Final state"), including that dependency
  graphs stay complete and acyclic.

A later step on another node can change the inputs of an earlier owner's
def, so this work can't run with the owner's own steps. It runs in a
**finalization** phase, kept separate from the vote, in the manner of the
phase in which System.Transactions lets participants still do work before
enlistment closes:

1. **Finalize.** After the last step, the coordinator sends `Finalize` to
   every owner and voting dependent ("Discovering participants"), in
   parallel. Each runs its final evaluations and checks against the final
   view. Participants stay Active throughout, so a final evaluation on one
   owner may read through another, taking locks and adding participants, as
   any execution may. Finalization writes nothing that another node's view
   can see, because final def values go into the owner's own buffer, so the
   order in which owners finalize doesn't matter. Each reply reports the
   participants it added. A participant first reached here has no steps to
   finalize. If an owner's checks fail, the coordinator aborts.
2. **Freeze.** Once every `Finalize` has been answered, execution of the
   transaction is over and its participant set is fixed. A participant
   refuses any later request to do work under the transaction. Before the
   coordinator decides, a refusal makes it abort. After it has decided
   commit, a refusal changes nothing: the recorded outcome stands, and a
   Prepared participant never aborts on its own.
3. **Prepare.** The coordinator sends `Prepare` to every participant in
   the frozen set, in parallel. Prepare does no work: it turns an idle
   Active participant into a Prepared one (and, with durability, saves its
   prepared record), and the participant votes. After that vote its commit
   cannot fail. A participant votes no if it holds no Active state for the
   transaction, because it restarted and lost its work or already aborted.
   It also votes no if an execution under the transaction is still running
   there, rather than prepare part of one, as `begin_participant_commit`
   already does. The decision table gives the reply to a repeated `Prepare`.
   Each reply carries the participant's incarnation ("Requirements on the
   in-memory design now"). Because the set is frozen, every vote follows
   that participant's last work, and the read-only optimization ("Presumed
   abort") is safe: no final evaluation can still need a lock that a
   read-only participant releases.

A data transaction has no finalization. Its execution ends when the
originator's action returns. The same freeze then applies, and the
coordinator sends `Prepare` to every participant. With no remote
participant, it just commits locally. A data participant stays Active until
`Prepare`, so data and code share one move from Active to Prepared.

Two rules keep late work out before `Prepare` arrives. A work request that
fails or times out aborts the transaction, so every work request either got
its reply before execution ended or the transaction aborted. A participant
answers a repeated request id under a transaction with the reply it
recorded, and doesn't execute it again, so a duplicate can't add writes.
Request ids stay unique across restarts through incarnations (#397).

**Clocks for finalized def values.** A def value computed during
finalization is installed at commit with the clock it would have had if
propagation had computed it. That clock is the merge of the clocks of the
inputs it read, where an input the transaction writes counts at `V_new`. Its
retained inputs (`dep_cache`) are set from the same reads. Otherwise its
value and history would disagree, and the glitch-freedom check (§7.3) could
stall or accept a mixture when the owners of its inputs propagate
`(value, V_new)`.

This also removes the interim exception in sequential code updates
("Atomicity and failure"). A new def whose inputs depend on the update's
changes on another node gets its value before commit rather than after, so
holding a committed update until its new defs have first values is no longer
needed for that case.

The request carries structured steps rather than source text, as unit J of
the [sequential code updates plan](../plan/sequential-code-updates-plan.md)
proposes. The same representation is reused for storage ("Requirements on
the in-memory design now").

Version fencing of delivered values (#295) stays specific to code updates
and happens after commit, during propagation.

### Commit cannot fail

A participant that voted yes must commit whatever happens. Today a code
update runs the static checks and `check_graphs` again when it installs
(`install` in `update.rs`), because another update or a new service may have
committed while its initializers waited ([Design for code
updates](code-updates.md), "Coordination"). Under this design those checks
run during finalization, before any vote. Locks held from then until the
decision guarantee that nothing the checks read can change in between.

Locking on one node is not enough. The draft semantics (§6, after Theorem 8)
gives the example: two patches `f := g` and `g := f`, each acyclic on its own,
whose merge is cyclic. When `f` and `g` live on different nodes, a per-node
lock doesn't order the two updates. The check of `f := g` reads `g`'s code and
the code it depends on in turn. The semantics' answer (§3.3.1), which
[Sequential code updates](sequential-code-updates.md) adopts ("Locks"), is
to protect definition reads as well as value reads:

- An update write-locks each member it declares, as today.
- A final check takes **definition read locks** on the declarations it
  reads, on whichever node they live. In the example, the check of `f := g`
  read-locks `g`'s definition, which conflicts with the other update's write
  lock on `g`. Wait-die then orders the two updates.

A per-node **code lock** remains a possible simplification for state local
to one node that has no member to lock, such as service creation. Code
updates and service creation take it; data transactions never do.
Implementation settles exactly which locks the checks need. The requirement
is that every input to the final checks is covered by a lock held
until the decision.

Any correct fix for #180 needs this, shared layer or not.

### Discovering participants

Participants are still discovered while the transaction runs. Each reply to
work, and each vote, also reports the participants below the responding
node, with the incarnation each replied from. That responding node can be a
leaf, or a node that called others; today `ActionResponse` reports `history`
and `writes` the same way. When the transaction decides, the coordinator
knows every participant whose reply arrived.

A reply can be lost after the node below it has joined. If B reads C and
B's reply never arrives, C holds locks under a transaction the coordinator
doesn't know it is part of. C is cleaned up by asking the coordinator, as
every participant may ("The decision as an obligation"). That costs nothing
in the common case. Making each participant register with the coordinator
directly would also close the gap, at the price of an extra message per
participant on every data transaction ("Alternatives considered").

**Dependents vote on code updates.** A code update must not break running
code that depends on it. Reactive subscriptions (`RequestUpdates`) don't
identify every such dependent. They record the members a def reads for its
value. A stored function such as `fn () => s.x + 1`, or an action that
writes `s.x`, depends on `x`'s type and on its being a writable var, without
subscribing to it. The effects analysis already tells these apart: reads
latent in a function body are attributed to the code that applies it, not
to the member that holds it (`meerkat-lib/src/runtime/graphs/effects.rs`).

So a node that loads code depending on a remote service **registers an
interface dependency** with the service's owner. It names each member the
code reads or writes, directly or latently, and the kind and type the code
expects. This is the service type listener that #166 proposes. An active
watch that reads a remote member is code of this kind: [Sequential code
updates](sequential-code-updates.md) treats it as a retained client ("Top-level
statements"), so it registers and votes too. Registration
is itself a transaction on the owner: it takes definition read locks on the
members it names. A code update holds write locks on the members it
changes, so registration and update validation are serialized. A client
can't start depending on a member between the update enumerating its
dependents and the decision without either being checked or waiting for the
update to finish. A registration also checks its code against the interface
it finds, so it is never accepted against an interface that is about to be
replaced. If per-member locks make that argument hard to get right at first,
registration and code updates can take a coarser per-service lock instead,
refined once contention is measured.

Registration happens when code is loaded, but a data transaction can also
store a new function in an existing var, such as `f = fn () => s.x + 1`. That
doesn't add an unregistered dependency only because the var's type bounds the
reads and writes of every function it may hold. The var's declaration
registers that bound, and every assignment must fit it ([Sequential code
updates](sequential-code-updates.md), "Temporarily incompatible code"). So
registration depends on that effect system, which sequential code updates
already requires before type and kind changes are implemented.

An owner reports its registered dependents of the members an update changes
with its step replies. The coordinator includes them in finalization
("Code updates as prepare work"). Each dependent checks its own code against
the update's final view of the services it depends on, holding definition
read locks on the declarations it checks. It votes, but writes nothing. For
now this is absolute: every dependent votes. That puts compatibility ahead of
availability, because an unreachable dependent blocks the update. It suits
the initial closed setting. Later the rule becomes scoped:
- only dependents inside the updating DVM's boundary vote;
- a disconnected node doesn't vote.

A node that didn't vote revalidates when it next connects, and a runtime type
error is then possible (#295, #321). The scoped rule only changes which
registered dependents an owner reports.

### Costs stay with the kind that needs them

Data transactions must not pay for code updates:

| Possible cost | How data transactions avoid it |
|---|---|
| The finalization round | Only code updates use it. |
| Definition read locks and the code lock | Only code updates, service creation and voting dependents take them. A data transaction's own reads of defs already take the existing transactional read locks. |
| Larger messages and buffers | An enum of write kinds. Serde encodes only the variant in use. |
| Reporting participants with votes | A few bytes per participant. |
| Dispatch at commit | One match on the write kind. |

Outcome records, retries and status queries are costs of reliable 2PC, not
of sharing it. So is the `Prepare` round, chosen for its own sake ("Implicit
votes and an explicit prepare"). A data transaction pays it whenever it has
a remote participant, and a local one sends nothing. The costs of durability
are kept down by the standard optimizations under "Designing for
durability", and none of them depends on
the write kind.

## The decision protocol

### Transaction states at each node

Each node keeps an explicit state for each transaction it is part of:

- **Active:** executing, or idle between calls without having voted. It may
  abort on its own, and a crash simply discards it.
- **Prepared:** voted yes at `Prepare`. Holds its locks and buffered state,
  and waits for the decision. It can't decide on its own.
- **Committing / Aborting:** applying the decision and, for a sub-coordinator,
  delivering it.
- **Committed / Aborted record:** a small outcome record kept after the
  transaction finishes, so that a repeated or late message gets a correct
  answer.

Today's `TxnState` (Active, Committing, Aborted) and the held-transaction
table come close. They lack a Prepared state distinct from an idle Active one,
and outcome records.

Replies to `Prepare` and to a decision, following the proposal in #191's
comment from #213:

| State at the participant | Reply to `Prepare` | Reply to `Commit` | Reply to `Abort` |
|---|---|---|---|
| Active, idle | become Prepared, vote **yes** | **refused** (never voted; a fault) | discard, record, then **done** |
| Active, executing | **no** | **refused** (never voted; a fault) | stop, discard, record, then **done** |
| Prepared | **yes** again, as before | apply, then **done** | discard, record, then **done** |
| Committing (applying locally) | **yes** (a late repeat) | wait until applied, then **done** | **refused** (committed) |
| Committed record | **yes** (a late repeat) | **done** | **refused** (committed) |
| Aborting (discarding locally) | **no** | **refused** (aborted) | wait until discarded, then **done** |
| Aborted record | **no** | **refused** (aborted) | **done** |
| Unknown | record Aborted, **no** | **unknown** | record Aborted, then **done** (presumed abort) |

On abort, the coordinator sends `Abort` to every participant it knows of,
Active ones included. Every path to abort leaves an Aborted record, even at
a node that had never heard of the transaction, because `Abort` can overtake
the work it cancels. A node with an Aborted record refuses later work under
that transaction, so a delayed request can't bring the attempt back there.
One case remains: a participant the coordinator never learned of gets no
`Abort`, so a delayed request can still create state there. That state can
never commit, because the coordinator has already decided. The node's next
status query removes it ("The decision as an obligation").

A repeat that arrives while the participant is still applying the decision
locally waits for that to finish before answering **done**. Otherwise the
coordinator could drop its obligation for a participant that then restarts
before the decision is applied. The wait can't deadlock, because local
application sends nothing. Once durability lands, **done** also waits until
the commit is saved ("Presumed abort").

A sub-coordinator that has applied the decision locally but is still
delivering it to its own participants answers a repeat **covered**. That
means: done here, and another path owns the nodes below. Waiting for its
delivery instead could deadlock a cycle. The notes on #191 from #54 and #302
ask for this distinct answer. Under flat delivery inside a domain it doesn't
arise, because participants don't forward decisions.

### Flat delivery

The coordinator sends `Commit` or `Abort` to every participant directly and
in parallel, and records which have acknowledged. A participant applies the
decision to its own buffered state and does not forward it.

Flat delivery removes problems the tree has:
- A node that fails or retires mid-tree can't strand the nodes below it, as
  in the B-retires case on #191.
- Diamonds and cycles (#302) collapse into one set at the coordinator.
- Responsibility for retries has one owner.
- An uncertain participant knows the one node to ask.

For now the originator can reach every participant, through libp2p relaying
where a participant is a browser. If a future DVM boundary breaks that
reachability, interposition handles it.

### The decision as an obligation

Before the first decision message goes out, the coordinator records the
decision and the participants that haven't acknowledged yet. A commit
decision is recorded with the whole payload of `Commit`, including the
transaction's clock `V_new`, because a participant may learn the outcome
only from a status reply. It retries,
with backoff, until each one answers done, covered, or refused. An
**unknown** answer to `Commit` is a fault to report, not success: the
participant has lost state it voted on, as in a restart after voting.

A participant that holds a transaction past a deadline, Prepared or idle and
Active, sends a status query to the coordinator, whose address every work
request carries. It applies the answer:

| Coordinator's answer | Meaning | Participant |
|---|---|---|
| **committed**, with the `Commit` payload | decided commit | commits, as if it had received `Commit` |
| **aborted** | decided abort | aborts |
| **pending** | the transaction is still running or undecided | keeps its state, asks again later |
| **unknown** | the coordinator has no record of it | if Active, aborts; if Prepared, see below |

The status query is also how an unreported participant is cleaned up: C,
reached through a B whose reply was lost, asks, gets **aborted** or
**unknown**, and releases its locks. A **committed** reply can't reach a
participant that never voted, because the coordinator commits only after
every participant it knows of has voted, and an unreported participant's
reply never reached it.

The coordinator answers **pending** for every transaction it still holds and
hasn't decided, including one waiting for other participants' votes. Presumed
abort never treats a transaction the coordinator still holds as absent. An
**aborted** answer reflects a decision that rules out a later commit.

**Unknown** is safe to read as aborted only when the coordinator can't have
decided commit and then forgotten it:
- **With durability,** the coordinator saves a commit decision before sending
  any `Commit`, and keeps it until every participant has acknowledged. An
  asking participant hasn't acknowledged, so unknown means the coordinator
  never decided commit: abort ("Designing for durability").
- **Before durability, in the same incarnation,** the coordinator still holds
  every commit it hasn't finished delivering. Unknown means it aborted and
  forgot, or never got that far: abort.
- **Before durability, from a new incarnation,** the coordinator restarted
  and its decision is lost. The participant aborts to release its locks and
  reports a fault: atomicity may be violated, because the coordinator may
  have decided commit and other participants may have committed. This case
  is outside the current guarantee, which assumes the coordinator stays alive
  ("Goals and scope").

Node incarnations make that last distinction possible ("Requirements on the
in-memory design now").

The caller sees success once the decision is recorded, even while
acknowledgements are outstanding ("Open questions", item 1).

### Releasing locks at each node's commit

Under flat delivery, each participant releases its locks when it commits
locally. That is ordinary strict two-phase locking at each node.
`forward_commit` today instead holds a node's locks until the nodes below it
have committed. For transactional reads, releasing earlier is still
serializable: a later transaction that reads a node that hasn't committed yet
waits on that node's lock.

**To verify before relying on it: glitch freedom under vector clocks
(#104).** Propagation runs without locks, so the vector-clock machinery has
to keep it consistent. The draft semantics suggests it does:
- Every write of a transaction, on every node, is stamped with one clock
  `V_new`, which bumps the coordinate of every var the transaction writes
  (§7.2, "Simultaneous Bump").
- A def accepts a batch of inputs only if no input lags the batch's merged
  clock on a source it depends on (§7.3, "Glitch Freedom Check").

So once one participant publishes a write stamped `V_new`, a def that also
reads a member derived from another participant's write can't accept the
first input until the second arrives with `V_new` too. The order in which
nodes commit doesn't matter. What remains is to check that the
implementation matches the semantics here:

1. A def that reads members on two participants of one transaction must not
   publish a value that combines the transaction's write at one participant
   with the old value at the other. The pending queues in `DepState` should
   hold such a value back until both inputs carry the transaction's clock.
   Add a cross-node test that delays one participant's `Commit` and checks
   that no such value is ever observed.
2. When a later transaction computes a def on read, and the def's inputs
   span nodes, it must take locks on those inputs rather than combine values
   cached from propagation. Otherwise the waiting described above doesn't
   happen.

`mid_view` in #191 is the example to test both cases against.

This argument covers transactions over a fixed graph, which is what §7
assumes. It says nothing about propagation across a code change. Safety
there rests on #295's restrictions and on the combined formalization of code
and value events that [Sequential code updates](sequential-code-updates.md)
records. Passing these tests is not evidence of safety across code versions.

### Messages

The protocol consolidates into these groups:

- **Work under a transaction:** lookup, action, lock, and code-update step
  requests. Each carries the `txn_id`, a request id, and the coordinator's
  address.
- **One response to work and to `Prepare`:** done or refused, the error,
  history, writes, the participants below with their incarnations, and the
  responder's incarnation. This matches what #178 asks for. Only a reply to
  `Prepare` is a vote.
- **`Finalize`**, used by code updates: final evaluations and checks, while
  participants are still Active. Its reply reports errors and the
  participants added.
- **`Prepare`**, used by every transaction.
- **Registering an interface dependency** with an owner, and withdrawing it
  ("Discovering participants").
- **`Commit`, `Abort`, and a status query.** A **committed** status reply
  carries the same payload as `Commit`.
- **One decision response:** done, covered, unknown, or refused, plus the
  responder's incarnation.

### Performance and robustness: flat versus tree

Take *n* participants and a call tree of depth *d*.

| | Flat | Tree |
|---|---|---|
| Messages in the decision phase | 2n | 2n |
| Time from decision to the last commit | about ½ round trip, in parallel | about d × ½ round trip |
| Lock hold after the decision, deepest node | about ½ round trip | about d × ½ round trip |
| Load on the originator | n sends | its direct children |
| Connections | may need new connections, possibly relayed, to nodes it never called | reuses the call's edges |
| Distant originator, participants close together | n messages cross the WAN | 1 crosses, then local fan-out |
| Intermediate node fails after voting | its descendants still hear from the coordinator | its subtree is stuck |
| Uncertain participant | asks one known node | asks its parent, possibly up a chain |
| Nodes that can block others if they fail | one | every intermediate node |
| Writes to storage before continuing (with durability) | coordinator decision, plus one per writing participant, in parallel | the same, plus a prepared record and a decision record at each intermediate node, one level after another |

Inside one domain, flat wins on lock hold time, which drives throughput
under contention, and on robustness and the cost of durability. A tree's
advantages appear across a WAN, behind restricted reachability, or across a
trust boundary. That is the DVM-boundary case. Over a relay, a
browser-to-browser message takes about the same number of hops either way.

Neither shape helps if the originator itself is unreliable, such as a
browser. The root decides in both. The answer to that is letting another node
coordinate ("Requirements on the in-memory design now").

### DVM boundaries: interposition

Crossing a DVM boundary brings in concerns that flat delivery doesn't
address:
- the boundary may not be reachable from outside;
- a DVM may not want to reveal its internal participants;
- a DVM wants to enforce its own limits on how long locks are held;
- the outside originator may not be durable.

The standard answer, used by CORBA OTS and WS-AtomicTransaction, is
interposition. A node at the boundary acts as a sub-coordinator. To its
superior it is one ordinary participant. Inside its DVM it runs flat 2PC over
its own participants.

To keep that option open, implement flat delivery so that interposition is a
configuration of it, not a different protocol:

- A participant entry is an address plus a role: leaf or sub-coordinator.
- Decision delivery is "a coordinator delivers to its participant set, with
  retry". A sub-coordinator runs the same code over its own set, and answers
  its superior's `Commit` when that set is done.
- Reporting participants with votes stops at a boundary: a boundary node
  reports only itself.
- Outcome records make a repeated decision safe. A node reached both directly
  and through a sub-coordinator, as in a cycle across a boundary, is
  harmless.

Today there are no boundaries, so everything is flat. Each boundary a
transaction crosses later adds one sub-coordinator log, which is the price of
the autonomy the boundary exists to provide.

## Designing for durability

### Presumed abort

Presumed abort comes from R*, and is the usual variant of 2PC:

- The coordinator writes its commit decision, with the payload of `Commit`,
  to storage before the first `Commit` goes out. It writes nothing for an
  abort.
- A participant writes its prepared state to storage before voting yes.
- A participant writes its commit to storage before acknowledging `Commit`.
  After the acknowledgements the coordinator may forget the transaction, so
  the participant must not need to ask again.
- An abort needs no log record and no acknowledgement for recovery. A
  participant or coordinator that has no record of a transaction treats it as
  aborted.
- A participant that only read votes "read-only". It logs nothing and takes
  no part in phase 2. Its vote still reports the history of what it read, so
  the `V_new` the coordinator computes from reported histories covers those
  reads (§7.2). Until durability, read-only participants hold their locks
  until the decision instead (strict two-phase locking), so the
  coordinator's decision stays the commit point a model can map to the
  semantics. Released at prepare, a read could be overwritten and committed
  over before its transaction's decision. The
  [implementation plan](../plan/distributed-transactions-plan.md) adds the
  optimization with durability, where it also saves log writes.

A crash before the vote means abort. That fits suspendable execution, where a
running execution (a task and its stack) can't be saved anyway. **Before the
vote, state may be live; after the vote, it must be plain data.**

### Implicit votes and an explicit prepare

Classic 2PC has an explicit `Prepare` message, sent after the application
finishes. It exists for two reasons:

- A yes vote is a promise to commit even after a crash. Everything the
  participant needs to commit (its writes for the transaction and its locks)
  must therefore be in storage before it votes.
- The vote must follow the participant's last piece of work in the
  transaction. Otherwise a later call adds writes the promise doesn't cover.

A participant's log records can be appended without waiting. Only the force
(waiting for the write to reach storage) is expensive, and one force covers
every earlier record. So prepare costs one force per participant, however
many writes it made. The same principle makes a single-node database force
the log once, at commit.

Meerkat today has no prepare phase. Each `ActionResponse` is a vote, and a
later call in the same transaction can add writes after it. That costs
nothing in memory. With durability, every response that carries a vote would
have to wait for a forced write first. This is the trade between round trips
and storage writes:

| | Implicit vote (today's shape) | Explicit prepare |
|---|---|---|
| Round trips | none extra | one extra, in parallel when flat |
| Forced writes per participant | one per call that ends with a vote | one |
| Lock hold time | shorter by one round trip | longer by one round trip |
| Read-only participants | stay until the decision, to release locks | released at prepare, skip phase 2 |
| A participant restarts during execution, before durability | it has already voted, so a fault at `Commit`, possibly after others committed | `Prepare` finds no state, and the transaction aborts |
| State machine | a participant moves from Prepared back to Active when more work arrives | one move from Active to Prepared, shared with code updates |

The literature knows both shapes. The implicit one goes by names such as
"early prepare", "unsolicited vote", or the "implicit yes-vote" protocol.
Rough magnitudes, to be measured rather than assumed:
- a round trip within a datacenter is a fraction of a millisecond, and over
  a WAN tens to hundreds of milliseconds;
- a forced write takes from tens of microseconds (NVMe with power-loss
  protection) to several milliseconds (consumer drives, and often browser
  storage).

So in WAN and browser settings, where the round trip dominates, implicit
votes are attractive, especially when a participant is usually called once
per transaction. With fast networks and slow storage, an explicit prepare
wins. Group commit amortizes forced writes across concurrent transactions in
either shape. A hybrid marks the request the coordinator knows to be a
participant's last, so that the participant prepares with that reply. With
first-class functions, which request is a participant's last is generally
unknown until execution ends, so the hybrid is not pursued.

**Decision:** every transaction uses an explicit `Prepare`, starting now.
Code updates need it because their final evaluations and checks need a point
after which no more work arrives ("Code updates as prepare work"). Data
transactions use it, before durability, for the last two rows of the table:
a participant that restarts during execution is caught before the decision,
and data and code share one state machine. Keeping things simple at this
stage outweighs the round trip. The last-agent shortcut, which would remove
it when there is one remote participant, is deferred because it moves the
decision to that participant ("Alternatives considered"). Flat delivery
makes `Prepare` one parallel
round from the coordinator. Under a tree it would travel down one level at a
time. Which state durability saves may open further optimizations ([the
roadmap](../plan/roadmap.md), "Usable language goals").

### Requirements on the in-memory design now

These cost little now. Without them, durability would mean a redesign:

1. **State after the vote is serializable data.** This covers buffered
   writes, staged code, the lock set, and the coordinator's address. Interner
   `Symbol`s are local to a node and rebuilt on restart, so the stored form
   uses stable names. One representation of a prepared write set serves the
   wire, the participant's buffer and the log. This is a strong reason for
   one shared layer: one format for both kinds of write.
2. **Commit is a deterministic redo** of the prepared record under the
   decision. It runs no checks and depends on no lost in-memory state.
   Propagation after commit is derived, and runs again after a restart.
3. **The coordinator is a field of the transaction, not assumed to be the
   originator.** Originators include browsers, which today get a new identity
   on reload (#372), and CLI or `@test` runs that exit. A transaction that
   touches a server should be coordinated by a server. The coordinator is
   fixed before any other node joins the transaction, and never changes:
   every work request names it, and participants send status queries to it.
   A browser that starts a transaction coordinates it while it stays local.
   Before its first remote request, it registers the transaction with its
   server, which becomes the coordinator. That avoids a protocol for moving
   authority mid-transaction. Two consequences:
   - The originator still drives execution and asks for the decision. The
     server aborts an undecided transaction whose originator stays silent
     past a deadline, so a closed tab doesn't hold it pending forever.
   - Writes the browser made before registering make it a voting participant
     like any other. Before durability, a reload after it votes loses them,
     a fault reported as above. With durability it keeps a prepared record
     and resolves it with a status query when it returns. Its locks hold up
     only its own services meanwhile.
4. **Node incarnations.** A node's incarnation number changes on every
   restart. Peers can then tell "never saw this transaction" from "restarted
   and lost it". Every response a participant sends under a transaction
   carries it: replies to work (lookups, actions, locks, steps,
   finalization), votes, and decision and status replies. The coordinator
   records each participant's incarnation at first contact. Until the
   participant has voted, a reply to work or a vote from another incarnation
   aborts the transaction. Otherwise, in a sequence that visits A, then B,
   then A again, A could restart after its first step, recreate the
   transaction on the second visit, and vote with only the later step's
   work, so the commit would silently drop the first. A delayed reply from
   the earlier incarnation then arrives for an aborted transaction and is
   ignored. A node that calls others applies the same rule to its own
   callees. It also reports every participant and incarnation pair it saw,
   not one entry per node, so the coordinator sees a restart even between
   two calls within one hop. Sub-coordinators pass up their participants'
   incarnations the same way. Incarnations also fix request ids that
   repeat after a restart (#397). After the vote, a decision reply from a
   later incarnation is expected once durability lands, because the
   prepared record survives the restart. Before durability, such a reply
   reports lost state (**unknown**). Work that was never prepared is lost on
   restart either way, and the check before the vote catches it.
5. **Code is durable state.** Code updates go in the same log as data
   commits. Recovery replays committed records over the last checkpoint. That
   also gives replay the ordered update history that
   [Sequential code updates](sequential-code-updates.md) says it needs
   ("Startup, imports, and replay").
6. **Other state that must survive a restart:**
   - vector-clock counters, which must stay monotonic;
   - the lock table, rebuilt from prepared records before the node serves
     anything;
   - the node's keypair, which the CLI already loads from a file;
   - the interface dependencies registered with each service the node owns.
     An owner that forgot them could accept an update that breaks a
     dependent without asking it ("Discovering participants").

   `TxnId` is already unique across restarts.
7. **The shutdown contract** (the note on #191 from #372). Until there is
   durability, a node shutting down with prepared transactions drains them or
   reports what's unresolved. With durability, it saves them and leaves.
   Write shutdown as a "save" step that does nothing for now.

### Recovery outline (with durability)

1. Load the last checkpoint and replay committed records.
2. For each prepared record, take its locks back and mark the transaction
   Prepared. Restore the registered interface dependencies before accepting
   any code update.
3. For each commit decision the node coordinates that isn't fully
   acknowledged, resume delivery.
4. Start serving. Prepared transactions resolve through status queries.
5. Subscribe again to remote inputs (`RequestUpdates`).

## Browser and local-first nodes

The goal is local-first apps, and server-linked apps that keep working while
disconnected, running in a browser or in a packaged app built on one. These
are two separate problems.

### Durable browser nodes

- **Storage:** IndexedDB, or OPFS with synchronous access handles in a
  worker, which suits a log or SQLite compiled to wasm. Request persistent
  storage with `navigator.storage.persist()` so the browser doesn't evict it,
  and handle quota errors.
- **Stable identity:** save the libp2p keypair. Peers reach a browser by
  peer ID through a relay, not by a fixed relay path, because the relay may
  change.
- **One runtime per origin:** two tabs would share storage and identity.
  Either elect one node with the Web Locks API, or run the node in a
  SharedWorker and make the tabs its clients.
- **Recovery before serving**, as outlined above.
- **A server coordinates:** a browser may be gone for days with its storage
  intact. A transaction that touches a server is coordinated by a server,
  chosen before the transaction leaves the browser. A browser coordinates
  only transactions that stay on it.

### Disconnected operation (staged)

Transactions can't be ACID across a partition and stay available, so offline
writes to shared state need a weaker model. The plan is staged, with a
detailed design to come:

1. **Only local services are writable while disconnected.** These are plain
   local ACID transactions. Defs that read remote vars use the cached inputs
   (`dep_cache`), which must then be saved, and the app needs a way to show
   that they are stale.
2. **CRDT-typed state** for data that merges without conflicts.
3. **Then possibly** tentative transactions replayed or validated at
   reconnection, in the style of Bayou, or optimistic transactions validated
   against version vectors.

A node that reconnects after missing code updates runs a version check (#295
version fencing, #321 wire-format mismatches), rechecks its dependent code,
and may need to migrate its local data. Runtime type errors are possible,
because it didn't vote.

## Relation to other documents

**The draft formal semantics** ([Semantics for Meerkat
(draft)](../meerkat-semantics.pdf)). The semantics commits a client
transaction as one atomic step (§3.3.1, Client-Transaction) and installs a
code patch as one event (§5). It does not model transport failures, node
crashes or recovery (§1.3). This protocol is how the implementation achieves
those atomic steps when messages are lost and nodes fail, so that the
atomicity the semantics assumes holds in practice. The two agree on these
points:
- Concurrent transactions are serialized by locks: shared locks on source
  dependencies and on definition dependencies (§3.3.1, §7.2). Final checks
  use definition read locks for this reason ("Commit cannot fail").
- One clock `V_new` stamps every write of a transaction (§7.2). The
  coordinator computes it from the histories participants report with their
  votes, and sends it with `Commit`, as today.
- Version fencing of propagated values (§5–6) is separate from vector clocks
  (§7). It stays code-specific and happens after commit (#295).
- Two patches can each be acyclic while their merge is cyclic (§6, after
  Theorem 8). This is why final checks must lock what they read on
  every node, not just on the owner's.

The semantics models code installation and initialization as separate
events (Definition 10, Theorem 8). This design follows [Sequential code
updates](sequential-code-updates.md) in committing code and values together,
and inherits the formalization follow-up recorded there. Durability is
outside the semantics. Nothing here asks it to change.

**[The roadmap](../plan/roadmap.md).** The first paper claims atomicity for
transactions and code updates, and requires an implementation with no bugs
that affect its consistency claims. Steps 1–7 of "Order of work" serve that
claim: they make the implementation atomic under the failures the semantics
leaves out. Step 8 is a stretch goal for the paper (milestones 4 and 5 of the
[implementation plan](../plan/distributed-transactions-plan.md)).
Durability, interposition and browser storage come after the paper. The
paper's performance evaluation includes the cost of transactional updates.
Flat, parallel decision delivery changes that cost, so measure after step 3,
and report the decision phase separately from execution.

**[Design for code updates](code-updates.md).** Its "Coordination" section
runs the type checker again when the update commits, against the
declarations installed by then. This design moves that check to
finalization, under locks that keep it valid until the decision. That
section should be updated when #180 lands, and can point here now. Its
"Service classes" section updates every instance of a class. Each instance
is then an owner that must take part, which raises the question of
disconnected instances
("Open questions"). Its other sections are unaffected.

**[Sequential code updates](sequential-code-updates.md).** That document
fixes the semantics of an update and leaves the protocol to #180 ("Atomicity
and failure", "Remote participants"). This document supplies the protocol,
choosing owner-evaluated steps, one of the two options it lists. Its
requirements are met as follows:
- staged state belongs to the transaction and is served to reads by other
  nodes ("Write sets with kinds");
- every participant must be able to commit before the update is published
  (finalization and the `Prepare` round, "Code updates as prepare work");
- restarting before the decision discards the whole attempt's staged state
  (presumed abort);
- definition reads are locked like value reads ("Commit cannot fail").

Two of its passages change once this protocol lands. The interim exception in
"Atomicity and failure" goes away. "This design adds no persistence"
("Startup, imports, and replay") stays true of that document. The ordered
update history it says replay needs comes from the log described here.

## Alternatives considered

- **Separate protocols for code updates and data transactions.** This would
  duplicate the decision phase, retries, outcome records, status queries,
  shutdown handling, recovery and the stored format. It would also rule out
  transactions that mix code and data (#297, migrations). Nothing about code
  updates needs a different decision protocol. Only what is prepared and what
  happens after commit differ.
- **The coordinator evaluates every code-update step** and pushes staged
  writes and code to each owner before any read that could see them. Owners
  would stay passive, but the coordinator would need every owner's code and
  would have to predict which reads can observe what. It doesn't reuse the
  participant execution machinery from #213, and fits the shared layer less
  well.
- **Commit locally first, then forward reliably,** as #191 proposes for
  commits. Every node eventually converges, but nodes running different
  versions are visible in between, and #267's cross-node requirement stays
  unmet. Acceptable only as a stopgap.
- **Tree delivery everywhere** (today's shape, and R*'s). It reuses the
  call's connections and sends fewer messages across a WAN. But it holds
  locks longer, a failed intermediate node blocks its subtree, cycles need
  spanning-tree rules, and every intermediate node needs a log and recovery.
  Kept for DVM boundaries only, as interposition.
- **Implicit votes for data transactions until durability,** as today, with
  `Prepare` only for code updates. This saves a round trip on data
  transactions with two or more remote participants. But a participant that
  restarts during execution would have voted already, so the restart shows
  up as a fault at `Commit`, possibly after others have committed. Each
  participant would also move from Prepared back to Active when more work
  arrives, a path code updates don't use. Rejected in favor of one simpler
  state machine ("Implicit votes and an explicit prepare").
- **Preparing with the reply to a participant's last request** (the
  hybrid). With first-class functions, the last request isn't known until
  execution ends.
- **The last-agent shortcut** (one-phase commit with one remote
  participant). Deferred until the `Prepare` round's cost is measured (open
  question 5). It needs no prediction: once execution ends, the coordinator
  knows whether exactly one other node took part. It then sends that node a
  `Prepare` marked "decide", carrying the `Commit` payload. The node commits
  or aborts, and the coordinator's own part follows. That saves the round
  trip, but the decision moves to the participant, which needs more than
  ordinary 2PC:
  - **A delegated state at the coordinator,** entered before the marked
    message goes out, naming the last agent and the request. In it the
    coordinator holds its own part and can't abort: the originator timeout
    and late refusals don't apply. This is IBM's "last agent pending" state.
  - **An incarnation check at the last agent.** The message carries the
    incarnation the coordinator recorded. On a mismatch, the participant
    aborts rather than commit state a delayed duplicate recreated after a
    restart.
  - **No clean abort from lost state.** If the reply is lost and the last
    agent restarts, a retry finds nothing, although it may have committed.
    Before durability, an "aborted" answer from a new incarnation after the
    marked message was sent is a fault, not a clean abort. An answer from
    the participant's outcome record takes precedence over its state.
  - **Durable delegation.** With durability, the delegated state is saved
    before sending. Recovery resends the marked message to the last agent,
    and doesn't read the lack of a commit record as abort. The last agent
    saves its commit before answering, and keeps its outcome record until
    the coordinator acknowledges it.
- **Running remote work on the server instead of in the browser.** A browser
  could keep its own writes in local-only transactions, as in the first stage
  of disconnected operation, and run any action that touches server state on
  the server, as [Triggering actions from the client](client-actions.md)
  proposes. The browser would then never coordinate or vote in a transaction
  that spans nodes. The cost is that one transaction can no longer combine
  browser-local and server writes. Registering the transaction with a server
  is kept for now, and this remains an option for browser transactions.
- **Participants register directly with the coordinator** when they join,
  so that a lost reply can't hide one. This costs a message per participant
  on every data transaction. Status queries from idle participants clean up
  the rare orphan at no cost in the common case.
- **Handing coordination to a server at commit.** Participants would not
  know which node answers status queries, and moving that authority needs a
  protocol of its own. Fixing the coordinator before the transaction leaves
  its originator avoids both.
- **Presumed commit, or presuming nothing.** Presumed commit saves the
  acknowledgement for commits, but makes the coordinator force a record
  before the vote. Presumed abort suits Meerkat, where aborts from wait-die
  and failures are common and read-only participants are frequent.
- **Commit that never blocks** (three-phase commit, or Paxos Commit /
  consensus-replicated coordinators). 2PC blocks if the coordinator fails at
  the wrong moment. Removing that means replicating the coordinator's log
  through consensus, which is much more than the language needs soon. Out of
  scope, as #191 already notes.

## Open questions

1. **What the caller sees** after the decision but before every
   acknowledgement (#191, item 3). Decided on 2026-12-27: success once the
   decision is recorded, the standard 2PC answer. After the decision the
   outcome can't change, and an error would invite a retry that applies the
   transaction twice. Two things go with it:
   - a fault, such as an **unknown** reply to `Commit`, is reported through
     diagnostics that `@test` can see;
   - shutdown waits for outstanding deliveries, up to a deadline, and
     reports any still outstanding when it exits. That narrows the window
     without closing it. Before durability, a coordinator that exits with
     deliveries outstanding loses them, as a crash would, and participants
     that haven't received the decision stay Prepared.

   Before durability, "recorded" means in memory, so success means the
   transaction commits unless the coordinator crashes, within the scope in
   "Goals and scope".
2. **Glitch freedom** when locks are released at each node's commit ("Releasing
   locks at each node's commit"). Whether `forward_commit`'s current rule
   guards anything besides transactional reads.
3. **How long outcome records are kept.** They must outlive every possible
   redelivery and retry, and every delayed work request they are there to
   refuse. With a durable coordinator log, the coordinator can drop a record
   once every participant has acknowledged. Participants' Aborted records,
   which refuse delayed work, could be bounded by a rejection watermark: a
   node refuses work for a transaction whose `TxnId` timestamp is older than
   its watermark, and drops records older than that. Two cautions:
   - the timestamp comes from the originator's clock, so clock skew matters;
   - a wait-die retry keeps its original timestamp and bumps `iteration`, so
     a watermark must not starve a transaction that has been retrying for a
     long time.
4. **Exactly which locks final checks take:** definition read locks,
   and whether a per-node code lock is still needed for anything ("Commit
   cannot fail").
5. **Which state is durable,** decided when durability is designed ([the
   roadmap](../plan/roadmap.md), "Usable language goals"). State that need
   not survive a restart needs no forced write, which may open
   optimizations. Measure the cost of the `Prepare` round after step 3 of
   "Order of work". If it matters, consider the last-agent shortcut then
   ("Alternatives considered").
6. **Reachability across future DVM boundaries,** which decides where
   interposition is required.
7. **Updates to a service class whose instances may be disconnected**
   ([Design for code updates](code-updates.md), "Service classes"). An
   instance is an owner, not just a dependent. The update could block until
   every instance takes part, or disconnected instances could catch up later
   under the same rule as dependents that didn't vote.

## Order of work

The [implementation plan](../plan/distributed-transactions-plan.md) breaks
these steps into reviewable slices, orders them with the sequential code
updates work, and plans the model checking that supports them.

1. Node incarnations on every reply under a transaction, checked from first
   contact, including seeding request ids (#397).
2. Explicit transaction states at each node: a Prepared state, outcome
   records (including for an `Abort` of an unknown transaction), `Abort` for
   Active participants, refusal of work for aborted transactions, replies to
   repeated requests from recorded replies, and the distinct `Prepare` and
   decision responses.
3. Reporting participants with replies, the coordinator's address in
   requests, an explicit `Prepare` for data transactions, and flat, parallel
   delivery (which also addresses the
   one-at-a-time commits in #385).
4. The decision as an obligation: retry, status queries from Prepared and
   idle Active participants with the `Commit` payload in a committed reply,
   the shutdown contract, and the caller-visible outcome. Extend
   `commit_failure_test.rs` as #191's item 7 describes.
5. Server coordination for transactions a browser starts: the browser
   registers the transaction with its server before the first remote
   request, and the server aborts an undecided transaction whose originator
   stays silent past a deadline ("Requirements on the in-memory design now",
   item 3).
6. Release locks at each node's commit, after the glitch-freedom
   verification and its tests.
7. #180 on the shared layer, for updates that preserve interfaces:
   write-set kinds including staged code, the finalize, freeze and prepare
   phases, checks moved into finalization under definition read locks, and
   code-update steps evaluated by their owners (unit J of #390). Update the
   "Coordination" section of [Design for code updates](code-updates.md) to
   match.
8. For type and kind changes across nodes: interface-dependency registration
   (#166), and dependents as voting participants.
9. Later:
   - durability (log, checkpoint, recovery), and which state it saves;
   - interposition at DVM boundaries;
   - durable browser nodes;
   - the stages of disconnected operation.

## Acceptance scenarios

Each scenario forces its interleaving with explicit barriers or readiness
signals, not sleeps. Each checks what can be observed afterward, including
that the services involved still work, not just that an error was logged.

1. **Latent dependents and registration races.** A node keeps a remote
   function that reads a member and an action that writes it, with no
   reactive subscription to that member. An update that changes the
   member's type or kind incompatibly is rejected, or updates those clients
   atomically. Separately, pause a new client's registration while an update
   enumerates its dependents. In either commit order, no node is left with
   ill-typed code.
2. **Work after another participant is ready.** Pause B's final evaluation
   until A has finished its own, then let B read through A to an input on C
   that nothing had touched. The decision accounts for the extra work, locks,
   history and participant. Once the read-only optimization exists, run
   another transaction that writes two of those inputs concurrently, and
   check that releasing an early read lock never lets a final evaluation see
   a mixture of old and new.
3. **Restart between steps.** Stage a change at A, visit B, restart A, then
   visit A again before prepare. The whole attempt aborts, and B's staged
   change is not committed. Cover a `Prepare` that finds no state, and
   delayed replies from A's earlier incarnation.
4. **An unreported Active participant.** A step at B takes a lock on C, and
   B's reply is dropped before C is reported. The coordinator aborts. Once
   communication resumes, C releases its state and a conflicting transaction
   completes. The delayed work, delivered afterward, doesn't recreate the
   attempt at a node with an Aborted record. At a node the coordinator never
   learned of, any state it creates can't commit and is removed by the
   node's next status query. Separately, deliver `Abort` to a known
   participant before its first work request arrives, and check that the
   delayed request then creates no transaction state.
5. **Commit learned only through a status query.** Drop `Commit` to one
   participant while another applies it, and let the first resolve only by
   asking. Every write carries the same `V_new`, no def publishes a mixture
   of old and new inputs, and a later duplicate `Commit` is harmless. Once
   durability exists, repeat this after the coordinator recovers.
6. **Restart during a data transaction's execution.** A participant
   restarts after its last reply but before `Prepare`. `Prepare` finds no
   state, and the transaction aborts with no fault and nothing committed
   anywhere.
7. **Work delayed past a commit.** After the coordinator decides commit and
   one participant has committed, deliver a delayed work request, or a
   repeat of one already answered, to another participant. The request is
   refused or answered from its recorded reply. The decision stands, every
   participant commits, and nothing the request would have written appears.

These add to the tests already proposed: delayed `Commit` delivery,
transactional compute-on-read, and glitch freedom ("Releasing locks at each
node's commit"). Before more type or kind changes are allowed, #295's
scenarios for delayed old values and retained inputs are required too.

## Effect on existing issues

- **#191:** the milestone in steps 1–4 and 6 of "Order of work" (the
  plan's slices D1–D5; step 6 is part of D3's flat delivery) assumes the
  coordinator stays alive and does not cover a participant that restarts
  after voting, which #191's original scope included. That case needs
  durability, and #191's scope now says so. The design's scope still grows
  from "coordinator alive, in memory" to "built for durability". The issue's
  note that durability is out of scope "so we do
  not accidentally design for it here" is superseded: the design now
  deliberately prepares for it, though it still doesn't implement it. Item 2's
  reliance on `Commit` being idempotent for an unknown transaction is
  replaced by outcome records. Items 1 and 4 (the obligation and the status
  query) stand. Item 3 is decided ("Open questions", item 1). Step 5,
  server coordination for transactions a browser starts, is #402. Flat
  delivery resolves the
  repeated-decision and intermediate-retirement cases recorded in its
  comments.
- **#180:** resolved through decisions 3–5 on the shared layer, after #191's
  decision-phase work: step 7 for updates that preserve interfaces, and
  step 8 with #166 for type and kind changes across nodes.
- **#54 and #302 notes:** under flat delivery inside a domain, a participant
  hears each decision once. The **covered** answer remains for
  sub-coordinators.
- **#397:** subsumed by node incarnations, though its small fix can land
  first.
