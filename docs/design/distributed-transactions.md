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
5. **Code updates use an explicit prepare round now.** Their final checks
   and final def evaluations need the state after the last step. Data
   transactions keep implicit votes until durability is implemented ("Code
   updates as prepare work", "Implicit votes and an explicit prepare").
6. **Participants are discovered as the transaction runs** and reported
   upward with each vote ("Discovering participants").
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
  recovered.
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
staged code and values (task 12's compute-on-read). Aborting discards every
kind.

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

**An explicit prepare round.** Unlike an action's reply, a step's reply can't
be the owner's vote. [Sequential code updates](sequential-code-updates.md)
requires work that needs the update's final view, after every step on every
node:
- each def the update introduces or replaces, and whose binding survives to
  the final view, is evaluated against that view, and the update aborts if
  that fails ("A def step"). A def that a later step replaces again, or turns
  into a var, isn't evaluated in its earlier form;
- the final state is validated ("Final state"), including that dependency
  graphs stay complete and acyclic.

A later step on another node can change the inputs of an earlier owner's
def, so this work can't run with the owner's own steps. After the last step,
the coordinator sends `Prepare` to every participant in parallel. Each owner
runs its final evaluations and checks against the final view, then votes.
That vote is the point after which its commit cannot fail. A participant that
only holds locks or buffered data writes answers `Prepare` at once.

Final evaluation can read a member on a node that no step contacted, and
that node joins the transaction during prepare. Each vote reports the
participants it added, as every vote response does. The coordinator sends
`Prepare` to each newly reported participant, and repeats until a round adds
none. It decides only once every participant it knows of has voted after its
last work in the transaction. A participant reached during prepare only
serves reads and takes locks, so it votes at once, but it must be Prepared,
never Active, when `Commit` arrives.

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
run at prepare. Locks held from then until the decision guarantee that
nothing the checks read can change in between.

Locking on one node is not enough. The draft semantics (§6, after Theorem 8)
gives the example: two patches `f := g` and `g := f`, each acyclic on its own,
whose merge is cyclic. When `f` and `g` live on different nodes, a per-node
lock doesn't order the two updates. The check of `f := g` reads `g`'s code and
the code it depends on in turn. The semantics' answer (§3.3.1), which
[Sequential code updates](sequential-code-updates.md) adopts ("Locks"), is
to protect definition reads as well as value reads:

- An update write-locks each member it declares, as today.
- A prepare-time check takes **definition read locks** on the declarations it
  reads, on whichever node they live. In the example, the check of `f := g`
  read-locks `g`'s definition, which conflicts with the other update's write
  lock on `g`. Wait-die then orders the two updates.

A per-node **code lock** remains a possible simplification for state local
to one node that has no member to lock, such as service creation. Code
updates and service creation take it; data transactions never do.
Implementation settles exactly which locks the checks need. The requirement
is that every input to the prepare-time checks is covered by a lock held
until the decision.

Any correct fix for #180 needs this, shared layer or not.

### Discovering participants

Participants are still discovered while the transaction runs. Each response
that carries a vote also reports the participants below the responding node.
That responding node can be a leaf, or a node that called others; today
`ActionResponse` reports `history` and `writes` the same way. When the
transaction decides, the originator knows every participant.

**Dependents vote on code updates.** A code update must not break running
code that depends on it. An owner knows its remote dependents, because they
subscribed through `RequestUpdates`, and reports them with its step replies.
The coordinator includes them in the `Prepare` round. Each dependent checks
its own code against the update's final view of the services it reads,
holding definition read locks on the declarations it checks. It votes, but
writes nothing. For now this is absolute: every dependent votes. Later the
rule becomes scoped:
- only dependents inside the updating DVM's boundary vote;
- a disconnected node doesn't vote.

A node that didn't vote revalidates when it next connects, and a runtime type
error is then possible (#295, #321). The scoped rule only changes which
subscribers an owner reports.

### Costs stay with the kind that needs them

Data transactions must not pay for code updates:

| Possible cost | How data transactions avoid it |
|---|---|
| The prepare round | Only code updates use it, until durability. Data transactions keep implicit votes. |
| Definition read locks and the code lock | Only code updates, service creation and voting dependents take them. A data transaction's own reads of defs already take the existing transactional read locks. |
| Larger messages and buffers | An enum of write kinds. Serde encodes only the variant in use. |
| Reporting participants with votes | A few bytes per participant. |
| Dispatch at commit | One match on the write kind. |

Outcome records, retries and status queries are costs of reliable 2PC, not
of sharing it. The costs of durability are kept down by the standard
optimizations under "Designing for durability", and none of them depends on
the write kind.

## The decision protocol

### Transaction states at each node

Each node keeps an explicit state for each transaction it is part of:

- **Active:** executing, or idle between calls. A crash or abort here simply
  discards it.
- **Prepared:** voted yes. Holds its locks and buffered state, and waits for
  the decision. It can't decide on its own.
- **Committing / Aborting:** applying the decision and, for a sub-coordinator,
  delivering it.
- **Committed / Aborted record:** a small outcome record kept after the
  transaction finishes, so that a repeated or late message gets a correct
  answer.

Today's `TxnState` (Active, Committing, Aborted) and the held-transaction
table come close. They lack a Prepared state distinct from an idle Active one,
and outcome records.

Replies to a decision, following the proposal in #191's comment from #213:

| State at the participant | Reply to `Commit` | Reply to `Abort` |
|---|---|---|
| Prepared | apply, then **done** | discard, then **done** |
| Committing (applying locally) | wait until applied, then **done** | **refused** (committed) |
| Committed record | **done** | **refused** (committed) |
| Aborting (discarding locally) | **refused** (aborted) | wait until discarded, then **done** |
| Aborted record | **refused** (aborted) | **done** |
| Unknown | **unknown** | **done** (presumed abort) |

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
decision and the participants that haven't acknowledged yet. It retries,
with backoff, until each one answers done, covered, or refused. An
**unknown** answer to `Commit` is a fault to report, not success: the
participant has lost state it voted on, as in a restart after voting.

A participant that stays Prepared past a deadline sends a status query to the
coordinator and applies the answer:

| Coordinator's answer | Meaning | Participant |
|---|---|---|
| **committed** | decided commit | commits |
| **aborted** | decided abort | aborts |
| **pending** | the transaction is still running or undecided | stays Prepared, asks again later |
| **unknown** | the coordinator has no record of it | see below |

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

What the caller sees while acknowledgements are outstanding is an open
question ("Open questions").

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

### Messages

The protocol consolidates into four groups:

- **Work under a transaction:** lookup, action, lock, and code-update step
  requests. Each carries the `txn_id` and the coordinator's address.
- **One vote response:** done or refused, the error, history, writes, and
  the participants below. This matches what #178 asks for.
- **`Prepare`**, used by code updates now and possibly by every transaction
  once durability lands. Its reply is the same vote response.
- **`Commit`, `Abort`, and a status query.**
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

- The coordinator writes its commit decision to storage before the first
  `Commit` goes out. It writes nothing for an abort.
- A participant writes its prepared state to storage before voting yes.
- A participant writes its commit to storage before acknowledging `Commit`.
  After the acknowledgements the coordinator may forget the transaction, so
  the participant must not need to ask again.
- An abort needs no log record and no acknowledgement for recovery. A
  participant or coordinator that has no record of a transaction treats it as
  aborted.
- A participant that only read votes "read-only". It logs nothing and takes
  no part in phase 2.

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
participant's last, so that the participant prepares with that reply.

**Decision:** code updates use an explicit `Prepare` from the start, because
their final evaluations and checks need it ("Code updates as prepare work").
Data transactions keep implicit votes until durability is implemented. Then
decide, with measurements, whether they also use `Prepare`, use the hybrid,
or keep implicit votes. Flat delivery makes `Prepare` one parallel round from
the coordinator. Under a tree it would travel down one level at a time.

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
   touches a server should be coordinated by a server. The originator hands
   the decision to a durable server participant at commit.
4. **Node incarnations.** A node's incarnation number changes on every
   restart. Peers can then tell "never saw this transaction" from "restarted
   and lost it". Decision and status responses carry it, and it also fixes
   request ids that repeat after a restart (#397). With durability, a
   recovered node's answers stay correct across the restart.
5. **Code is durable state.** Code updates go in the same log as data
   commits. Recovery replays committed records over the last checkpoint. That
   also gives replay the ordered update history that
   [Sequential code updates](sequential-code-updates.md) says it needs
   ("Startup, imports, and replay").
6. **Other state that must survive a restart:**
   - vector-clock counters, which must stay monotonic;
   - the lock table, rebuilt from prepared records before the node serves
     anything;
   - the node's keypair, which the CLI already loads from a file.

   `TxnId` is already unique across restarts.
7. **The shutdown contract** (the note on #191 from #372). Until there is
   durability, a node shutting down with prepared transactions drains them or
   reports what's unresolved. With durability, it saves them and leaves.
   Write shutdown as a "save" step that does nothing for now.

### Recovery outline (with durability)

1. Load the last checkpoint and replay committed records.
2. For each prepared record, take its locks back and mark the transaction
   Prepared.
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
- **Coordinator handoff:** a browser may be gone for days with its storage
  intact. A transaction that touches a server is coordinated by a server. A
  browser coordinates only transactions that stay on it.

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
  dependencies and on definition dependencies (§3.3.1, §7.2). Prepare-time
  checks use definition read locks for this reason ("Commit cannot fail").
- One clock `V_new` stamps every write of a transaction (§7.2). The
  coordinator computes it from the histories participants report with their
  votes, and sends it with `Commit`, as today.
- Version fencing of propagated values (§5–6) is separate from vector clocks
  (§7). It stays code-specific and happens after commit (#295).
- Two patches can each be acyclic while their merge is cyclic (§6, after
  Theorem 8). This is why prepare-time checks must lock what they read on
  every node, not just on the owner's.

The semantics models code installation and initialization as separate
events (Definition 10, Theorem 8). This design follows [Sequential code
updates](sequential-code-updates.md) in committing code and values together,
and inherits the formalization follow-up recorded there. Durability is
outside the semantics. Nothing here asks it to change.

**The roadmap** (`docs/plan/roadmap.md`). The first paper claims atomicity for
transactions and code updates, and requires an implementation with no bugs
that affect its consistency claims. Steps 1–6 of "Order of work" serve that
claim: they make the implementation atomic under the failures the semantics
leaves out. Durability, interposition and browser storage come after the
paper. The paper's performance evaluation includes the cost of transactional
updates. Flat, parallel decision delivery changes that cost, so measure after
step 3, and report the decision phase separately from execution.

**[Design for code updates](code-updates.md).** Its "Coordination" section
runs the type checker again when the update commits, against the
declarations installed by then. This design moves that check to prepare,
under locks that keep it valid until the decision. That section should be
updated when #180 lands, and can point here now. Its "Service classes"
section updates every instance of a class. Each instance is then an owner
that must take part, which raises the question of disconnected instances
("Open questions"). Its other sections are unaffected.

**[Sequential code updates](sequential-code-updates.md).** That document
fixes the semantics of an update and leaves the protocol to #180 ("Atomicity
and failure", "Remote participants"). This document supplies the protocol,
choosing owner-evaluated steps, one of the two options it lists. Its
requirements are met as follows:
- staged state belongs to the transaction and is served to reads by other
  nodes ("Write sets with kinds");
- every participant must be able to commit before the update is published
  (the `Prepare` round, "Code updates as prepare work");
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
- **An explicit prepare phase for data transactions now.** It costs a round
  trip on every data transaction, for a benefit that appears only with
  durability. Deferred, with the message already in place for code updates.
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
   acknowledgement (#191, item 3). Options:
   - success once the decision is recorded, with outstanding participants
     reported separately;
   - an error, as after #189;
   - success, with shutdown blocking on or reporting outstanding
     acknowledgements.

   With retry and status queries in place, the first is the honest 2PC
   answer.
2. **Glitch freedom** when locks are released at each node's commit ("Releasing
   locks at each node's commit"). Whether `forward_commit`'s current rule
   guards anything besides transactional reads.
3. **How long outcome records are kept.** They must outlive every possible
   redelivery and retry. With a durable coordinator log, the coordinator can
   drop a record once every participant has acknowledged.
4. **Exactly which locks prepare-time checks take:** definition read locks,
   and whether a per-node code lock is still needed for anything ("Commit
   cannot fail").
5. **Implicit votes or an explicit prepare for data transactions,** decided
   with measurements when durability lands.
6. **Reachability across future DVM boundaries,** which decides where
   interposition is required.
7. **Updates to a service class whose instances may be disconnected**
   ([Design for code updates](code-updates.md), "Service classes"). An
   instance is an owner, not just a dependent. The update could block until
   every instance takes part, or disconnected instances could catch up later
   under the same rule as dependents that didn't vote.

## Order of work

1. Node incarnations, including seeding request ids (#397).
2. Explicit transaction states at each node: a Prepared state, outcome
   records, and the distinct decision responses.
3. Reporting participants with votes, the coordinator's address in requests,
   and flat, parallel delivery (which also addresses the one-at-a-time
   commits in #385).
4. The decision as an obligation: retry, status query, the shutdown contract,
   and the caller-visible outcome. Extend `commit_failure_test.rs` as #191's
   item 7 describes.
5. Release locks at each node's commit, after the glitch-freedom
   verification and its tests.
6. #180 on the shared layer: write-set kinds including staged code, the
   `Prepare` round, checks moved into prepare under definition read locks,
   code-update steps evaluated by their owners (unit J of #390), and
   dependents as voting participants. Update the "Coordination" section of
   [Design for code updates](code-updates.md) to match.
7. Later:
   - durability (log, checkpoint, recovery), and the choice between implicit
     votes and an explicit prepare;
   - interposition at DVM boundaries;
   - durable browser nodes;
   - the stages of disconnected operation.

## Effect on existing issues

- **#191:** the scope grows from "coordinator alive, in memory" to "built for
  durability". The issue's note that durability is out of scope "so we do
  not accidentally design for it here" is superseded: the design now
  deliberately prepares for it, though it still doesn't implement it. Item 2's
  reliance on `Commit` being idempotent for an unknown transaction is
  replaced by outcome records. Items 1 and 4 (the obligation and the status
  query) stand. Item 3 stays open. Flat delivery resolves the
  repeated-decision and intermediate-retirement cases recorded in its
  comments.
- **#180:** resolved through decisions 3–5 on the shared layer, after #191's
  decision-phase work.
- **#54 and #302 notes:** under flat delivery inside a domain, a participant
  hears each decision once. The **covered** answer remains for
  sub-coordinators.
- **#397:** subsumed by node incarnations, though its small fix can land
  first.
