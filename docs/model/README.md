# TLA+ models

The models planned in the
[distributed transactions plan](../plan/distributed-transactions-plan.md)
("Properties, definitions and evidence") live here. They're not run in CI.

| Model | Files | Status |
|---|---|---|
| A0, the abstract spec | `Semantics.tla`, `MCSemantics.tla`, `MCSemantics.cfg`, `MCSkew.cfg`, `MCCycle.cfg`, `MCSparse.cfg`, `MCOpposite.cfg`, `MCAntiDep.cfg` | Fixed programs. The code patch event waits for task SC |
| M1, the decision-protocol model | `Protocol.tla`, `MCProtocol.tla`, `MCProtocolRefine.cfg`, `MCProtocolFaults.cfg`, `MCProtocolCallback.cfg`, `MCProtocolOrphan.cfg`, `MCProtocolCycle.cfg`, `MCProtocolProgress.cfg`, `MCProtocolStatusCommit.cfg`, `MCProtocolWaitDie.cfg`, `MCProtocolNestedCallback.cfg`, `MCProtocolOrphanChain.cfg`, `MCProtocolWitnessFault.cfg`, `MCProtocolWitnessLateWork.cfg`, `MCProtocolWitnessOrphan.cfg` | Fixed scalar programs (`Defs = {}`). M1b (propagation), M1c (vanishing browser originator), and M2 (code updates) stay separate |

## Running TLC

TLC needs Java 11 or later. Download `tla2tools.jar` from the
[TLA+ releases](https://github.com/tlaplus/tlaplus/releases) (these runs used
v1.8.0), then run from this directory:

```bash
java -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCSemantics.cfg MCSemantics.tla
java -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCSkew.cfg MCSemantics.tla
java -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCCycle.cfg MCSemantics.tla
java -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCSparse.cfg MCSemantics.tla
java -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCOpposite.cfg MCSemantics.tla
java -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCAntiDep.cfg MCSemantics.tla
```

`-noGenerateSpecTE` stops TLC from writing a trace module next to the spec.
TLC also writes a `states/` directory, which `.gitignore` doesn't cover. Pass
`-metadir` to put it elsewhere.

Expected results:

| Configuration | Result | States | Time (14 threads) |
|---|---|---|---|
| `MCSemantics.cfg` | No error | 62,053 distinct | about 1.5 minutes |
| `MCSkew.cfg` | No error | 13 distinct | seconds |
| `MCCycle.cfg` | No error | 79 distinct | seconds |
| `MCSparse.cfg` | No error | 74 distinct | seconds |
| `MCOpposite.cfg` | `NoOppositeOrders` **violated** | — | seconds |
| `MCAntiDep.cfg` | `NoCutSkipsAntiDependency` **violated** | — | seconds |

The last two runs must fail:
- `MCOpposite.cfg` shows that two defs can observe two independent
  transactions in opposite orders. If TLC finds no violation, the model is
  more restricted than expected. One possible cause is a global order of
  transactions that the semantics doesn't require (the plan's "No global
  order of transactions"); another is a lost step, such as propagation.
- `MCAntiDep.cfg` shows that a cut is causal, not a prefix of a serialization
  order. `t4` reads `x` through `d2` and writes `y`, then `t1` overwrites
  `x`. Locks order `t4` before `t1`, but their clocks are incomparable, so
  `d1` can show `t1`'s `x` with the `y` from before `t4`. Vector clocks carry
  write-write and write-read causality, not read-write anti-dependencies;
  carrying those would require each writer to learn the clocks of earlier
  readers. If TLC finds no violation, the model is more restricted than
  expected. One possible cause is ordering cuts by conflicts, which
  propagation by vector clocks can't do; another is a lost step, such as
  propagation.

## A0: what it transcribes

A0 transcribes the fragment of the
[draft semantics](../meerkat-semantics.pdf) that the protocol must implement,
for a fixed program graph. It is the specification M1 refines. Each action
names the rule it transcribes:

