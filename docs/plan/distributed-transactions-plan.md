# Implementation plan: distributed transactions (#191, #180)

Status: plan for review, 2026-12-28. No implementation has started. The
contract is the design in
[Distributed transactions](../design/distributed-transactions.md). This plan
groups the work into feature milestones, each a stopping point for the first
paper with its own semantics, implementation and evidence. Beneath them it
orders reviewable slices, says when each open question must be answered, and
plans the model checking, spikes and conformance checks that give confidence
the implementation meets the semantics. Recheck the issues and code named
here before starting a slice.

## Outcome and scope

When the paper's committed milestones (1–3) are complete:
- data transactions and interface-preserving code updates commit through one
  decision layer: standard two-phase commit with presumed abort, an explicit
  `Prepare`, and flat delivery that the coordinator retries until every
  participant answers;
- a transaction a browser starts is coordinated by its server once it reaches
  beyond the browser, so closing or reloading the page can't leave server
  participants waiting for a decision;
- code updates finalize and freeze before `Prepare`, and every input a
  consumer uses agrees with the producer version its history selects and
  with the type its declaration expects (version agreement);
- the properties the paper claims (atomicity, isolation, consistency and
  glitch freedom) have written definitions tied to the
  [draft semantics](../meerkat-semantics.pdf), with bounded model checks,
  adversarial tests and selected trace validation as evidence that the
  implementation meets them.

Milestones 4 and 5 add type and kind changes, first on one node and then
across nodes, with interface-dependency registration and voting dependents.
They are stretch goals for the paper.

[The roadmap](roadmap.md)'s first paper claims atomicity for transactions and
code updates, and needs an implementation with no bugs that affect that
claim. Decided for this plan:
- the paper commits to milestones 1–3, with server coordination of
  transactions a browser starts (D6) in milestone 1. Milestones 4 and 5 join
  the target only if the early investigation of milestone 4's semantic risks
  supports the schedule (2026-12-28, replacing the 2026-12-27 decision that
  put cross-node type and kind changes on the critical path);
- feature scope is reduced before the evidence connecting the semantics, the
  protocol and the implementation;
- #180, atomic code updates across nodes, lands before the paper, for
  updates that preserve interfaces;
- Jonathan Aldrich owns the correspondence between the plan's combined code
  and value events and the draft semantics (task SC), consulting Anrui;
- the paper's implementation freeze is targeted for 3–6 months from
  2026-12-27;
- the formal model is written in TLA+.

All nodes in the paper's scope belong to one DVM; code installation waits for
all subscribers to the affected bindings within that consistency boundary.
Out of scope: durability, interposition at DVM boundaries, durable browser
nodes and disconnected operation, all after the paper. The last-agent
shortcut stays deferred unless measurement (S2) justifies it. Tables and the
case-study UI proceed alongside the milestones as application support; the
paper distinguishes their implementation status from the scalar fragment the
semantic results cover.

## Feature milestones

Each milestone groups a feature's semantics, implementation and evidence.
The milestones are scope choices, not claims about what the current code
does. They are numbered to keep them apart from the sequential plan's units
(B, C, D2, E1, …) and this plan's slices (D0–D6, J1–J5).

| Milestone | Feature boundary | Slices and units | Evidence |
| --- | --- | --- | --- |
| **1. Distributed data transactions with fixed code** (committed) | Scalar vars, defs and actions across nodes; transactional reads and glitch-free propagation. No code update runs during the covered executions. Includes transactions a browser starts (D6), reviewed as a separate slice | D0–D6 | A0, M1, M1b, M1c; the fixed-program properties; safety and conditional progress for D5 and D6; S1; trace validation of decision delivery and status recovery; S2's transaction and propagation costs |
| **2. Sequential code updates on one node** (committed) | Expression initializers, staged reads, def replacement, final evaluation and atomic publication, initially in an explicitly isolated single-node configuration. Member kinds, value types and latent-effect bounds are preserved, and updates outside that subset are rejected before publication (task IB) | The sequential plan's A, B, C, D1, X, E1, E2, F, task 12 and I; task IB; V1's local part | SC (combined code and value events, initializer footprints); source order, reads that see earlier steps, final validation and rollback; version agreement for local consumers (M3); the sequential plan's regression matrix, as it applies to milestone 2 |
| **3. Distributed updates that preserve interfaces** (committed) | Milestone 2's updates spanning owners, including A, then B, then A again. Every member keeps its interface: kind, value type, latent effects and write capabilities | J1–J3, task IB, and V1's remote part | M2; the code-update extensions of the properties; version agreement across propagation (M3); trace validation of finalization; S2's cost of distributed updates |
| **4. Interface-changing updates on one node** (stretch) | Type and kind changes, including their effect on stored functions and actions, within a closed set of local dependencies | The sequential plan's D2, H1 and H2 | Effect-system rules, intermediate checking environments, final compatibility and higher-order obligations; tests of migrations and of incompatible retained code |
| **5. Distributed interface-changing updates** (stretch) | Milestone 4's changes spanning owners and remote clients | J4, J5 (the sequential plan's H3), and G if peer imports are in scope | M4 (registration, dependent voting, registration races, cross-node type and version agreement); trace validation of registration races; scenario 1 |

Milestone 1 supplies the decision layer for 3 and 5. Milestone 2 supports 3
and 4, and 5 combines 3 and 4. Milestones 1 and 2 can proceed in parallel.

**Stopping statements.** What the paper could claim if work stopped after
each committed milestone:
1. Distributed transactions over scalar vars, defs and actions are atomic,
   conflict-serializable and glitch-free while code is fixed, under the
   stated failure model: the coordinator stays alive, a browser originator
   may vanish, and nothing is durable. These claims cover executions in
   which no participant loses its state after voting. When one does,
   including a browser that loses its local writes after voting, the loss
   is never reported as a successful delivery, and the coordinator reports
   a fault if it observes the loss. Evidence: bounded model checks,
   adversarial tests and trace validation of selected executions, or
   model-derived fault-injection tests if TV falls back.
2. In addition, code updates on one node apply atomically and in source
   order, each step seeing the earlier ones, against a semantics that
   combines installation and initialization, in an isolated single-node
   configuration. If work stops here, updates outside that configuration
   are rejected before publication rather than left on today's path, which
   commits locally and then forwards. Milestone 2's completion contract
   specifies how the configuration is established and how other cases are
   rejected. Checking only whether an update forwards declarations isn't
   enough: a local declaration can read remote inputs or have remote
   consumers.
3. In addition, interface-preserving code updates commit atomically across
   owners on the same decision layer as data transactions, with version
   agreement for every consumer.

**Completion contract.** Each milestone gets a short section in this plan
("Completion contracts"), written before its implementation starts and kept
current:
- **Scope:** accepted programs, excluded cases and how they're rejected
  before publication, observations, and failure assumptions. Milestone 2's
  says how its isolated single-node configuration is established. Milestone
  1's gives the reachability assumptions its progress properties need
  ("Faults and progress").
- **Semantics:** the rules and claims involved, and their correspondence
  with the draft.
- **Implementation:** the execution paths it enables and the restrictions it
  enforces.
- **Evidence:** arguments, bounded model checks, adversarial tests and
  conformance checks, each labeled by strength. Bounded exploration, tested
  executions and a general theorem establish different things.
