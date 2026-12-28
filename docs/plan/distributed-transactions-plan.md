# Implementation plan: distributed transactions (#191, #180)

Status: plan for review, 2026-12-28. No implementation has started. The
contract is the design in
[Distributed transactions](../design/distributed-transactions.md). This plan
orders the work into reviewable slices, says when each open question must be
answered, and plans the model checking and spikes that give confidence the
implementation meets the semantics. Recheck the issues and code named here
before starting a slice.

## Outcome and scope

When this plan is complete:
- data transactions and code updates commit through one decision layer:
  standard two-phase commit with presumed abort, an explicit `Prepare`, and
  flat delivery that the coordinator retries until every participant answers;
- a transaction a browser starts is coordinated by its server once it reaches
  beyond the browser, so closing or reloading the page can't leave server
  participants waiting for a decision;
- code updates also finalize and freeze before `Prepare`, and cross-node type
  and kind changes are validated by the owners and by registered dependents;
- the properties the first paper claims (atomicity, isolation, consistency
  and glitch freedom) have written definitions tied to the
  [draft semantics](../meerkat-semantics.pdf), and model-checking evidence
  that the protocol meets them.

[The roadmap](roadmap.md)'s first paper claims atomicity for transactions and
code updates, and needs an implementation with no bugs that affect that
claim. Decided for this plan (2026-12-27):
- #180, atomic code updates across nodes, lands before the paper;
- so do cross-node type and kind changes, which puts #166 (registration),
  voting dependents, the effect system (D2 of the sequential plan), H1–H3 and
  #295 on the critical path;
- so does server coordination of transactions a browser starts (D6);
- the paper's implementation freeze is targeted for 3–6 months from this
  plan;
- the formal model is written in TLA+.