| A0 | Semantics |
|---|---|
| `ClientTxn(t)` | Client-Transaction (§3.3.1), with `V_base` and the Simultaneous Bump (§7.2) |
| `Propagate(f, c)` | Internal-Propagation (§3.3.2), with the batch criterion of §7.3 in place of explicit histories (Theorem 10 relates the two) |
| `InitState` | The initial configuration (§3.2, §7.1): initial values, zero clocks, each edge retaining its producer's initial pair |
| `EvalAt(n, V)` | Agreement (Definition 7) through Theorem 9: the value of `n` in the cut that clock `V` names |
| `Atomicity` | The plan's atomicity: every clock sees each transaction whole or not at all (Lemma 7) |
| `Agrees` | The plan's glitch freedom: every value, stored or in transit, is the program applied to one cut |
| `Consistency` | The plan's consistency: a transaction's reads come from one cut, `V_base` |
| `Isolation` | The plan's isolation: the conflict graph over committed transactions is acyclic |
| `WritesOrdered` | Definition 8, clause 2: two writes to one var have distinct stamps |
| `QueueKnowsLatest` | Definition 8, clause 7 |
| `GrowingCuts` | One def's successive values use growing cuts |
| `EventuallyComplete` | Value completion (Definition 9) and Theorems 6–7: after the last commit, every def reaches the snapshot value |
| `NoOppositeOrders` | Reachability check (expected to fail): two defs observe two independent transactions in opposite orders |
| `NoCutSkipsAntiDependency` | Reachability check (expected to fail): a cut can contain a transaction without an earlier one that read a var it overwrote |

There is no global order of transactions. Each name has its own store and
clock, and each edge its own queue. The history variables are all per
transaction (`stamp`, `base`, `readSnap`) or per def (`seenAt`), and the
isolation edges come from transactions' clocks, so no property refers to the
order of steps of unrelated transactions.

### Interpretation choices for review

These are the places where the transcription had to choose. The review of
A0 should confirm each one.

1. **Reads use the logically latest snapshot.** §3.3.1 offers two readings
   and picks this one ("our choice"). A transaction reads each def at the
   value it would have with every relevant transaction incorporated, and its
   `V_base` takes that def's clock as the pointwise maximum of its sources'
   clocks, not the def's possibly lagging stored clock. Using the stored
   clock instead makes `Consistency` fail.
2. **A propagation step must strictly advance the def's clock.** §3.3.2 has
   no such premise. §6 takes a step only when it initializes a node or
   strictly grows its history. With equal clocks, the value can't change.
3. **The batch check of §7.3,** not §3.3.2's history condition. The plan
   asks for clocks, and Theorem 10 states the two are equivalent.
4. **Values identify their history.** A var's value is the identifier of the
   transaction that last wrote it. A def's value is the record of its input
   values. So a glitch always shows in the value, and `Agrees` can compare
   values exactly.
5. **Conflicts.** A read of a def reads its sources, which a transaction
   locks (the note in §3.3.1). Conflict edges are computed from `stamp` and
   `base`. `t1 -> t2` holds when `t2` overwrites `t1`'s write, reads it or a
   later write, or overwrites a value `t1` read. The clock order alone misses
   the last kind of edge, which is why the plan states isolation over
   conflicts, and glitch freedom over the clock order. A def's cut is
   therefore causal, not a prefix of a serialization order, as
   `MCAntiDep.cfg` shows.
6. **Pending queues are sets.** Each pair on an edge has a distinct clock, so
   a multiset adds nothing.
7. **The partial order of transactions** is clock domination
   (`Covers(V, t)`, Lemma 8). The plan asks the review to confirm that this
   is the intended order.

### Evidence that the checks have teeth

Each property was checked against a mutated copy of the spec, and TLC
reported the expected result:

| Mutation | Fails |
|---|---|
| Drop the glitch check in `Propagate` | `Agrees` |
| Bump each written var's clock separately instead of one `V_new` | `Atomicity` |
| Leave written vars' clocks out of `V_base` | `Atomicity`, `WritesOrdered` |
| Read a def at its stored clock rather than the snapshot | `Consistency` |
| Read from a snapshot built from written vars only (`MCSkew.cfg`, `MCCycle.cfg`) | `Isolation` |
| The same, with `Isolation` weakened to detect only reciprocal pairs (`MCCycle.cfg`) | Nothing: the weakened check misses the cycle |
| Drop weak fairness on propagation | `EventuallyComplete` |

In `MCSemantics.cfg`, `Isolation` can't fail even under the stale-snapshot
mutation: each transaction's `V_base` includes the clocks of the vars it
writes, and with these four transactions no stale read closes a cycle. The
write-skew pair in `MCSkew.cfg` is an instance where it can. `MCCycle.cfg`
adds the cycle of three transactions the plan asks for (`ta -> tc -> tb ->
ta` under the mutation), which a check for reciprocal pairs alone misses.
`MCSparse.cfg` runs every check on defs whose sources leave out some vars.

A configuration that gives `Deps` a cycle fails at once: the spec's `ASSUME`
checks acyclicity before `Sources` can recurse without end.

### Not modeled