- **Evaluation:** a representative example and measurements.
- **Stopping statement:** as above.

A milestone is complete only when its evidence exists and supports its
stated scope. Each milestone's evidence work starts with its design: specify
the observations, obligations, model boundary and acceptance scenarios
first, and use them to find design problems before the feature is enabled.
There is no separate verification phase after the features are built.

## Completion contracts

Drafts for milestones 1 and 2, 2026-12-28, for review before their
implementation starts. Milestone 3's is written before J2.

### Milestone 1: distributed data transactions with fixed code

**Scope.**
- *Accepted programs:* services with scalar vars, defs and actions, spread
  over server nodes and browser clients. Transactions come from actions,
  `@test` blocks and client statements. They include transactional reads,
  compute-on-read across nodes, and propagation to defs on other nodes.
- *Excluded:*
  - Executions in which a code update runs. Updates still work as on main,
    but the claims don't cover executions that contain one, so nothing is
    rejected.
  - Tables, which the implementation supports as application support
    outside the semantic claims.
  - Interposition at DVM boundaries.
- *Observations:* the committed value of each var at its owner; each value a
  def publishes, at every node that receives it; each value a transaction
  reads; and the outcome the caller sees (success once the decision is
  recorded, faults through diagnostics `@test` can see).
- *Failure assumptions:* the coordinator is a server and stays alive. Once
  D6 lands, a browser originator, whose server coordinates its
  transactions, may vanish at any point. An exit with deliveries still
  outstanding past the shutdown deadline loses them and is excluded, as a
  coordinator crash would be (question 1). Participants may
  refuse, be slow or unreachable, or restart: before voting, the transaction
  aborts; after voting, the loss is never reported as a successful delivery.
  Messages may be lost, duplicated or reordered. Nothing is durable.
  Progress additionally assumes that each outstanding participant becomes
  reachable again, in the same or a new incarnation, that retries and
  handlers run, and that each originator finishes or falls silent ("Faults
  and progress").

**Semantics.** Client-Transaction (§3.3.1), Simultaneous Bump (§7.2) and the
glitch-freedom check (§7.3), with the partial order of transactions their
clocks define. The claims are the fixed-program rows of "The properties":
atomicity, isolation, consistency, glitch freedom and progress. A0
transcribes the rules; its review confirms that the clock order is the
intended order of transactions, and that isolation is stated over conflicts.

Atomicity, isolation, consistency and glitch freedom are claimed for
executions in which no participant loses its state after voting: none
restarts after voting, and no browser originator vanishes after voting with
local writes. M1's refinement is checked on the same executions ("Faults and
progress"). Before durability, either event loses the participant's prepared
writes. For those executions the claim is the weaker safety property: the loss is never
reported as a successful delivery, and the coordinator records a fault if
it observes the loss. Reporting a fault doesn't restore atomicity.

**Implementation.**
- *Enabled by D0–D6:* prompt failure detection; incarnations; explicit
  states and outcome records; participant reporting and flat, parallel
  delivery; a `Prepare` round for every distributed transaction; the
  decision as an obligation, with retries and status queries; and server
  coordination for transactions a browser starts.
- *Enforced:* strict two-phase locking, with read-only participants holding
  their locks until the decision; a no vote from a participant still
  executing or holding no state; refusal of work under an aborted
  transaction, and of `Commit` to an Active participant once D4 lands; an
  **unknown** reply to `Commit` reported as a fault. Neither the read-only
  optimization nor the last-agent shortcut is enabled. Transactions on one
  node send nothing and are unchanged.

**Evidence,** by strength:
- *Review:* Jonathan Aldrich's review of A0's transcription
  (`docs/model/Semantics.tla` and its README), consulting Anrui, as "The
  abstract spec (A0) and the protocol model (M1)" assigns it. It is the
  link between the models and the semantics.
- *Argument:* with strict two-phase locking, the coordinator's decision can
  serve as the commit point. Until a participant applies the decision it
  holds its locks, so no other transaction can tell whether the writes have
  been applied. The argument is written down with the models; the
  refinement mapping relies on it.
- *Bounded model checks* (TLC, each configuration in the manifest):
  - M1 refines A0 on behaviors without a restart after a vote, and its
    safety property holds on every behavior;
  - the conflict graph stays acyclic in the three-transaction configuration;
  - glitch freedom holds on M1b, and the opposite-orders state is reachable
    on A0 and on M1b;
  - on M1c, the coordinator's abort on silence and the originator's request
    for the decision never both take effect;
  - the progress properties hold on M1 and M1c under fairness.
- *Adversarial tests:* the design's scenarios 3–7; lost decision and status
  messages followed by restored connectivity; a browser disappearing at each
  stage; #191's item 7 tests; S1's tests; diamonds and cycles of
  participants (#302); D5's shutdown at its deadline, with outstanding
  deliveries reported, and an **unknown** reply to `Commit` that a `@test`
  block observes as a fault; and D6's `test_browser.py` case, in which a
  click whose transaction writes server state commits, and closing the page
  mid-transaction leaves the server usable.
- *Conformance:* trace validation of decision delivery and status recovery,
  on in-process multi-node tests. If TV falls back (task TV), its
  model-derived fault-injection tests satisfy this item, and the claim is
  stated as model-derived testing, not as conformance of recorded
  executions to the model.
- *Not provided:* checks beyond bounded instances (O1 is optional);
  durability.

**Evaluation.** A representative example across two or three server nodes
and a browser client, with a def over vars on several nodes, such as the
transfer and `mid_view` shapes from #191 or the todo case study. S2's
measurements, after #385 is fixed: execution, `Prepare` and `Commit` times;
loopback and emulated wide-area round trips; scaling with contention and
with participants; propagation with and without the glitch-freedom check.
A comparison point such as DREAM belongs to the paper's evaluation and
isn't required for completion.

**Stopping statement.** As in "Feature milestones", item 1.

**To settle before implementation,** none of which blocks starting D0, D1,
A0 or M1:
- how long outcome records are kept (question 3), before D2 merges;
- the status-query interval and the shutdown deadline, before D5;
- the form of fault diagnostics that `@test` sees, before D5;
- D6's silence deadline, before D6.

### Milestone 2: sequential code updates on one node

**Scope.**
- *Configuration:* an isolated single node, which no other node can read
  from or be read by. On the CLI, that is a run that doesn't serve (no
  `--server`), doesn't watch (no `--watch`, which connects to receive
  change notifications), and imports no remote service: such a node never
  listens or dials, so no peer can subscribe to its members, and it reads
  none of theirs. In tests, it is a `TestNode` with no network. The node
  applying an update checks the condition when the update starts: no
  network layer, and no remote services. The check doesn't depend on
  the flags, so it also catches a mode that connects for another reason.
  The node runs one update at a time, and each update's steps run
  sequentially.
- *Accepted updates:* update blocks, and `atomic` blocks of sequential
  updates, with expression initializers. Steps declare new vars and defs, or
  redeclare existing ones: a var takes its new initializer's value, and a
  def is replaced. Reads see earlier steps in source order. Defs get a final
  evaluation (from I), and the update is published atomically. Other
  statements in `atomic` blocks, such as `let`, assignments, `insert` and
  new services, are unit K and outside this milestone. Every member keeps
  its kind, its value type and its latent-effect bounds (task IB).