Out of scope: durability, interposition at DVM boundaries, durable browser
nodes and disconnected operation, all after the paper. The last-agent
shortcut stays deferred unless measurement (S2) justifies it.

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
| `net/types.rs` `MeerkatMessage` | `ActionResponse` carries `history` and `writes`; responses carry `success` flags (#178) | D1, D2, D3 |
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
| 3. How long outcome records are kept | Before D2 merges | An in-memory rule, checked by M1. The rejection watermark waits for durability |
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
- a code patch is one event (§5).

Each action carries a comment naming the rule it transcribes. Anrui reviews
the transcription. That review is the link between the model and the
semantics: it checks definitions, not proofs.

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

The mapping can't cover a participant that restarts after voting. Before
durability, that restart loses the prepared writes and locks, and A0, which
transcribes the semantics, has no step for the loss. So the two are checked
apart:
- **Refinement** is checked on behaviors in which no participant restarts
  after voting. Restarts before a vote, which end in an abort, stay in.
- **Fault reporting** is an invariant of M1 alone, checked on every behavior:
  once a participant that voted yes has lost its state, the transaction
  can't finish with that participant counted as committed, and the
  coordinator records a fault diagnostic. So a restart after a vote is
  never a silent partial commit.

A0 gets no fault step, so its transcription stays the semantics as written.
Once durability lands, the restart keeps the prepared record, the
restriction goes away, and refinement covers every behavior.

TLC checks both, and M1's other invariants, on small instances: 2–3 nodes,
2 vars, one def reading across nodes, 2 transactions, and at most one
restart.

### No global order of transactions

Meerkat deliberately leaves transactions that touch disjoint vars unordered,
for performance. Two defs may see sequences of values implying that two such
transactions happened in opposite orders, and the semantics allows it. So:
- A0 has per-node stores and per-message propagation, as the semantics does,
  not one global store and history. TLA+ behaviors interleave steps, but no
  property refers to the order of steps of unrelated transactions.
- Properties use the partial order the semantics defines with vector clocks
  (§7.2): T1 precedes T2 when T2's `V_new` dominates T1's, meaning T2
  transitively read or overwrote T1's writes. Anrui confirms this is the
  intended order when reviewing A0.
- The clock order misses one kind of conflict: T1 reads x, then T2 overwrites
  x. Locks still order those two. So isolation is stated over conflicts, and
  glitch freedom over the clock order. This also goes to Anrui.
- A sanity check, run with TLC: a state in which two defs have observed two
  independent transactions in opposite orders is reachable in A0 and in M1b.
  Neither model may rule it out, because that would impose a global order the
  semantics doesn't require.

### The properties

A *cut* is a set of committed transactions closed downward under the clock
order. Each property is defined over A0 and checked on M1:

| Property | Definition | Evidence |
| --- | --- | --- |
| Atomicity | For each transaction, every node that owns one of its writes applies all of them, or none does. Every observation sees a cut that contains all of a transaction or none of it. Before durability, lost state after a vote is a reported fault, never a silent partial commit | Refinement of A0 by M1 on behaviors without a restart after a vote, a `TCommit`-style invariant, and M1's fault-reporting invariant on all behaviors |
| Isolation | Conflicting transactions (sharing a var, at least one writing it) are ordered by locks, and the conflict graph over committed transactions is acyclic, so they are conflict-serializable. No total order is asserted on transactions that don't conflict. Each transaction's reads come from one cut | An invariant on a history variable: the conflict graph is acyclic |
| Consistency | A def's transactional read equals its function applied to the inputs in the transaction's cut. With M2: retained code stays well typed against the current bindings | Invariants on A0 |
| Glitch freedom | Each value a def publishes equals its function applied to the inputs of some cut. This is §7.3's condition that no input lags the merged clock on a shared source. One def's successive values use growing cuts. Different defs may choose cuts that correspond to different orders of unordered transactions | A clock-based invariant on M1b, and the opposite-orders reachability check |
| Durability | After the paper | — |

### Model and spike tasks

Each gates the slices named:

- **A0 and M1.** Start now. M1 must pass before D2 merges, and its state table
  is the one D2 implements. Both live in `docs/model/`, with a README on
  running TLC. They are not in CI at first.
- **M1b, propagation and per-node commit.** Before D3. Adds def delivery with
  vector clocks and the §7.3 check, checks glitch freedom in its cut form when
  each node releases its locks at its own commit, and runs the opposite-orders
  check.
- **M1c, an originator that can vanish.** Before D6. Separates the
  originator from the coordinator and lets the originator disappear at any
  point. Checks that the coordinator's abort on silence and the originator's
  request for the decision can't both take effect, and that every server
  participant reaches an outcome.
- **S1, glitch-freedom tests.** Before D3, alongside M1b. The design's two
  tests, written against the current code:
  - delay one participant's `Commit`, and check that no def publishes a value
    combining the transaction's write at one participant with the old value
    at another (the pending queues in `DepState`);
  - check that a def computed on read, whose inputs span nodes, takes locks on
    them rather than combining values cached from propagation.

  Use `mid_view` from #191. Either flat delivery is safe as it stands, or a
  `DepState` fix becomes slice D3a.
- **M2, code updates.** Before J3 and J4.
  - Add finalize, freeze and prepare, refining A0's patch event.
  - Model types as tokens, with registration and dependent voting. The
    invariant: no retained code runs against a binding of another type.
  - Covers acceptance scenarios 1 and 2.
- **M3, code-version fencing (#295).** Recommended before H2 and H3 enable
  type and kind changes, since those are in the paper. Models values from old
  code that are delayed or retained across a patch, and checks glitch freedom
  and consistency across versions. The design's fixed-graph argument doesn't
  cover this. Fallback: #295's test scenarios alone.
- **S2, measurement.** After D5, before the paper's evaluation. The cost of
  the decision phase and of the `Prepare` round, reported separately from
  execution. It feeds the paper's question about the cost of transactional
  updates, and decides whether to revisit the last-agent shortcut.
- **From the sequential plan:** D1 (checking without execution) and D2 (the
  effect system), which J4 needs for stored functions.

### Optional, if time permits

These add confidence for the paper:
- **O1, trace validation.** Log protocol events from the runtime (transaction
  id, state transitions, messages) during `test_mkn.py` and the failure tests,
  and check the traces against `Protocol.tla` with TLC, following the trace
  validation method of Cirstea, Kuppe, Merz and others. This is the most
  direct evidence that the Rust code follows the model. The instrumentation
  costs about one slice; add it alongside D3 if adopted.
- **O2, inductive invariants for atomicity,** checked with Apalache or proved
  with TLAPS, beyond TLC's bounded instances.
- **O3, the semantics' theorems in cut form.** If the semantics states
  atomicity or glitch freedom as theorems, restate them in A0 as TLA+
  properties with the same cut definition, so the model's checks are visibly
  the semantics' claims, at bounded sizes.
- **O4, conformance tests.** Turn A0 traces and model counterexamples into
  tests in `meerkat-lib/tests/semantics/`, next to the `dep_*` and `update_*`
  cases.
- **O5, groundwork for Lean.** Keep A0's definitions close enough to the
  semantics for a later Lean formalization to reuse.

## Slices

Each slice must build on native and wasm, and keep existing behavior except
for its stated change. Fold a helper into its first user rather than landing
it alone. Tests force interleavings with barriers or readiness signals, not
sleeps, and check what can be observed afterward, including that the services
involved still work.

### Track D: the decision layer (#191)

Independent of the sequential units; it can start now.

| Slice | Change | Evidence before merge |
| --- | --- | --- |
| D0: failure detection | #367 (fail the waiter on `NetworkEvent::SendFailed`) and #336 (RPC deadlines from arrival time). Retries in D5 depend on both | Each issue's own tests. Lands before D5 |
| D1: incarnations | A node's incarnation changes on every restart, and seeds its request ids (#397). Every reply under a transaction carries it, and so does every report of a participant. The coordinator records each participant's incarnation at first contact, and a node checks the nodes it calls itself. Reconcile with #174 (reply routing) | A restarted node's late replies don't match new requests. A restart between two calls to the same node, within one hop, is detected |
| D2: explicit states | A Prepared state; Committed and Aborted outcome records, including for an `Abort` of an unknown transaction; work refused under an aborted transaction; a repeated request id answered from its recorded reply; the `Prepare` and decision reply types (done, covered, unknown, refused; yes, no), folding in #178's cleanup. Delivery is still sequential. The coordinator doesn't send `Prepare` until D4, so until then an idle Active participant still accepts `Commit` as an implicit yes vote, as it does today. D4 removes that row, and from then on the table refuses `Commit` to an Active participant | The state table matches M1, apart from that interim row. Every row of the design's decision table has a test. `Abort` before the first work request leaves no state (scenario 4, second part) |
| D3: flat delivery | Replies report the participants below them, with incarnations. Requests carry the coordinator's address. The coordinator delivers to every participant in parallel, replacing `forward_commit`'s tree, so each node releases its locks at its own commit. Addresses the sequential commits in #385 | S1's tests and M1b pass. Diamonds and cycles of participants (#302) get one delivery each. Existing commit-order tests are updated, not deleted |
| D4: `Prepare` for data transactions | Freeze when the originator's action returns, then one parallel `Prepare` round. A participant still executing votes no, as does one with no state. Removes D2's interim implicit vote, so `Commit` to an Active participant is refused. Read-only participants vote read-only, report their read history, and release at prepare. `V_new` is computed from reported histories | Scenarios 3 (in its data form: A, then B, then A again, with A restarted between), 6 and 7. No change to single-node transactions, which send nothing |
| D5: the decision as an obligation | A pending-decision set on `Manager`, retried with backoff off the call stack. Status queries from Prepared participants and from idle Active ones; a committed reply carries the `Commit` payload. The shutdown contract. The caller-visible outcome from question 1 | #191's item 7 tests in `commit_failure_test.rs` (refuse N `Commit`s then accept; stay down past the deadline; duplicate `Commit`). Scenarios 4 and 5. Closes #191 in its narrowed scope |
| D6: server coordination for browser transactions | A browser coordinates a transaction while it stays local. Before its first remote request, it registers the transaction with its server (the one it connected to), which becomes the coordinator and holds the decision obligation. The browser still drives execution, votes as a participant for its own writes, and asks the server for the decision. The server aborts an undecided transaction whose originator stays silent past a deadline; an originator still executing keeps it alive. The design's "Requirements on the in-memory design now", item 3 | M1c passes. Tests with a node in the browser's role that disappears before registering (servers hold nothing), while executing (the server aborts at the deadline), after asking for the decision (server participants all commit or all abort, and release their locks), and after voting with local writes (a reported fault; servers unaffected). A `test_browser.py` case: a click whose transaction writes server state commits through the server, and closing the page mid-transaction leaves the server usable |

Order: D0 and D1 in parallel, then D2, D3, D4, D5, D6. D4 can come before
D3 if S1 holds D3 up, sending `Prepare` sequentially until D3 lands. D6 needs
D3's coordinator address in requests, D4's votes and D5's obligation.

### Track C: code updates (#180)

These slices replace unit J of the
[sequential plan](sequential-code-updates-plan.md). They need the sequential
plan's B, C (#293), E1, E2 and I; for J4 and J5 also its D2, H1, H2 and
#295; and all of Track D.

| Slice | Change | Evidence before merge |
| --- | --- | --- |
| J1: structured steps on the wire | Code-update steps travel as the structured steps the checker and runtime consume, replacing `format_update_source` (#286, and unit J's original direction). Stable names rather than interner symbols, so the same form serves storage later. After E2 fixes the step representation | Remote updates carry actions, lambdas, `fold`, tables and `if` operands. Round-trip tests |
| J2: staged code, evaluated by owners | Staged code becomes a kind of write, beside var writes and table appends. Each owner evaluates its own steps as a participant. Reads from other nodes see staged bindings, types, code and values. Commit applies every kind as a deterministic redo | Visiting owner A, then B, then A again. Other transactions never see staged state. A failed step leaves services usable and releases locks |
| J3: finalize, freeze, prepare | Final def evaluation (from I) and final checks run in finalization, before any vote, under definition read locks on every node (question 4). Finalized def values get the clock and retained inputs propagation would give them. Replaces committing locally and then forwarding | M2 passes. Scenario 2, and scenario 3 in its code-update form. The `f := g` / `g := f` pair across two nodes is ordered by wait-die. Closes #180 for same-type updates, and #267 across nodes |
| J4: interface-dependency registration | A node that loads code depending on a remote member registers with its owner (#166), naming members read or written, directly or latently, with expected kind and type. Registration is a transaction taking definition read locks. Owners report registered dependents; dependents finalize and vote. Active remote watches register too (coordinate with #317), and withdrawal shares #108's unsubscribe message. Needs the sequential plan's D2 (the effect system) for stored functions | M2's registration race. A stored function and an action that read or write a remote member without subscribing to it are consulted |
| J5: cross-node type and kind changes | The sequential plan's H3, on this protocol, with #295's fencing | Scenario 1. #295's scenarios for delayed old values and retained inputs. Completes the paper's code-update claims |

### Acceptance scenarios

The seven scenarios in the design's "Acceptance scenarios" section, by slice:

| Scenario | Slice |
| --- | --- |
| 1. Latent dependents and registration races | J4, J5 |
| 2. Work after another participant is ready | J3 |
| 3. Restart between steps | D4 (data form), J3 (code-update form) |
| 4. An unreported Active participant | D2 (abort before work), D5 (status queries) |
| 5. Commit learned only through a status query | D5 |
| 6. Restart during a data transaction's execution | D4 |
| 7. Work delayed past a commit | D4 |

The design's earlier tests (delayed `Commit` delivery, transactional
compute-on-read, glitch freedom) are S1's.

## Sequencing with other work

- **In parallel from the start:**
  - Track D, A0, M1 and S1, with A0 sent to Anrui for review;
  - the sequential plan's B, C and D1, then E1 and E2;
  - the sequential plan's D2, the effect-system design;
  - the case-study work (tables T1 and T2, the UI in #271), which doesn't
    depend on this plan.
- **Before the paper's performance evaluation (S2):** D5, the cost of opening
  a stream per message (#385), and wait-die fairness (#345) if it distorts
  the results.
- **After the paper:** durability, including which state is durable (see the
  roadmap); interposition; durable browser nodes; disconnected operation;
  hardening (#169, #99, #240, #241); and the last-agent shortcut, if S2
  justifies it.

## Critical path, checkpoint and risk

Two chains decide the schedule. Except for the J slices, the units in them
are the sequential plan's:
- E1 → E2 → I → J1 → J2 → J3;
- D2 → H1 → #295 → H2 → J4 → J5.

#295 comes before H2, or lands with it, as the sequential plan requires.
Until #295 concludes, H2 and H3 enable no type or kind change whose values
reach consumers on other nodes; those cases stay unsupported.

Track D, D6 included, finishes well before J3 needs it, and its slices are
the paper's evidence for data transactions either way.

**Checkpoint when D5 merges.** Reassess both chains against the paper's
freeze. If H1 hasn't started, decide which type and kind changes stay in the
paper's claims, or move the freeze. Record the decision here.

## Issue closure

- #397 after D1.
- #178 after D2.
- #191 after D5, in its narrowed scope: a participant that restarts after
  voting is detected and reported, and recovering from it waits for
  durability.
- D6 has no issue yet; open one before it starts.
- #180, and #267 across nodes, after J3.
- #166 after J4.
- Unit J of #390 after J5.

Every slice's PR runs the full regression set in
[AGENTS.md](../../AGENTS.md): formatting, clippy with warnings as errors, the
wasm32 check, `cargo test --workspace`, `scripts/test_mkn.py` and the browser
test.

## Related documents to update

- [Distributed transactions](../design/distributed-transactions.md): open
  question 1 is recorded as decided, and "Order of work" points here (done in
  this plan's PR). Keep it current as slices change the design.
- [Sequential code updates plan](sequential-code-updates-plan.md): unit J
  points here (done in this plan's PR).
- [Design for code updates](../design/code-updates.md): its "Coordination"
  section changes when J3 lands.
- #390's checklist: unit J points here.