- **Code patches.** The plan lists "a code patch is one event" in A0. The
  draft has separate installation and initialization events, and
  [task SC](../plan/distributed-transactions-plan.md#model-and-spike-tasks) settles the correspondence
  first. The patch event is added here once SC is settled. Version agreement
  for delayed or retained old values is M3.
- **Nodes, locks and messages.** A0 commits each transaction in one step.
  Owners, locks, `Prepare`, `Commit`, message loss and restarts are M1. The
  refinement mapping takes M1's state to A0's at the coordinator's decision.
- **Faults and durability.** A0 has no fault step, as planned ("Faults and
  progress").
- **Unbounded instances.** TLC checks small instances only. Inductive
  invariants (O1) and groundwork for Lean (O4) are optional tasks.

---

## M1: the decision-protocol model (`Protocol.tla`)

M1 models Meerkat's distributed decision protocol for fixed scalar programs
(`Defs = {}`), implementing the design's explicit participant states, outcome
records, duplicate/late work handling, strict two-phase locking with wait-die,
explicit `Prepare`, flat `Commit`/`Abort` delivery, status queries, message
loss/duplication/reordering, and non-durable participant restarts with
incarnations while the coordinator stays alive.

M1 intentionally excludes **M1b** (def propagation and §7.3 glitch freedom
under per-node lock release), **M1c** (separating a vanishing browser
originator from a server coordinator, D6), **M2/M3/M4** (code updates,
finalization, and version/type agreement), durability, and DVM-boundary
interposition (`covered` replies).

### Running TLC on M1

Using TLC v1.8.0 (`2026.12.27.014309`) on OpenJDK 21, run from `docs/model/`:

```bash
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolRefine.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolFaults.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolCallback.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolOrphan.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolCycle.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolProgress.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolStatusCommit.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolWaitDie.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolNestedCallback.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolOrphanChain.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolWitnessFault.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolWitnessLateWork.cfg MCProtocol.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers auto -noGenerateSpecTE \
    -config MCProtocolWitnessOrphan.cfg MCProtocol.tla
```

Pass `-metadir <dir>` to keep TLC's `states/` directory out of `docs/model/`.

### Reproducible results manifest (M1)

| Configuration | Topology & assumptions | Properties checked | Result | States (distinct / generated) | Time (14 threads) |
|---|---|---|---|---|---|
| `MCProtocolRefine.cfg` | 3 nodes (`n0` coord, `n1`/`n2` vars `x`/`y`), 2 conflicting txns (`t1` writes `x,y`; `t2` reads `x` read-only + writes `y`), `MaxRestarts=1`, `AllowPostVoteRestart=FALSE`, `AllowSpontaneousAbort=FALSE`, `AllowStatusQuery=FALSE` | `RefinesA0`, all A0 invariants, all M1 safety invariants | No error | 751,963 / 3,475,705 | 2m 37s |
| `MCProtocolFaults.cfg` | 3 nodes, callback txn (`A -> B -> A` writing `x1`, `y`, `x2`), `MaxRestarts=1`, `AllowPostVoteRestart=TRUE`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE` | All-behaviors decision safety & fault detection (`NoLostCommitAcked`, `AckImpliesApplied`, `NoFalseFault`, `NoPartialWritesPrepared`, `NoSplitOutcomeWithoutLoss`, outcome stickiness) | No error | 119,072 / 504,310 | 17s |
| `MCProtocolCallback.cfg` | Same `A -> B -> A` callback topology, `MaxRestarts=1`, `AllowPostVoteRestart=FALSE`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE` | `RefinesA0`, all A0 + M1 invariants (Scenario 3 pre-vote restart) | No error | 36,494 / 120,859 | 12s |
| `MCProtocolOrphan.cfg` | 3 nodes, nested call `n1 -> n2` (Scenario 4), `MaxRestarts=1`, `AllowPostVoteRestart=FALSE`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE`, `ProgressSpec` | `RefinesA0`, all A0 + M1 invariants, `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased` | No error | 13,189 / 35,934 | 11s |
| `MCProtocolCycle.cfg` | 4 nodes (`n0` coord, `n1`/`n2`/`n3` vars `x`/`y`/`z`), 3 txns (`ta,tb,tc`) forming a potential 3-txn conflict cycle, `MaxRestarts=0`, `AllowSpontaneousAbort=FALSE`, `AllowStatusQuery=FALSE` | `RefinesA0`, `A0Isolation`, all A0 + M1 invariants | No error | 143,144 / 770,509 | 1m 09s |
| `MCProtocolProgress.cfg` | 3 nodes, 1 multi-node txn, `MaxRestarts=1`, `AllowPostVoteRestart=TRUE`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE`, `ProgressSpec` | All-behaviors safety + fault detection, `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased` | No error | 52,065 / 204,251 | 48s |
| `MCProtocolStatusCommit.cfg` | 3 nodes, 1 multi-node txn, `DropCommitTo={"n2"}` (Scenario 5), `MaxRestarts=0`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE`, `ProgressSpec` | `RefinesA0`, all A0 + M1 invariants, `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased`, `StatusQueryCommitsDropped` | No error | 919 / 2,433 | 8s |
| `MCProtocolWaitDie.cfg` | 3 nodes, 2 conflicting txns in opposite lock order (`t1` older: `x -> y`; `t2` younger: `y -> x`), `MaxRestarts=0`, `AllowSpontaneousAbort=FALSE`, `AllowStatusQuery=FALSE`, `FullProgressSpec` | `RefinesA0`, all A0 + M1 invariants, `StartedTxnsEventuallyDecide`, `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased` | No error | 3,200 / 11,630 | 16s |
| `MCProtocolNestedCallback.cfg` | 3 nodes, re-entrant nested callback `n1 -> n2 -> n1` (while `n1` is `ActiveExec`), `MaxRestarts=0`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE`, `FullProgressSpec` | `RefinesA0`, all A0 + M1 invariants, `StartedTxnsEventuallyDecide`, `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased` | No error | 1,021 / 2,857 | 4s |
| `MCProtocolOrphanChain.cfg` | 4 nodes, depth-2 nested chain `n1 -> n2 -> n3` (unreported `n2` in `ActiveExec` waiting on `n3`), `MaxRestarts=0`, `AllowSpontaneousAbort=TRUE`, `AllowStatusQuery=TRUE`, `ProgressSpec` | `RefinesA0`, all A0 + M1 invariants, `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased` | No error | 9,936 / 38,964 | 19s |
| `MCProtocolWitnessFault.cfg` | 3 nodes, 1 txn, `MaxRestarts=1`, `AllowPostVoteRestart=TRUE` | `NoFaultEverReached` (reachability witness) | **Violated** (expected) | 1,777 / 3,958 | 2s |
| `MCProtocolWitnessLateWork.cfg` | 3 nodes, 1 txn, `MaxRestarts=0`, `AllowSpontaneousAbort=TRUE` | `NoLateWorkRefusedAfterOutcome` (reachability witness) | **Violated** (expected) | 78 / 96 | 1s |
| `MCProtocolWitnessOrphan.cfg` | 3 nodes, nested `n1 -> n2`, `MaxRestarts=0`, `AllowSpontaneousAbort=TRUE` | `NoOrphanResolvedByStatus` (reachability witness) | **Violated** (expected) | 289 / 559 | 1s |

The three witness runs must fail:
- `MCProtocolWitnessFault.cfg` confirms that a post-vote restart actually reaches an observable `cFaulted` record on `Commit`.
- `MCProtocolWitnessLateWork.cfg` confirms that a delayed or duplicate `WorkReq` arriving after a `Committed` or `Aborted` outcome record is written (after recorded work replies are dropped) is refused by the outcome record.
- `MCProtocolWitnessOrphan.cfg` confirms that an unreported `ActiveIdle` nested participant (not in `cAbortTargets`) completes cleanup via `StatusQuery` (`orphanResolved` is set in `ParticipantFinishAbort` only when locks are released and `Aborted` is recorded).

### Participant state table (contract for D2)

`Protocol.tla` implements all eight participant states from
[Distributed transactions](../design/distributed-transactions.md) ("Transaction
states at each node"): `Unknown`, `ActiveExec`, `ActiveIdle`, `Prepared`,
`Committing`, `Committed`, `Aborting`, and `Aborted`. (`covered` is reserved
for future DVM-boundary interposition and does not arise under flat delivery.)

| State at participant `n` | `WorkReq` (new vs. repeat) | `Prepare` (`expectedInc` matches) | `Commit` (`expectedInc` matches) | `Abort` |
|---|---|---|---|---|
| `Unknown` | Acquire locks (or die on wait-die), enter `ActiveExec` | Record `Aborted`, vote **no** | Reply **unknown** (fault; no outcome written) | Record `Aborted`, reply **done** (presumed abort) |
| `ActiveExec` | Repeat step id -> recorded reply; new nested callback step -> acquire locks (or die on wait-die), track in `pActiveSteps` | Vote **no** | Reply **refused** (fault) | Stop execution, enter `Aborting` -> `Aborted`, reply **done** |
| `ActiveIdle` | Repeat step id -> recorded reply; new -> acquire locks, enter `ActiveExec` | Become `Prepared`, vote **yes** (with history) | Reply **refused** (fault) | Enter `Aborting` -> `Aborted`, reply **done** |
| `Prepared` | Repeat step id -> recorded reply; new -> refused | Vote **yes** again | Enter `Committing` -> apply at `V_new`, release locks, drop `pReplies`, record `Committed`, reply **done** | Enter `Aborting` -> discard, release locks, drop `pReplies`, record `Aborted`, reply **done** |
| `Committing` | Repeat step id -> recorded reply; new -> refused | Vote **yes** (late repeat) | Wait until `ParticipantFinishCommit` writes `Committed`, then reply **done** | Reply **refused** (committed) |
| `Committed` (outcome record) | `pReplies` dropped; all `WorkReq` refused | Vote **yes** (late repeat) | Reply **done** | Reply **refused** (committed) |
| `Aborting` | Repeat step id -> recorded reply; new -> refused | Vote **no** | Reply **refused** (aborted) | Wait until `ParticipantFinishAbort` writes `Aborted`, then reply **done** |
| `Aborted` (outcome record) | `pReplies` dropped; all `WorkReq` refused | Vote **no** | Reply **refused** (aborted) | Reply **done** |

**Outcome-record lifetime (open question 3):** `pReplies[n][t]` (recorded work
replies for request-id deduplication) is kept only while the transaction is
live and is dropped immediately when `Committed` or `Aborted` is written
(`OutcomeDropsReplyCache`). Thereafter the outcome record itself refuses late
and duplicate work for the remainder of the node's incarnation
(`AbortedOutcomeSticky`, `CommittedOutcomeSticky`). Rejection watermarks wait
for durability.

### Protocol design finding surfaced by M1 (`expectedInc` on `Prepare`, `Commit`, and `StatusQuery`)

During model checking of the `A -> B -> A` callback instance (`StepsCB`), TLC
found a concrete 18-step counterexample when `Prepare` and `Commit` did not
carry the participant's recorded incarnation (`expectedInc`):

1. `n1` (incarnation 1) completes step 1 (`x1`) and step 3 (`x2`); `n2`
   completes step 2 (`y`). The coordinator freezes and sends `Prepare` (or
   decides `Commit`).
2. `n1` restarts (incarnation 2), wiping its in-memory state and locks.
3. A delayed duplicate `WorkReq(step 1)` arrives at `n1` (incarnation 2),
   leaving `n1` `ActiveIdle` with **only `x1`** (missing `x2`).
4. Without an incarnation check on `Prepare`/`Commit`, a delayed `Prepare`
   moves `n1` (incarnation 2) into `Prepared` with partial writes `{"x1"}`
   (violating `NoPartialWritesPrepared`), and a post-vote `Commit` or
   `StatusReply("committed")` would apply `{"x1"}` without `{"x2"}`—corrupting
   atomicity at `n1` even though the coordinator later flags the reply's
   incarnation mismatch.

**Fix modeled in `Protocol.tla` (to carry into D2/D4/D5):**
- `Prepare` and `Commit` carry `expectedInc` (`cPartInc[t][p]`). On
  `inc[n] # m.expectedInc`, a pre-durability participant never prepares or
  commits: `Prepare` discards any recreated `Active` state (entering `Aborting`
  or `Aborted`) and votes `no`; `Commit` replies `unknown` (from `Unknown`) or
  discards recreated state and replies `refused`. (This matches the check the
  design already noted for the deferred last-agent shortcut.)
- `StatusQuery` carries `inc[n]`, and `CoordHandleStatusQuery` answers
  `committed(V_new)` only when `m.inc = cPartInc[t][m.from]`. If a participant
  of a `DecidedCommit` queries from a newer incarnation, the coordinator records
  a fault (if not already acknowledged) and answers `aborted` so recreated
  `ActiveIdle` state is discarded and its locks are released. `StatusReply`
  echoes `inc` so a participant ignores replies from an earlier incarnation.
- Likewise, an `ActiveIdle` participant receiving `StatusReply("committed")`
  follows the `Commit` column of the decision table (refuses and aborts bogus
  state; never commits without having voted).

### Refinement vs. fault detection (the two regimes)

M1 preserves the plan's separation ("Faults and progress"):

- **Refinement without post-vote state loss (`AllowPostVoteRestart = FALSE`):**
  Pre-vote restarts (`ActiveExec`, `ActiveIdle`, `Aborting`) remain enabled and
  abort cleanly. Under the refinement mapping (`absCommitted` = coordinator's
  `DecidedCommit` set; `absStore`/`absClock` reflect unapplied decided-commit
  writers while their write locks are held under strict 2PL), TLC verifies full
  behavioral refinement `RefinesA0` (`A0!SafetySpec`) plus all A0 invariants
  (`A0Atomicity`, `A0ClocksBounded`, `A0WritesOrdered`, `A0Agrees`,
  `A0Consistency`, `A0Isolation`).
- **All-behaviors safety and fault detection (`AllowPostVoteRestart = TRUE`):**
  Post-vote restarts (`Prepared`, `Committing`, and unacknowledged `Committed`)
  are enabled. Refinement to A0 is not asserted (A0 has no state-loss step).
  Instead, M1 verifies on every behavior that:
  - a participant that lost `Prepared`/`Committing` state is never counted as
    committed (`NoLostCommitAcked`, `AckImpliesApplied`);
  - faults and acknowledgements stay disjoint (`FaultAndAckDisjoint`);
  - no fault is raised on `Abort` or without a post-vote restart before
    acknowledgement (`NoFalseFault`, distinguishing `lostPostVote` from
    `lostUnackedOutcome`, where a node applies `Commit` locally and restarts
    before the coordinator receives `done`);
  - no non-restarted participant aborts while another commits
    (`NoSplitOutcomeWithoutLoss`), and no participant prepares partial writes
    (`NoPartialWritesPrepared`).

### Assumptions inherited from draft PR #408 (A0)

Because M1 is stacked provisionally on draft PR `#408`, it inherits these A0
assumptions; if `#408` changes before merge, re-verify them in `Protocol.tla`:

1. **`Defs = {}` instantiation of `Semantics.tla`:** `Protocol.tla` instantiates
   `Semantics` with `Defs <- {}`, `Deps <- [f \in {} |-> {}]`, and empty
   `retained`/`pending`/`seenAt`. Any change to `Semantics.tla`'s constants,
   `ASSUME` clauses, `ClientTxn`, or variable tuple `vars` requires updating
   the `INSTANCE Semantics WITH ...` block in `Protocol.tla`.
2. **Non-empty transaction write sets (`TxW[t] # {}`):** Inherited from
   `Semantics.tla`'s `ASSUME`. Individual participants may be read-only (as in
   `MCProtocolRefine.cfg`, `MCProtocolWaitDie.cfg`, and `MCProtocolCycle.cfg`),
   and hold their read locks until the decision (strict 2PL), while each
   transaction writes at least one var.
3. **A0's clock and value conventions:** `V_base` takes the pointwise maximum
   over `TxR[t] \cup TxW[t]`, `V_new` bumps every written var simultaneously,
   var values equal the writing transaction id, and isolation is defined over
   clock-derived conflict edges (`A0!Conflict`).
4. **No fault step and no code-patch event in A0:** A0 has no fault transition
   (driving M1's split between refinement and all-behaviors safety) and no code
   patch event yet (waiting on task SC).

### Evidence that M1's checks have teeth

Each mutation was applied to a copy of `Protocol.tla` and checked with TLC:

| Mutation | Configuration | Fails |
|---|---|---|
| Drop `expectedInc` guard on `Prepare` | `MCProtocolCallback.cfg` | `NoPartialWritesPrepared` |
| Accept `"unknown"` `Commit` reply as acknowledged delivery | `MCProtocolProgress.cfg` | `NoLostCommitAcked` |
| Skip incarnation consistency check on `WorkReply` (Scenario 3) | `MCProtocolCallback.cfg` | `NoPartialWritesPrepared` |
| Release a read-only participant's read lock at `Prepare` (break strict 2PL) | `MCProtocolCycle.cfg` | `RefinesA0` (`A0!SafetySpec` action property) |
| Omit writing `Aborted` outcome record on `Unknown + Abort` (Scenario 4b) | `MCProtocolStatusCommit.cfg` | `AbortedOutcomeSticky` |
| Reply `"done"` immediately on entering `Committing` (before local apply) | `MCProtocolProgress.cfg` | `CommittedOutcomeSticky` |
| Omit read-only participant's history from `PrepareReply` (`hist = Zero`) | `MCProtocolCycle.cfg` | `A0Consistency` |
| Retain `pReplies` after writing `Committed` outcome record (open question 3) | `MCProtocolStatusCommit.cfg` | `OutcomeDropsReplyCache` |
| Drop weak fairness on `ParticipantSendStatusQuery` (Scenario 4) | `MCProtocolOrphan.cfg` | `DecidedLocksEventuallyReleased` |
| Drop weak fairness on `ParticipantSendStatusQuery` (Scenario 5) | `MCProtocolStatusCommit.cfg` | `DecisionEventuallyResolves`, `DecidedLocksEventuallyReleased`, `StatusQueryCommitsDropped` |
| Disable wait-die conflict death (`MustDieOnConflict == FALSE`) | `MCProtocolWaitDie.cfg` | `StartedTxnsEventuallyDecide` |

### Progress checks: verified vs. remaining

**Verified in M1 (under weak fairness and bounded restarts `MaxRestarts`):**
- `DecisionEventuallyResolves`: once `Coord` decides `Commit` or `Abort`, every
  known participant eventually reaches `cAcked` or (on `Commit` after post-vote
  restart) `cFaulted` (`MCProtocolProgress.cfg`, `MCProtocolOrphan.cfg`,
  `MCProtocolOrphanChain.cfg`, `MCProtocolStatusCommit.cfg`,
  `MCProtocolWaitDie.cfg`, `MCProtocolNestedCallback.cfg`).
- `DecidedLocksEventuallyReleased`: once decided, every node—including
  unreported `ActiveIdle` and multi-hop `ActiveExec` nested participants
  (`n1 -> n2 -> n3`) via `StatusQuery`—eventually releases all locks for the
  transaction (same six configs).
- `StatusQueryCommitsDropped` (Scenario 5): with direct `Commit` delivery to
  `n2` suppressed (`DropCommitTo = {"n2"}`), `n2` still learns `V_new` and
  commits via `StatusQuery` (`MCProtocolStatusCommit.cfg`).
- `StartedTxnsEventuallyDecide`: under `FullProgressSpec` without restarts,
  two conflicting transactions in opposite lock order (`x -> y` vs. `y -> x`)
  never deadlock under wait-die (`MCProtocolWaitDie.cfg`), and a re-entrant
  nested callback (`n1 -> n2 -> n1` while `n1` is `ActiveExec`) completes and
  decides (`MCProtocolNestedCallback.cfg`).

**Remaining progress checks (not covered by M1):**
1. **Multi-transaction execution progress with restarts and spontaneous aborts:**
   `MCProtocolWaitDie.cfg` verifies `FullProgressSpec` on 2 conflicting
   transactions with `MaxRestarts = 0`, whereas `MCProtocolProgress.cfg` and
   `MCProtocolOrphan.cfg` verify post-decision `ProgressSpec` with
   `MaxRestarts = 1` on 1 transaction. Combining `FullProgressSpec` with
   multiple concurrent transactions, restarts, and explicit RPC timeout
   fairness (for a lost in-flight `WorkReq` not retried) remains unchecked at
   larger scale.
2. **Explicit lossy-channel / periodic-retry timers:** Message loss,
   duplication, and reordering are modeled via a monotonic `msgs` set with weak
   fairness on receive handlers (encoding eventual reachability after finite
   losses), rather than an explicit bounded-loss channel with timer-driven
   retries.
3. **Wait-die starvation and retry loops (#345):** Each `t \in Txns` models one
   attempt (a dying transaction aborts without retrying under a bumped
   iteration). Freedom from writer/retry starvation is tracked in `#345`.
4. **M1b progress (`EventuallyComplete` under flat per-node lock release):**
   Def propagation after each participant releases its locks at its own commit
   belongs to M1b (before D3).
5. **M1c progress (vanishing browser originator, D6):** Coordinator abort on
   originator silence past a deadline, and server participants reaching an
   outcome after a browser disappears, belongs to M1c (before D6).
6. **Durability recovery progress (post-paper):** Coordinator restart recovery
   and durable participant recovery wait for durability.
7. **Unbounded instances / inductive proofs (O1):** TLC explores bounded
   configurations only (3–4 nodes, 1–3 transactions, at most 1 restart).