- *Excluded, and how:*
  - Updates outside IB's subset, rejected before any initializer runs.
  - Table declarations in updates, reported as unsupported until T2.
  - An interim restriction until I lands, gone at completion: updates that
    read a def needing staged code or recomputation, which E2 refuses as
    unsupported before any initializer runs.
  - Updates on a node outside the isolated configuration. While milestone 3
    is under way they keep main's behavior, outside the claim. Only if the
    checkpoint when milestone 1 completes ("Critical path, checkpoints and
    risk") decides to stop at milestone 2 is the isolation check built:
    such updates are then rejected before any initializer runs, and the
    check and its tests become part of completion.

  Every rejection leaves state and services unchanged.
- *Observations:* member values and def values after each update; values
  read by later steps of the same update; `@test` assertions; and the
  inputs local consumers combine, for version agreement.
- *Failure assumptions:* one node. A failed step aborts the update and rolls
  it back. A crash loses everything, as nothing is durable.

**Semantics.** Patches (§5); `atomic` blocks as sequential composition
(§3.3.4); version agreement (§5.1, Definition 12, and §6); and the combined
code and value event, whose correspondence with the draft is task SC. The
claims are the "Staged observations", "Combined events" and "Version
agreement" rows of "The properties", restricted to one node.

**Implementation.**
- *Enabled:* the sequential plan's A, B, C, D1, X, E1, E2, F, task 12 and I;
  task IB; V1's local part.
- *Enforced:* IB's restrictions; E2's refusals until I; table steps until
  T2; the isolation check, only if the checkpoint stops work here.

**Evidence,** by strength:
- *Arguments:* SC's correspondence between combined events and the draft;
  a short argument that IB's subset preserves interfaces; M3's local part,
  or a reviewed argument for version agreement with local consumers.
- *Tests:* the cases of the sequential plan's regression matrix that apply
  to milestone 2's units and subset, with IB's rejections in place of
  successful kind and type migrations, and table, unit K and cross-node
  cases deferred to later milestones; source order (`var y =
  x; var x = 2;` gives `y == 1`); repeated declarations; reads of earlier
  steps; rollback leaving services usable; IB's tests; V1's local tests (a
  same-type replacement with retained inputs and unchanged clocks, and an
  unchanged producer combined with an updated one); a table declaration in
  an update reported as unsupported, leaving state unchanged; and, if it is
  built, the isolation check rejecting an update on a node with a network
  layer or a remote service.
- *Not provided:* a model of update execution itself. On one node it is
  sequential, so tests and SC's argument carry it; models start with
  milestone 3's M2.

**Evaluation.** A live update to a running single-node application, such as
the todo case study's services run from the REPL (`-f ... --interactive`,
without `--server`, `--watch` or `-i`) or in a `TestNode` with no network:
replace a def and add a var whose initializer reads existing state. The
browser UI needs `--server`, so it waits for milestone 3. Measure the time
to check and apply an update as it grows, and the cost of a rolled-back
update.

**Stopping statement.** As in "Feature milestones", item 2.

**To settle before implementation:** nothing further. IB lands with E2
(Task IB). If the checkpoint stops work at milestone 2, the isolation check
goes where an update starts to apply, in `try_apply`.

## Current implementation evidence

Checked 2026-12-28 on `main`, after #399 merged. Paths are under
`meerkat-lib/src/`.

