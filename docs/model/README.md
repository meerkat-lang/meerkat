# TLA+ models

The models planned in the
[distributed transactions plan](../plan/distributed-transactions-plan.md)
("Properties, definitions and evidence") live here. They're not run in CI.

| Model | Files | Status |
|---|---|---|
| A0, the abstract spec | `Semantics.tla`, `MCSemantics.tla`, `MCSemantics.cfg`, `MCSkew.cfg`, `MCCycle.cfg`, `MCSparse.cfg`, `MCOpposite.cfg`, `MCAntiDep.cfg` | Fixed programs. The code patch event waits for task SC |
| M1, the protocol model | `Protocol.tla` | Not started |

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