| Area | Current behavior | Replaced by |
| --- | --- | --- |
| `runtime/exec/commit.rs` `decide` | Sends `Commit` or `Abort` to participants one after another, one attempt each, no retry | D3, D5 |
| `runtime/exec/commit.rs` `forward_commit` | Tree delivery: a participant forwards the decision to the nodes it called, and holds its locks until they have committed | D3 |
| `runtime/exec/commit.rs` `abort_participants` | Logs a failed abort; "retrying the abort is #191" | D5 |
| `runtime/txn.rs` `TxnState` | Active, Committing, Aborted. No Prepared state distinct from an idle Active one, and no outcome records | D2 |
| `runtime/txn.rs` `TxnEntry::participants_frozen` | Freezes commit recipients before commit | D3, D4 |
| `runtime/manager/mod.rs` `begin_participant_commit` | Refuses to commit while an execution is still running (`active_execs == 0` guard) | D4 (becomes a no vote) |
| `runtime/manager/mod.rs` `commit_stamp` | Computes `V_new` from `participant_history` reported in `ActionResponse` | D4 (histories reported with votes) |
| `net/types.rs` `MeerkatMessage` | `ActionResponse` carries `history` and `writes`; responses carry `success` flags (#178) | #178's PR, then D1, D2, D3 |
| `runtime/update.rs` `try_apply` | Evaluates initializers, installs and commits locally, then sends `UpdateServiceRequest` as source text (`format_update_source`) | J1, J2, J3 |
| `runtime/update.rs` `install` | Reruns static checks and `check_graphs` at commit | J3 (checks move to finalization) |
| `runtime/manager/mod.rs` `admit_update` | A remote owner installs and commits on its own; it never votes | J2, J3 |
| Request ids | Restart from the same seed after a node restarts (#397) | D1 |

Tests to extend: `meerkat-lib/tests/commit_failure_test.rs` (a bare network
peer stands in for a participant), `participant_commit_order_test.rs`,
`suspended_action_test.rs`, and `scripts/test_mkn.py`.

## Decisions, and when the rest are answered

The design's open questions, with the point by which each must be settled:

| Question | Answer by | How |
| --- | --- | --- |
| 1. What the caller sees after the decision | Decided | Success once the decision is recorded. Faults (an **unknown** reply to `Commit`) are reported through diagnostics that `@test` can see. Shutdown waits for outstanding deliveries, up to a deadline, and reports any still outstanding. That narrows the window without closing it: an exit with deliveries outstanding loses them, as a coordinator crash would. Before durability, "recorded" means in memory |
| 2. Glitch freedom when each node releases its locks at its own commit | Before D3 | Model M1b and spike S1 |
| 3. How long outcome records are kept | Before D2 merges | An in-memory rule, checked by M1. Recorded work replies go when the outcome record is written. The rejection watermark waits for durability |
| 4. Which locks final checks take | Before J3 | With the sequential plan's unit B (union locks) and E1 |
| 5. Which state is durable | After the paper | — |
| 6. Reachability across DVM boundaries | After the paper | — |
| 7. Updating service-class instances that may be disconnected | Before J4, if service classes exist by then | Otherwise deferred |

Flat delivery means each participant releases its locks when it commits,
because no node forwards the decision any more. So the glitch-freedom check
(design step 6) gates flat delivery itself (D3). It is not a later
performance slice.

## Properties, definitions and evidence

The paper needs crisp definitions of the properties Meerkat enforces, and
evidence that the implementation meets them. The semantics is primary: the
question for the implementation is whether its protocol implements the
semantics. A full proof is out of scope. The plan uses the standard TLA+
refinement pattern, as in Lamport's `TwoPhase` spec, which refines the
abstract `TCommit`.

### The abstract spec (A0) and the protocol model (M1)

**A0, `Semantics.tla`,** transcribes the fragment of the semantics the
protocol must implement:
- a client transaction commits as one atomic step (§3.3.1,
  Client-Transaction);
- every write is stamped with one `V_new` (§7.2, Simultaneous Bump);
- propagation delivers `(value, clock)` pairs, and a def accepts a batch only
  if it passes the glitch-freedom check (§7.3);
- a code patch is one event (§5). The plan's patches install code and
  initialize values in one event, which the draft treats as separate events;
  task SC settles the correspondence before M2 relies on it.

Each action carries a comment naming the rule it transcribes. Jonathan
Aldrich reviews the transcription, consulting Anrui. That review is the link
between the model and the semantics: it checks definitions, not proofs.

**M1, `Protocol.tla`,** models the decision protocol at the implementation's
level of detail:
- Active (idle and executing), Prepared and Committing states, and outcome
  records;
- `Prepare`, `Commit`, `Abort` and status queries, with Aborted records for
  unknown transactions;
- the freeze, late and repeated work, and replies to repeated request ids;
- message loss, duplication and reordering;
- restarts that lose state, and incarnations, assuming the coordinator stays
  alive.

A refinement mapping takes M1's state to A0's. A transaction's commit point
is the coordinator's commit decision. A0's per-node stores hold the writes of
decided transactions, even where a participant hasn't applied them yet: it
still holds its locks, so no transaction can observe the difference.

That argument needs every participant, read-only ones included, to hold its
locks until the decision: strict two-phase locking. If a read-only
participant released its read lock at `Prepare`, another transaction could
overwrite and commit what it read before the first transaction's decision.
The history would still be conflict-serializable, but at the lock point
rather than the decision, and the mapping would need a prophecy of the
decision. So milestones 1–3 keep strict two-phase locking, and the
read-only optimization waits for durability (D4).

### Faults and progress

The mapping can't cover a participant that restarts after voting. Before
durability, that restart loses the prepared writes and locks, and A0, which
transcribes the semantics, has no step for the loss. A0 gets no fault step,
so its transcription stays the semantics as written. M1's properties are
split, following Gray and Lamport's separation of safety from progress under
availability assumptions:
- **Refinement** is checked on behaviors in which no participant restarts
  after voting. Restarts before a vote, which end in an abort, stay in.
- **Safety, on every behavior.** An **unknown** reply, or a reply under
  another incarnation, is never accepted as delivery of the decision. A
  participant that lost its prepared state is never counted as committed,
  and the coordinator records a fault when it observes either reply. The
  coordinator may never observe one: with arbitrary message loss it may
  never hear from the participant again, and a restart after a participant
  acknowledged the commit isn't seen by a delivery obligation that has
  already retired. So the property is that no lost state is ever reported as
  a successful delivery, not that every loss is diagnosed.
- **Conditional progress,** checked as temporal properties under fairness.
  Assume that each outstanding participant's node eventually becomes
  reachable from the coordinator again, in the same or a new incarnation,
  and that retries and message handlers eventually run. Communication among
  whichever nodes happen to stay live is not enough. Then every outstanding
  decision ends in an acknowledgement or, from a new incarnation, an
  observable terminal fault. Prepared participants, and Active ones of
  decided or orphaned transactions, resolve through status queries and
  release their locks. An Active transaction whose originator is still
  executing is not cleaned up: progress for it is conditioned on the
  originator finishing, or, with D6, falling silent past the deadline. With
  M1c: server participants reach an outcome after a browser originator
  vanishes.
- **Excluded behavior:** permanent partitions, a participant that never
  returns (its obligation stays outstanding and is reported at shutdown),
  loss of the coordinator (other than a browser originator, under D6), and
  loss of in-memory state after it was acknowledged.

Once durability lands, the restart keeps the prepared record, the refinement
restriction goes away, and refinement covers every behavior.

### No global order of transactions

Meerkat deliberately leaves transactions that touch disjoint vars unordered,
for performance. Two defs may see sequences of values implying that two such
transactions happened in opposite orders, and the semantics allows it. So:
- A0 has per-node stores and per-message propagation, as the semantics does,
  not one global store and history. TLA+ behaviors interleave steps, but no
  property refers to the order of steps of unrelated transactions.
- Properties use the partial order the semantics defines with vector clocks
  (§7.2): T1 precedes T2 when T2's `V_new` dominates T1's, meaning T2
  transitively read or overwrote T1's writes. Confirm this is the intended
  order when reviewing A0.
- The clock order misses one kind of conflict: T1 reads x, then T2 overwrites
  x. Locks still order those two. So isolation is stated over conflicts, and
  glitch freedom over the clock order. Confirm this when reviewing A0 too.
- A sanity check, run with TLC: a state in which two defs have observed two
  independent transactions in opposite orders is reachable in A0 and in M1b.
  Neither model may rule it out, because that would impose a global order the
  semantics doesn't require.

### The properties

A *cut* is a set of committed transactions closed downward under the clock
order. The properties for fixed programs come first, defined over A0 and
checked on M1 and M1b (milestone 1):

| Property | Definition | Evidence |
| --- | --- | --- |
| Atomicity | For each transaction, every node that owns one of its writes applies all of them, or none does. Every observation sees a cut that contains all of a transaction or none of it. Before durability, lost state after a vote is never reported as a successful delivery | Refinement of A0 by M1 on behaviors without a restart after a vote, a `TCommit`-style invariant, and M1's safety property on all behaviors |
| Isolation | Conflicting transactions (sharing a var, at least one writing it) are ordered by locks, and the conflict graph over committed transactions is acyclic, so they are conflict-serializable. No total order is asserted on transactions that don't conflict. Each transaction's reads come from one cut | An invariant on a history variable: the conflict graph is acyclic, in a configuration where a three-transaction cycle could form |
| Consistency | A def's transactional read equals its function applied to the inputs in the transaction's cut | Invariants on A0 |
| Glitch freedom | Each value a def publishes equals its function applied to the inputs of some cut. This is §7.3's condition that no input lags the merged clock on a shared source. One def's successive values use growing cuts. Different defs may choose cuts that correspond to different orders of unordered transactions | A clock-based invariant on M1b, and the opposite-orders reachability check |
| Progress | Under the assumptions in "Faults and progress", every decision ends in an acknowledgement or a terminal fault, and the locks of decided and orphaned transactions, and of those whose originator finishes or falls silent, are eventually released | Temporal properties on M1 and M1c, with fairness |
| Durability | After the paper | — |

Code updates extend them (milestones 2 and 3; 4 and 5 as stretch goals):

| Extension | Definition | Evidence |
| --- | --- | --- |
| Staged observations | A read during an update sees a protected base, a cut held by its locks, overlaid with the update's own earlier steps in source order. No other transaction sees the overlay. Derived caches that depend on a staged step are invalidated | M2; the staged read–write–read test (J2) |
| Definition conflicts | Conflicts include definition reads and binding changes, ordered by definition locks, as well as var reads and writes. With milestone 5, registration conflicts too. The conflict graph stays acyclic | M2's conflict-graph invariant, extended; the `f := g` / `g := f` test (J3) |
| Combined events | A patch that installs code and initializes values is one event whose causal history and conflict footprint include its initializers' reads. `var y = x` and `var x = 2` are not independent merely because they name different destinations | Task SC |
| Version agreement | Every input a consumer uses agrees with the producer version selected by the consumer's history and with the type its declaration expects (the draft's §5.1, Definition 12, and §6). Historical values stay valid under compatible historical selections, so a consumer may combine an unchanged member's original version with another member's new one. Data clocks don't identify code versions: a code-only replacement can leave every source clock unchanged, so a version needs its own identity, as in the draft's generation fencing (§5) | M3, or a reviewed argument with targeted tests, covering same-type replacements as well as type and kind changes |
| Retained code | With milestones 4 and 5: retained code stays well typed against the current bindings, including stored functions and actions | M4; the sequential plan's H-unit tests |

### Model and spike tasks

Each gates the slices named:

- **A0 and M1** (milestone 1). Start now. M1 must pass before D2 merges, and
  its state table is the one D2 implements. Both live in `docs/model/`. They
  are not in CI at first. The transcription review must resolve the
  [transactional def-read history question](../design/code-version-model-gap.md#transactional-reads-must-carry-the-computed-snapshots-history):
  a freshly computed snapshot carries its actual read history even when the
  def's reactive cache is stale. Coordinate the ordinary Client-Transaction
  rule and clock rule with SC's treatment of initializer reads.
  Resolve the fixed-code static/evaluated-read mismatch raised in #408 before
  M1's refinement mapping relies on A0's reads, locks and base clock (before
  D2). Compare the disciplines on a guarded def, record counterexamples, and
  choose a justified model amendment or implementation correction. M3 reuses
  that decision for changing code; propagation subscriptions remain separate.
- **M1b, propagation and per-node commit** (milestone 1). Before D3. Adds
  def delivery with vector clocks and the §7.3 check, checks glitch freedom
  in its cut form when each node releases its locks at its own commit, and
  runs the opposite-orders check.
- **M1c, an originator that can vanish** (milestone 1). Before D6. Separates
  the originator from the coordinator and lets the originator disappear at
  any point. Checks that the coordinator's abort on silence and the
  originator's request for the decision can't both take effect, and, as a
  progress property, that every server participant reaches an outcome.
- **S1, glitch-freedom tests** (milestone 1). Before D3, alongside M1b. The
  design's two tests, written against the current code:
  - delay one participant's `Commit`, and check that no def publishes a value
    combining the transaction's write at one participant with the old value
    at another (the pending queues in `DepState`);
  - check that a def computed on read, whose inputs span nodes, takes locks on
    them rather than combining values cached from propagation.

  Use `mid_view` from #191. Either flat delivery is safe as it stands, or a
  `DepState` fix becomes slice D3a.

  Both checks pass on current code
  (`meerkat-lib/tests/independent_commit_test.rs`). The propagation check covers
  both commit orders; the transactional-read checks commit `mid` first while
  delaying `rc`. The tests check every value `mid_view` installs, from a log
  `mid` writes as it installs them (`Manager::def_installs`). `mid_view` keeps
  its old value until the other participant's input arrives with the
  transaction's clock. A later
  read sends a locked lookup to the delayed participant. Under wait-die, an
  older reader waits for that participant's commit, and a younger one dies on
  each attempt, never committing a value from the cache. So no D3a is
  planned. A younger reader that exhausts its retries while a commit is
  delayed is a liveness question (#345), which today's tree delivery has too.
  The tests stand in for the delayed participant with a network peer, so D3
  should rerun them with real nodes once flat delivery exists.
- **SC, combined code and value events** (milestone 2). Owner: Jonathan
  Aldrich, consulting Anrui. The sequential design leaves open how its
  combined install-and-initialize commits correspond to the draft's separate
  installation and initialization events, including how initializer reads
  enter causal history and conflict footprints. Deliverable: an extension of
  the draft semantics, or a written correspondence argument, with the
  examples above. Starts at milestone 2's entrance, which is now. Due before
  M2 is accepted as evidence and before milestone 2 is declared complete. It
  doesn't block Track D, E1 or E2. The
  [model-gap assessment](../design/code-version-model-gap.md#remaining-obligations-after-sc)
  separates acceptance of SC's event design from its formal rule changes and
  the remaining clock, observation, and refinement obligations.
  Prefer code as data in the logical contract: patches write declaration
  coordinates and evaluations observe their own declarations, carrying one
  complete causal stamp. SC/M3 must decide the runtime encoding and counter
  rules, checked against M2's finalization needs, before J3 implements them.
  Tagged coordinates are the reference-model preference; paired runtime maps
  are acceptable if they preserve the same complete stamp. Unification does
  not itself fix stale read history or prove correspondence under graph changes.
- **M3, version agreement (#295)** (milestones 2 and 3). Start before
  milestone 2's implementation relies on it. Models values from old code
  that are delayed or retained across a patch, including same-type
  replacements with unchanged data clocks, and checks glitch freedom and
  consistency across versions. The design's fixed-graph argument doesn't
  cover this. Prefer a TLA+ extension of the A0/M1 framework, with selected
  runtime traces checked using TV's approach, avoiding another reference
  formalism. Alternative: a reviewed argument with #295's targeted tests;
  record that evidence limitation if chosen.
  Cover complete code/data event stamps, dependency addition/removal, and the
  mapping from cached and queued values to immutable declaration versions,
  including failed recomputation. Include the
  [cross-channel causality counterexample](../design/code-version-model-gap.md#cross-channel-causality-counterexample):
  a patch's defs must preserve its initializer-read data history through later
  reads and writes before claiming SC Alternative B's causal guarantee.
  Extend A0/#408's decision on evaluated versus static dependency
  observations. State safety separately from progress under queue
  and receipt bounds; bounded checks do not establish an unbounded clock
  correspondence theorem. Receipt dimensions count distinct causal identities,
  including tombstones, rather than patches; progress assumptions must bound
  both footprint and counters. The
  [assessment](../design/code-version-model-gap.md#remaining-obligations-after-sc)
  gives the proof obligations and alternatives. Milestones 4 and 5 extend
  this work to type and kind changes.
- **M2, code updates** (milestone 3). Before J3. After SC settles the patch
  event.
  - Add finalize, freeze and prepare, refining A0's patch event, with one
    complete code/data stamp and consistent publication of the unchanged
    ancestors used to finalize defs (I/J3).
  - Include all affected subscribers in the single-DVM installation completion
    condition. Cover discovery and registration races, and an unreachable
    subscriber preventing successful installation; do not assume owner votes
    alone establish completion.
  - Staged observations over a protected base, and definition locks.
  - Code versions as tokens. The invariant: version agreement, as defined
    above. A consumer combining an unchanged producer with an updated one
    stays reachable.
  - Covers acceptance scenario 2, and scenario 3 in its code-update form.
- **M4, registration and interface changes** (milestone 5, stretch). Before
  J4. Adds types as tokens, registration and dependent voting, with the
  invariant that no retained code runs against a binding of another type.
  Covers scenario 1 and the registration race.
- **TV, trace validation** (milestones 1, 3 and 5). Log protocol events from
  the runtime (transaction id, state transitions, messages) in in-process
  multi-node tests (`TestNode`s on one tokio runtime, with one recorder that
  orders events and deterministic fault injection), and check the traces
  against the models with TLC, following the trace validation method of
  Cirstea, Kuppe, Merz and others. TLC looks for a behavior of the model
  that matches each trace, so a mismatch is either a step the code took
  that the protocol doesn't allow, or an inaccuracy in the model. Required
  for decision delivery and status recovery (milestone 1), finalization
  (milestone 3), and registration races (milestone 5, stretch). Trace
  validation checks recorded executions against the specification; it
  doesn't prove the Rust code correct. `test_mkn.py` stays an end-to-end
  test: aligning logs from separate processes, with no shared order, would
  blow up the interleavings TLC must consider.

  The fallback is a deterministic fault-injection harness whose assertions
  are derived from the model. It is weaker evidence: passing assertions show
  that a run satisfied the properties asserted, not that each step was one
  the protocol allows, so a step taken in the wrong state can pass until
  another interleaving exposes it. TV is staged so that the fallback costs
  nothing extra and the stronger claim stays possible:
  1. With D2 to D5, build the shared parts first: deterministic fault
     injection, and M1's invariants as Rust assertions on `Manager` state
     after each step. Both are needed either way.
  2. In the instrumentation PR after D3 (about one slice), log events under
     M1's action names, so the trace spec that maps events to actions stays
     small.
  3. Attempt TV for decision delivery and status recovery, the paths
     milestone 1's atomicity claim depends on. Start with one short trace:
     one decision, one lost `Commit`, then recovery through a status query.
  4. Fall back only if that trace still doesn't validate after about a week
     and the mismatches are mostly artifacts of the mapping rather than
     findings. Likely causes: one handler taking several M1 steps, or one
     step spanning several `.await`s, which forces hidden steps into the
     trace spec until TLC's search is slow or too permissive to mean much;
     M1 changing faster than the trace spec can follow; or the schedule.

  Falling back is a decision recorded in this plan, before the milestone it
  affects is declared complete. The fallback then satisfies a
  completion contract's conformance item, and the milestone's claim and
  stopping statement say "model-derived testing" instead of trace
  validation.
- **S2, measurement.** For milestone 1, after D5: the cost of the decision
  phase and of the `Prepare` round, reported separately from execution and
  `Commit`, and the cost of glitch-free propagation. For milestone 3, after
  J3: the cost of distributed updates. Design the experiments with milestone
  1's completion contract:
  - emulated wide-area round trips as well as loopback, since loopback hides
    the `Prepare` round's cost;
  - scaling with contention and with the number of participants;
  - ablations such as propagation without the glitch-freedom check, and a
    comparison point such as DREAM, as the roadmap suggests.

  It feeds the paper's questions about the cost of transactional updates and
  of glitch-free propagation, and decides whether to revisit the last-agent
  shortcut and the read-only optimization. #385's stream-per-message cost
  must be fixed first, or it dominates every latency measured.
- **From the sequential plan:** D1 (checking without execution, milestone 2)
  and D2 (the effect system, milestone 4).

**Configurations and manifest.** Each model check runs on a configuration
chosen for the property it checks, rather than one instance for all:
- atomicity, refinement and safety: 2–3 nodes, 2 vars, 2 transactions, at
  most one restart;
- glitch freedom and the opposite-orders witness: 3 nodes, two defs, each
  reading vars on two nodes, and 2 independent transactions;
- isolation: 3 transactions over 3 vars, where a conflict cycle could form if
  locking were wrong;
- progress: the smallest of these, with fairness.

`docs/model/README.md` is the manifest. It records the tool versions, each
configuration, its assumptions, the properties checked and the results, and
how to rerun them. Update it whenever a model changes.

### Optional, if time permits

These add confidence for the paper:
- **O1, inductive invariants for atomicity,** checked with Apalache or proved
  with TLAPS, beyond TLC's bounded instances.
- **O2, the semantics' theorems in cut form.** If the semantics states
  atomicity or glitch freedom as theorems, restate them in A0 as TLA+
  properties with the same cut definition, so the model's checks are visibly
  the semantics' claims, at bounded sizes.
- **O3, conformance tests.** Turn A0 traces and model counterexamples into
  tests in `meerkat-lib/tests/semantics/`, next to the `dep_*` and `update_*`
  cases.
- **O4, groundwork for Lean.** Keep A0's definitions close enough to the
  semantics for a later Lean formalization to reuse.

## Slices

Each slice must build on native and wasm, and keep existing behavior except
for its stated change. A slice may take several PRs when that keeps each
reviewable; its issue closes when the integrated tests pass. Fold a helper
into its first user rather than landing it alone. Tests force interleavings
with barriers or readiness signals, not sleeps, and check what can be
observed afterward, including that the services involved still work.

### Track D: the decision layer (#191; milestone 1)

Independent of the sequential units; it can start now.

| Slice | Change | Evidence before merge |
| --- | --- | --- |
| D0: failure detection | #367 (fail the waiter on `NetworkEvent::SendFailed`) and #336 (RPC deadlines from arrival time). Retries in D5 depend on both | Each issue's own tests. Lands before D5 |
| D1: incarnations | A node's incarnation changes on every restart, and seeds its request ids (#397). Every reply under a transaction carries it, and so does every report of a participant. The coordinator records each participant's incarnation at first contact, and a node checks the nodes it calls itself. Reconcile with #174 (reply routing) | A restarted node's late replies don't match new requests. A restart between two calls to the same node, within one hop, is detected |
| D2: explicit states | A Prepared state; Committed and Aborted outcome records, including for an `Abort` of an unknown transaction; work refused under an aborted transaction; a repeated request id answered from its recorded reply; the `Prepare` and decision reply types (done, covered, unknown, refused; yes, no). #178's removal of `success` flags lands as its own PR before D2, since it touches many tests. Recorded replies to work requests are kept only while the transaction is live: once it has a Committed or Aborted record, that record refuses later work, so they can be dropped. Delivery is still sequential. The coordinator doesn't send `Prepare` until D4, so until then an idle Active participant still accepts `Commit` as an implicit yes vote, as it does today. D4 removes that row, and from then on the table refuses `Commit` to an Active participant | The state table matches M1, apart from that interim row. Every row of the design's decision table has a test. `Abort` before the first work request leaves no state (scenario 4, second part) |
| D3: flat delivery | Replies report the participants below them, with incarnations. Requests carry the coordinator's address. The coordinator delivers to every participant in parallel, replacing `forward_commit`'s tree, so each node releases its locks at its own commit. Removes `Work::ForwardCommit` and `Work::ForwardAbort` (and with them the keepalive asymmetry of forwarded commits). Addresses the sequential commits in #385. Two PRs: participant reporting and the coordinator's address, then flat delivery. TV's instrumentation follows as its own small PR | S1's tests and M1b pass. Diamonds and cycles of participants (#302) get one delivery each. Existing commit-order tests are updated, not deleted |
| D4: `Prepare` for data transactions | Freeze when the originator's action returns, then one parallel `Prepare` round. A participant still executing votes no, as does one with no state. Removes D2's interim implicit vote, so `Commit` to an Active participant is refused. Every participant, read-only ones included, reports its read history with its vote and holds its locks until the decision. `V_new` is computed from reported histories. The read-only optimization (release at prepare, skip phase 2) waits for durability, as in the design's "Presumed abort", where it saves log writes; see "The abstract spec (A0) and the protocol model (M1)" for why | Scenarios 3 (in its data form: A, then B, then A again, with A restarted between), 6 and 7. No change to single-node transactions, which send nothing |
| D5: the decision as an obligation | A pending-decision set on `Manager`, retried with backoff off the call stack. Status queries from Prepared participants and from idle Active ones; a committed reply carries the `Commit` payload. The shutdown contract. The caller-visible outcome from question 1. Likely several PRs: retry ownership, status recovery, then shutdown and the caller's outcome | M1's progress properties. #191's item 7 tests in `commit_failure_test.rs` (refuse N `Commit`s then accept; stay down past the deadline; duplicate `Commit`). Scenarios 4 and 5. Lost decision and status messages, then restored connectivity. TV on decision delivery and status recovery. Closes #191 in its narrowed scope |
| D6: server coordination for browser transactions (#402) | A browser coordinates a transaction while it stays local. Before its first remote request, it registers the transaction with its server (the one it connected to), which becomes the coordinator and holds the decision obligation. The browser still drives execution, votes as a participant for its own writes, and asks the server for the decision. The server aborts an undecided transaction whose originator stays silent past a deadline; an originator still executing keeps it alive. The design's "Requirements on the in-memory design now", item 3 | M1c passes. Tests with a node in the browser's role that disappears before registering (servers hold nothing), while executing (the server aborts at the deadline), after asking for the decision (server participants all commit or all abort, and release their locks), and after voting with local writes (a reported fault; servers unaffected). A `test_browser.py` case: a click whose transaction writes server state commits through the server, and closing the page mid-transaction leaves the server usable |

Order: D0, D1 and #178's reply cleanup in parallel, then D2, D3, D4, D5,
D6. D4 needs D3's participant reporting, because before it the coordinator
knows only the participants it called itself. So D3 lands as two PRs:
participant reporting and the coordinator's address first, then flat
delivery. If S1 holds up flat delivery, D4 can follow D3's first PR, sending
`Prepare` to every reported participant directly while decisions still
travel down the tree. D6 needs
D3's coordinator address in requests, D4's votes and D5's obligation. D5
alone doesn't make transactions a browser starts safe against a closed tab;
D6 does, and the paper's claim for them waits for it.

### Task IB: enforcing the committed subset (milestones 2 and 3)

Milestones 2 and 3 claim only updates that preserve every member's
interface, and nothing enforces that yet. E2 keeps main's behavior for
same-type replacements, including type-preserving def-to-var changes, which
change kind. Bounds carried in types are design work for the effect-system
investigation (the sequential plan's D2, milestone 4). IB enforces the
subset conservatively, without bringing that design forward. Before any
initializer runs, an update is rejected as unsupported if it:
- changes a member's kind, including a type-preserving def-to-var or
  var-to-def change;
- changes a member's value type;
- replaces a function- or action-valued member with one whose latent reads
  or writes, or the member types they expect, aren't covered by the old
  one's;
- replaces a member whose bounds IB can't establish, or redeclares a var
  that holds functions or actions.

The existing effects analysis (`runtime/graphs/effects.rs`) summarizes the
reads of functions, but it gives actions no summary (`Expr::Action` yields
none) and records no writes. So IB extends it with the minimum needed: an
action's reads and writes, with the member types it expects, collected from
its body and, transitively, from the actions and functions it calls when
the analysis can resolve the callee. When it can't, as for a call through a
function- or action-valued var or a parameter, the bounds aren't
established and a replacement is rejected. That keeps updates to what an
action does in the committed milestones, while higher-order cases wait for
the effect system (milestone 4).

This narrows main's current behavior on purpose. Existing tests of
def-to-var changes, such as the `test_update_def_to_var_*` tests in
`update_integration_test.rs` (#264), are updated to expect the rejection, or
gated, until milestone 4 relaxes IB. IB lands with E2 for
milestone 2 and applies to J3's updates for milestone 3; milestone 4 relaxes
it as H1 and H2 land. Milestone 2's completion contract states the exact
rules. Tests:
- a kind change is rejected, including a type-preserving def-to-var change;
- a type change is rejected;
- replacing a function or action with one that reads or writes members
  beyond the old one's, or expects other types for them, is rejected,
  including an action that writes an additional member;
- replacing a function, or an action whose callees are all resolved, with a
  body inside those bounds is accepted;
- replacing an action that calls through a function- or action-valued var
  is rejected, because its bounds can't be established;
- each rejection happens before any initializer runs, and leaves state and
  services unchanged.

### Slice V1: version fencing (#295; milestones 2 and 3)

M3 models version agreement, but something must implement it. A same-type,
interface-preserving update can change what a def computes, for example
`update A { pub def d = y + 1; }`, without changing any data clock. A
consumer, local or remote, can then mix a delayed or retained value from
the old code with values from the new code. V1 first writes #295's
scenarios against main. Where they fail, or where no argument from commit
and propagation order covers a case, it implements the draft's generation
fencing (§5): values carry the code version that produced them, in update
messages, `DepState` and `dep_cache`, and a consumer accepts a value only if
it agrees with the version its history selects. Cases that an argument does
cover get the reviewed argument instead (M3's alternative).

V1 is its own slice, in one or more PRs. Its local part comes before
milestone 2 claims version agreement, and its remote part before J3 does.
Evidence: #295's scenarios; a same-type replacement with delayed and
retained old values and an unchanged data clock, whose incompatible old
inputs are rejected; and a consumer combining an unchanged producer's
original version with an updated producer's new one, which is accepted.

### Track C: code updates (#180; milestones 3 and 5)

These slices replace unit J of the
[sequential plan](sequential-code-updates-plan.md). J1 needs only E2's step
representation. J2 and J3 need the sequential plan's B, C (#293), E1, E2 and
I, and Track D through D5; J3 also needs V1. J4 and J5 (stretch) also need
its D2, H1 and H2.

J3 uses the stamp encoding and counter rules settled by SC/M3. For the current
paper, all Meerkat nodes are in one DVM: installation enforces consistency and
waits for all subscribers to the affected bindings, including passive ones.
M2/J3 must specify subscriber discovery, registration races and the completion
condition, alongside owner coordination. Verify that an unreachable subscriber
cannot be silently excluded to report successful installation, and that delayed
old values remain fenced when it reconnects. J4 adds interface-changing
compatibility obligations.

The [roadmap's disconnected-operation work](roadmap.md#later-priorities) is
after the paper. The anticipated DVM boundary would retain strict consistency
and waiting inside a DVM, while allowing subscribers outside it to lag without
blocking installation. Cross-DVM interposition, mixed program versions,
translation, retention/rejoin policy and offline-write reconciliation remain
future work, discussed in the
[model-gap assessment](../design/code-version-model-gap.md#installation-alternatives-and-disconnected-operation).

| Slice | Change | Evidence before merge |
| --- | --- | --- |
| J1: structured steps on the wire | Code-update steps travel as the structured steps the checker and runtime consume, replacing `format_update_source` (#286, and unit J's original direction). Stable names rather than interner symbols, so the same form serves storage later. After E2 fixes the step representation | Remote updates carry actions, lambdas, `fold`, tables and `if` operands. Round-trip tests |
| J2: staged code, evaluated by owners | Staged code becomes a kind of write, beside var writes and table appends. Each owner evaluates its own steps as a participant. Reads from other nodes see staged bindings, types, code and values. Commit applies every kind as a deterministic redo. Remote staged execution stays disabled for user programs until J3 lands, as the sequential plan requires; tests reach it directly | A staged read, write and read again across owners A, then B, then A: later reads see earlier steps, derived caches are invalidated, and other transactions never see staged state. A failed step leaves services usable and releases locks |
| J3: finalize, freeze, prepare | Final def evaluation (from I) and final checks run in finalization, before any vote, under definition read locks on every node (question 4). Finalized def values get the clock and retained inputs propagation would give them. Replaces committing locally and then forwarding. Two reviews if needed: distributed final evaluation and cache handling, then final validation, locking and publication. Atomic code updates are claimed only after both | M2 passes. Scenario 2, and scenario 3 in its code-update form. The `f := g` / `g := f` pair on two nodes: the cyclic combined result can't commit, and a later valid transaction succeeds. A same-type replacement with delayed and retained old values on another node, with an unchanged data clock, checks version agreement (M3), and a consumer combining it with an unchanged producer still accepts both. TV on finalization. Closes #180 for interface-preserving updates, and #267 across nodes |
| J4: interface-dependency registration (stretch) | A node that loads code depending on a remote member registers with its owner (#166), naming members read or written, directly or latently, with expected kind and type. Registration is a transaction taking definition read locks. Owners report registered dependents; dependents finalize and vote. Active remote watches register too (coordinate with #317), and withdrawal shares #108's unsubscribe message. Needs the sequential plan's D2 (the effect system) for stored functions. Registration's transactional lifecycle and its use in voting may be separate PRs | M4's registration race. A stored function and an action that read or write a remote member without subscribing to it are consulted. TV on registration races |
| J5: cross-node type and kind changes (stretch) | The sequential plan's H3, on this protocol, with #295's fencing | Scenario 1. #295's scenarios for delayed old values and retained inputs. Completes milestone 5 |

### Acceptance scenarios

The seven scenarios in the design's "Acceptance scenarios" section, and the
added cases, by slice and milestone:

| Scenario | Slice | Milestone |
| --- | --- | --- |
| 1. Latent dependents and registration races | J4, J5 | 5 |
| 2. Work after another participant is ready | J3 | 3 |
| 3. Restart between steps | D4 (data form), J3 (code-update form) | 1, 3 |
| 4. An unreported Active participant | D2 (abort before work), D5 (status queries) | 1 |
| 5. Commit learned only through a status query | D5 | 1 |
| 6. Restart during a data transaction's execution | D4 | 1 |
| 7. Work delayed past a commit | D4 | 1 |
| Lost decision and status messages, then restored connectivity: participants release their locks, duplicate decisions are harmless, committed status replies carry the common `V_new` | D5 | 1 |
| Two defs observing independent transactions in opposite orders (allowed); longer conflict cycles (forbidden) | M1b; the isolation configuration | 1 |
| A browser that disappears at each stage | D6 | 1 |
| A staged read, write and read again across A, then B, then A | J2 | 3 |
| A same-type replacement with delayed and retained old values and an unchanged data clock: the incompatible old inputs are rejected | V1 (local and remote consumers), J3 | 2, 3 |
| A consumer combining an unchanged producer's original version with an updated producer's new one is accepted | V1, J3 | 2, 3 |
| Updates outside the committed subset (kind changes, type changes, functions or actions whose effects exceed the old ones or can't be established) are rejected before publication | IB | 2, 3 |
| Competing `f := g` and `g := f` on different nodes | J3 | 3 |

The design's earlier tests (delayed `Commit` delivery, transactional
compute-on-read, glitch freedom) are S1's.

## Sequencing with other work

- **In parallel from the start:**
  - milestone 1: Track D, A0, M1 and S1, with A0's transcription reviewed;
  - milestone 2: the sequential plan's B, C and D1, then E1 and E2, and
    task SC;
  - as soon as E1 lands, the early investigation of milestone 4: the
    sequential plan's D2, the effect-system design and prototype;
  - the case-study work (tables T1 and T2, the UI in #271), which doesn't
    depend on this plan.
- **Theory, tracked outside this plan:** the roadmap's theorems (type
  soundness, atomicity for transactions and code updates, glitch freedom)
  for milestones 1–3's fragment, including how §7's vector clocks combine
  with §§5–6's code versions. This plan's definitions, A0 and task SC
  depend on them, so their schedule must converge with the milestones
  before the freeze. Track them in a separate theory plan.
- **Before the paper's performance evaluation (S2):** D5; #385's stream per
  message, fixed early enough not to delay S2, since it would dominate every
  latency measured; and wait-die fairness (#345) if it distorts the
  results.
- **After the paper:** durability, including which state is durable (see the
  roadmap); interposition; durable browser nodes; disconnected operation;
  hardening (#169, #99, #240, #241); the read-only optimization, with
  durability; and the last-agent shortcut, if S2 justifies it.

## Critical path, checkpoints and risk

The committed target's schedule is decided by milestone 3:
- E1 → E2 → I → J2 → J3, with J1 alongside once E2 lands;
- SC before M2, and M2 before J3;
- M3 and V1 (#295) before milestone 2 relies on version agreement, and
  their remote part before J3 claims it for remote consumers.

Track D, D6 included, finishes well before J2 needs it, and milestone 1 is
the paper's evidence for data transactions either way.

The stretch chain, using the sequential plan's units, is D2 → H1 → #295 →
H2 → J4 → J5. #295 comes before H2, or lands with it, as the sequential plan
requires. Until #295 concludes, H2 and H3 enable no type or kind change whose
values reach consumers on other nodes; those cases stay unsupported.

**Checkpoint when milestone 1 completes.** Reassess the committed chain
against the paper's freeze. If milestone 3 is at risk, decide whether to
stop at milestone 2 and record the decision here.

**Checkpoint when the effect-system investigation (the sequential plan's
D2) reports.** Decide whether milestone 4, and then 5, join the paper's
target, based on its semantic risks and the schedule. Record the decision
here.

## Issue closure

- #397 after D1.
- #178 after its own PR, which lands before D2.
- #191 after D5, in its narrowed scope: a participant that restarts after
  voting is never reported as a successful delivery, and recovering from it
  waits for durability.
- #402 after D6.
- #295 after V1.
- #180 after J3, for interface-preserving updates, and #267 across nodes.
  Cross-node type and kind changes stay tracked by #166 and unit J of #390,
  so they remain visible if milestones 4 and 5 slip past the paper.
- #166 after J4 (stretch).
- Unit J of #390 after J3 for milestone 3, and fully after J5 (stretch).

Every slice's PR runs the full regression set in
[AGENTS.md](../../AGENTS.md): formatting, clippy with warnings as errors, the
wasm32 check, `cargo test --workspace`, `scripts/test_mkn.py` and the browser
test.

## Related documents to update

- [Distributed transactions](../design/distributed-transactions.md): open
  question 1 is recorded as decided, and "Order of work" points here (done in
  this plan's PR). Keep it current as slices change the design.
- [Sequential code updates plan](sequential-code-updates-plan.md): unit J
  points here, and its units are assigned to milestones (done in this plan's
  PR).
- [Design for code updates](../design/code-updates.md): its "Coordination"
  section changes when J3 lands.
- #390's checklist: unit J points here.
