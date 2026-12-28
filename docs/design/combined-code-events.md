# Combined code and value events (task SC)

Status: draft for review by the task owner, with Anrui consulted on the
semantics. This document is task SC in the
[distributed transactions plan](../plan/distributed-transactions-plan.md).
It does not change the implementation or the
[sequential design](sequential-code-updates.md).

"The implementation" below means the implementation the sequential design
specifies, which is planned work (units E2 and I of the
[sequential plan](../plan/sequential-code-updates-plan.md)). Today's update
path evaluates var initializers and installs other declarations without
evaluating them, so this document is not evidence about current behavior.

## The question

The sequential design commits a code update as one transaction. The
transaction evaluates var initializers against a view, that is, committed state
under the transaction's locks with earlier steps' staged changes laid over it.
It evaluates the final defs, then installs bindings and publishes values
together at one commit. Initializers are expressions, and they may read old
values, as in `var x = x + 1`, `var before = x` and
`var x0 = x; def x = x0 + y;`.

The [draft semantics](../meerkat-semantics.pdf) separates these steps:

- a var in a patch has a constant right-hand side (T-Var), and a patch has an
  empty read and write footprint (T-Update);
- an installation event `t` has `p_t ≠ ∅` and `w_t = ∅` (Definition 10), and
  every version it installs starts uninitialized (`□`);
- a separate value transaction writes the first value of each new source
  version, and must follow its installation (§6, transition clauses);
- a new def gets its first value by internal propagation;
- Theorem 8 lets a patch and another operation commute when their footprints
  are disjoint, assuming patches with fixed initializers written by separate
  writes, and `R_i = W_i = ∅` for each patch.

The sequential design records that relating the two is formalization work
("Relation to the formal semantics"). It must cover initializer reads in causal
history and in conflict footprints, evaluation failure, and repeated
declarations. The plan requires either an extension of the draft or a written
correspondence argument, and the examples below.

This document gives two arguments. Alternative A maps each combined event to
the draft as it stands. Alternative B amends the draft so that a patch is one
event. Both work. They differ in what the draft then promises about
initializer reads of names the same update redeclares. B is recommended, with
A as the fallback, and as the basis for most of B's proofs.

## Common ground

Both alternatives rest on the following points, which don't depend on the
choice.

**Direction.** The goal is that every behavior of the implementation is a
behavior the semantics allows, and that every state the implementation
publishes maps to a well-formed configuration (§6, extended Definition 8).
The draft also allows behaviors the implementation never produces. A
consumer in the draft can, for example, observe a new binding still at `□`.
Those extra behaviors are harmless to the correspondence: the draft's
theorems hold for every behavior it allows, so they hold for the
implementation's.

**One step at the commit point.** A code update holds strict two-phase locks.
These are value and definition read locks on everything it reads, and write
locks on the services it changes. It holds them from each acquisition to the
commit decision ("Locks" in the sequential design; OQ4 in the plan). The
standard reduction argument therefore gives a single step at the commit
point: every read returns what the committed state holds at commit, and a
concurrent conflicting transaction is ordered before or after the update by
the locks. This is the same argument the plan uses for data transactions,
from M1 to A0. It doesn't need Theorem 8. The rest of this document asks what
that single step is in the draft.

**An atomic block installs one patch.** The implementation evaluates the
block's steps in source order against its staged view, and installs only the
last binding and value of each member ("Repeated declarations").
Intermediate bindings, values and evaluations are internal computation that
no other transaction observes. So the patch an atomic block installs has the
final bindings as its declarations, whose destinations are distinct as T-Var
and T-Def require, and the final staged values of the vars it declares as
its initial values. The draft's sequential composition (§3.3.4) would also
install the intermediate versions. The collapsed patch is more faithful to
the implementation, because the implementation never creates them.

The collapsed patch is the output of evaluation, not its input. Evaluating
the final declarations alone would give the wrong values: in
`atomic { update s { var x = x + 1; } update s { var x = x * 2; } }`, the
final declaration `var x = x * 2` against a committed `x = 1` gives 2, not
`(1 + 1) * 2 = 4`. So the step that produces the patch takes the ordered
steps as its input. An intermediate initializer that fails aborts the
update, and the committed reads of intermediate steps count toward the
update's reads even when their declarations don't survive.

**Committed reads.** Let `R_u` be the set of committed members that the
update's evaluation actually reads, over all its steps. That covers
initializers and the defs and functions they call. A read of a binding staged
by an earlier step is not a committed read. When a staged def is read, the
committed members that its evaluation reads are added to `R_u`. A read of a
redeclared member before its redeclaration, as in `var x = x + 1`, is a
committed read of the old version. Final def evaluation is not included in
`R_u` (see the next point).

`R_u` depends on the values read: an initializer
`if flag then x else y` reads `x` or `y`, not both. Checking can't know which
without evaluating. So two sets play different roles:
- `R_u`, the actual reads, gives the event's causal edges, as the reads of a
  value transaction do in Client-Transaction. The implementation takes locks
  on these reads.
- `R̂_u`, a sound static bound on `R_u` computed without evaluation, covers
  every branch (as the sequential design's "Checking without execution"
  requires). It is the footprint for typing and for Theorem 8, which already
  asks for "common sound read and write bounds".

`R̂_u` must follow staged defs. C-Name synthesizes only the direct read of a
def, and T-Par closes reads in the initial graph `Δ`, which lacks the edges
that earlier steps introduce. With `var z = 1`, the step `var b = d + 1` in
`update s { def d = z; var b = d + 1; }` synthesizes `{d}`, and `{d}*` in `Δ`
misses `z`. Then `update s { var z = 2; }` passes all three disjointness
checks against it, yet the two orders leave `b == 2` and `b == 3`. So for each
var step with synthesized effect `δ`, `R̂_u` includes every committed name in
`dom(Δ)` reachable backward from `reads(δ)` through the intermediate graph
`E_{Δ ⊎ Δ_u}`, stopping at staged vars, whose old values aren't read. The
same holds when a step reads a committed def whose dependency an earlier step
staged, such as `def g = d + 1` after `def d = z`. With this rule, `z ∈ R̂_u`
even when the closure is taken in `Δ`.

**Final def evaluation is internal propagation.** Before commit, the
implementation evaluates every def the update introduces or replaces whose
binding survives. It publishes the values at commit. In the draft, these are
internal propagation steps that run immediately after the patch step. They
must cover every incomplete active ancestor of each finalized def, in
topological order, not only the new defs. Theorem 6's proof steps the first
incomplete active definition, so an unchanged ancestor whose inputs the
update changed, or which an earlier transaction left stale, comes first. In
`update s { var x = 2; def f = g * 10; }` with an unchanged `def g = x + 1`,
`f` can take no step until `g` has propagated the new `x`. For each def in
that order, Theorem 6's proof gives one enabled step: take
`H = A_u ∪ H*_f`. History determinacy (Lemma 3, restated by Lemma 6) says the
value is the one the implementation computed from the same inputs.

That puts a requirement on the implementation. Every unchanged def that final
evaluation reads must have its new value published at the same commit as the
defs that read it. Otherwise a published `f` retains an input from `g` whose
history contains the update while `g`'s own history doesn't, which breaks
§6's WF(4) (`K ⊆ A_{g_j}`) and pre-glitch-freedom. On one node, the commit's
own propagation recomputes such a `g`, provided it runs as part of the commit,
before anything else observes the state. The sequential design's rule that
"an unchanged def that nothing reads during the update catches up after
commit" is consistent with this only for defs that final evaluation doesn't
read. In the distributed case (J3), each node's finalized defs are the
propagation steps on that node. The plan requires that they get the clocks
and retained inputs propagation would give them, and that requirement extends
to the unchanged ancestors they read, on whichever node those live. A
deferred def
gets its first value after commit, as on main. Such a def is new, and its
inputs depend on this update's changes on another node (the interim case in
"Atomicity and failure"). That is ordinary later propagation, which matches
the draft directly.

**Failure is no step.** If a check or evaluation fails before commit, the
update aborts, discards its staged state and releases its locks. No event
enters the log, and no store changes. This maps to the draft doing nothing.
The draft assumes that evaluation is total, and the implementation's abort
goes beyond it rather than contradicting it. A transaction that waited for
the update's locks, or was aborted by wait-die and retried, only loses
behaviors.

**No extra writes, for now.** An atomic block contains only updates, so the
only writes in a code update initialize versions that the update installs.
#297 would allow other statements. Each alternative notes what writes to
existing vars would add.

## Alternative A: map to the draft as it stands

Each committed code update `U` maps to two consecutive draft steps, with only
internal propagation after them.

1. **An installation event `i_U`.** It installs the collapsed patch. Each
   var's constant right-hand side is the value `v_x` that the implementation
   computed for it. Because evaluation preserves types, `v_x` is a closed
   value of the declared type, so T-Var's check holds. For a noninitial
   source, Definition 12 never uses the literal to justify a value, so the
   choice of literal matters only for typing.
2. **An initializing value transaction `n_U`.** It writes each new source
   version `x ↦ v_x`. This is the draft's "separate writes of its specified
   values" (Theorem 8). Its action is the constant assignment, so its read set
   is empty. As §6 requires, it follows `i_U` and earlier writes of each
   destination version. A patch that declares only defs has no `n_U`.

Then come the internal propagation steps for final defs, described under
"Common ground".

**Histories.** The implementation gives `U` one transaction ID, and the
draft has two. Map histories step by step. Each time a history at name `f`
grows, its mapped history gains, for every ID in the new history, that ID's
draft events relevant at `f` under the new selection: a value transaction
itself, and for a code update `U` whichever of `i_U` and `n_U` are relevant
there (`n_U` exists only when `U` writes a var). Events already in the
mapped history stay, even if later code makes them irrelevant there.

This covers both ways code changes relevance. When later code removes a
dependency, the events stay: the draft's histories may retain IDs from
removed dependencies (§5.2), and Theorem 5 requires the histories of
existing versions to grow by inclusion. When later code adds a dependency,
an ID already present gains the events that became relevant. Start with
`var z = 0; def y = z`. `U` installs `var x = 1` and `def d = y`, and the
history at the new `d` gets `i_U` but not `n_U`. Then `V` replaces `y` with
`def y = x`. When `d` next propagates, its history gains `i_V` and, for the
`U` already in it, `n_U`, which arrives with the projected input from `x`
through `y`. Without `n_U`, the history `{i_U, i_V}` would select the new
`x` without its initializing write, and Definition 12 couldn't justify `x`'s
value or `d`'s. The mapped histories are therefore ones §6's propagation
rule can produce, since it adds only events that originate at `f` or arrive
with projected inputs, and they only grow.

The two events have distinct origins: `O(n_U)` is the set of new vars, and
it is contained in `O(i_U) = dom(p_{i_U})`. So wherever `n_U` is relevant,
`i_U` is too, and `i_U ⪯_T n_U` gives the downward closure Definition 11
needs. With #297's writes to existing vars, `O(n_U)` would grow beyond the
patch, and the mapping still applies.

**Mapped states are well formed.** The implementation's histories are at
least as large as the draft requires, as checked below. A larger history is
still well formed when it is downward closed and its local checks hold. The
implementation ensures both: it waits for the inputs its clocks say it needs
before publishing. The remaining clauses of the extended Definition 8 follow
from preservation (Theorem 5), applied to `i_U`, `n_U` and the propagation
steps in turn.

**The lost read edges.** In the Client-Transaction rule (§3.3.1), a value
transaction is causally after the histories of everything it reads. `n_U`
reads nothing. Consider a committed read of a member `f` whose read cone `U`
doesn't change: `U` redeclares neither `f` nor any of its ancestors. `n_U`
can be given that read too, if the rule's read set may be a sound bound, as
Theorem 8's "sound read and write bounds" suggest. After `i_U`, `f` and its
ancestors select the same versions, and `H*_f` is what it was when the
implementation read `f`. The edge should be to `H*_f`, not `A_f`, for the
reason given under Alternative B, item 4. A committed read whose read cone
`U` changes has no counterpart. If `U` redeclares `f`, the draft's current
version after `i_U` is the new one, still `□`. If `U` redeclares an ancestor,
as when a step reads an unchanged `def d = x + 1` and a later step redeclares
`x`, then `H*_d` after `i_U` contains `i_U`, and `x@T` is `□`. The old cone,
which the implementation read, is not available to `n_U`. So in Alternative
A, writes that the old cone incorporated are not causal predecessors of
`n_U`.

Sometimes the draft still forces those writes into consumers' histories,
through another route. Take `var x = x + 1`, with an earlier write `t_x` to
the old `x`. A consumer `d` of `x` that incorporates `n_U` also has `i_U`
relevant, so `i_U` is forced into its history. Its history therefore selects
the new version of `x`. The input it takes from that version carries the
source history `H*_x` written by `n_U`, which includes `t_x`, and the
retained-input equations force `t_x` into `d`'s history.

The kind change `var x0 = x; def x = x0 + y;` shows where the route fails.
The new def `x` reads `x0`, whose history contains only `i_U` and `n_U`.
`t_x` originates at the logical name `x`, so it is relevant at the new def,
but nothing forces it in. A draft history at the new def can include `n_U`,
whose value `x0` came from `t_x`'s value, without including `t_x`. The
implementation's clock for `U` covers `t_x`, so it never publishes such a
state, and the correspondence holds. But the draft promises less than the
implementation does about migration reads, which is the main reason for
expression initializers.

The route also fails without a kind change. In `var before = x; var x = 2;`,
suppose a transaction `t_w` wrote both `x` and `z`, and `def d = before + z`.
`before`'s history holds only `i_U` and `n_U`, and `t_w` is relevant at `d`
through `z`, but `t_w ⋠_T n_U`. So the draft allows `d` to combine `before`,
whose value came from `t_w`'s `x`, with a `z` older than `t_w`.

**Commutation.** Theorem 8 assumes fixed initializers. With expression
initializers it needs one more premise, and it then follows from the theorem
as stated. For a code update, put `C_i` = the declared names,
`R_i = R̂_u` and `W_i = ∅`, so `M_i = C_i`. Take `R_i*` in the initial
active graph, as T-Par does. Assume Theorem 8's three disjointness premises
with these sets.

*Corollary.* With these footprints, the conclusion of Theorem 8 holds for
code updates whose initializers are expressions.

`R̂_u` follows staged defs as described under "Common ground", so taking the
closure in the initial graph loses nothing.

*Argument.* The other operation modifies no name in `R_i*`, which contains
every committed member `U`'s evaluation can read. So the committed values and
bindings `U` reads are the same in both orders: its evaluation takes the same
branches, performs the same actual reads, and computes the same value `v_x`
for each initializer. With those
values as its fixed initializers, `U` meets Theorem 8's premise, and the
theorem gives the conclusion.

Without the extra premise the theorem would be false for expression
initializers. Start with `x == 1`. The updates `update s { var y = x; }` and
`update s { var x = 2; }` have disjoint destinations, but `y` ends as 1 or 2
depending on the order. Under the corollary's footprints, `R_1 = {x}` and
`M_2 = {x}`, so the premise `M_2 ∩ R_1* = ∅` fails, as it should.

**What A costs.** No change to the draft's definitions or theorems, only the
corollary above and this mapping. It does have drawbacks:

- one implementation transaction maps to two draft events;
- the draft's guarantee about reads of redeclared members is weaker than the
  implementation's;
- A0, which the plan says models "a code patch is one event", would then
  transcribe something the draft has as two events.

## Alternative B: a patch is one event

Amend §§5–6 so that a code update is one event `t`, with an installation
patch `p_t`, initializing writes `w_t` and a read set. The changes:

1. **T-Var takes an expression.** It checks `e` and synthesizes its effect
   `δ`, which covers both branches of a conditional (C-If). T-Update then
   returns `⟨Δ_u, R, ∅⟩` rather than `⟨Δ_u, ∅, ∅⟩`, where `R` is the static
   bound on committed reads (`R̂_u` above), following staged defs through
   `E_{Δ ⊎ Δ_u}` as described there. The judgment already has the slot.
   Each step checks in `Δ ⊎ Δ_u`, the view the earlier steps leave. The
   existing open question is that this environment may not be well formed
   (`¬(Δ ⊎ Δ_u ↓)`) while retained code is temporarily incompatible, before
   a later step repairs it, whereas §2.2 assumes well-formed environments.
   This change doesn't settle it.
2. **An installed var holds its value.** `p_t` installs each var version
   with `code(u) = v_x`, the value evaluation computed, as Alternative A's
   step 1 does. The expression is part of checking the update, not of the
   installed declaration. So §1.1's requirement that a var's code is a value,
   Definition 8(1)'s `Δ_G; ∅ ⊢ code(f) : type(f) ⇒ ∅`, and §6 WF(1)'s check of
   the active declarations in `Δ@T` hold unchanged. Keeping `e` would break
   them: `var x = x + 1` doesn't check with effect `∅`, and
   `var saved = x + 1; var x = "hi";` doesn't check in the final environment.
3. **Definition 10.** Drop "code installations have `w_t = ∅`". When
   `p_t ≠ ∅`, require `dom(w_t) = ran(p_t) ∩ Var_G`: the event writes every
   source version it installs and nothing else, until #297 allows writes to
   existing vars. Value transactions keep `p_t = ∅` and write existing
   active sources.
4. **The installation clause (§6).** The step takes the update's ordered
   steps as input, not only the collapsed patch. It checks typing and
   acyclicity as before. It evaluates the steps in source order against the
   committed state, with the earlier steps' staged declarations and values
   laid over it, and only then forms the collapsed patch `p_t` and the final
   writes `w_t`. Then it adds one fresh event. That event is ordered after
   the earlier installations of each name it changes, as now. Following
   Client-Transaction, it is also ordered after `H*_f`, computed in the log
   and graph before the step, for each actual committed read `f` in `R_u`,
   including old versions of names it redeclares and reads by steps that
   don't survive. `H*_f` is the history of the value read, since §3.3.1's
   observation is the committed snapshot. `A_f` would not do: if an earlier
   update `U_0` replaced a def `d` that hasn't propagated yet, `A_d` lacks
   `U_0`, so a read of `d` would add no edge from `U_0`, and a consumer of
   both `d` and this update's writes could combine the writes with `d`'s old
   value. For a concrete source, `H*_f ⊆ A_f` already holds (§6, WF(3)), so
   the choice matters only for defs. Question 5 asks whether data
   transactions need the same. New source versions start concrete, each
   holding the value written by `w_t`, with history `H*_x` computed in the
   extended log, as for any source write. New def versions start at `□`, as
   now. Evaluation is a premise of the step, so failure means no step.
5. **Consequences.** Definition 11 needs no change: `⊥@H` already makes `t`
   mandatory at each source it writes, and an event that installs only defs is
   still not mandatory. In Definition 12, the remark that a new source's
   literal "does not agree until an initializing value transaction has written
   that version" no longer arises, because the installing event writes it.
   Theorem 6's premise that each active source version "is initial or has a
   committed write" becomes an invariant.
6. **Theorem 8.** Use the footprints from Alternative A's corollary:
   `R_i = R̂_u`, `W_i = ∅` and `M_i = C_i`. Drop "by separate writes". The
   proof idea is unchanged: the other operation doesn't touch `R_i*`, so the
   initializers compute the same values in both orders.

**Proofs.** Most of B follows from A. Without its added read edges, B's event
is A's pair `i_U; n_U` given one ID. The added edges go only into a fresh
event, so they add no predecessor to an old event, and Theorem 5's log
condition still holds. When `t` is created, the histories that contain it
are the new sources' `H*_x`, computed in the extended log. Each is every
event relevant at `x`, so it already contains every causal predecessor of `t`
that is relevant there, including old writes to `x` that `var x = x + 1`
read, and the local checks hold. Predecessors that originate elsewhere
aren't relevant at `x`. Later propagation steps enforce the local
checks as before, and Theorem 6's step with `H = A_u ∪ H*_f` already
includes every relevant event. So Theorems 5–7 should carry over by merging
the installation and source-commit cases. Anrui should confirm this.

**What B buys.**

- One event per implementation transaction, so A0 transcribes the draft
  directly.
- In the kind-change example, the read edge from `t_x` to `t` is in `⪯_T`.
  The local check at the new def then forces `t_x` into any history that
  contains `t`. In `var before = x; var x = 2;`, `t_w ⪯_T t`, so `d` can't
  combine `before` with a `z` older than `t_w`. So the draft's causal
  consistency covers migration reads as the implementation does.
- `□` remains only for defs awaiting propagation. No new source is ever
  uninitialized.

**What B costs.** Edits to Definition 10, the §6 installation clause, T-Var
and T-Update (with the rule for `R̂_u`), the installed code of vars, and the
statements of Theorems 6 and 8. It also needs Anrui's
review of the merged preservation argument.

## Examples

Each example says which alternative handles it and how. "Both" means the
outcome is the same under A and B.

| Update | Outcome |
|---|---|
| `var y = x` against `var x = 2`, from `x == 1` | Both: not independent. `R = {x}` meets `M = {x}`, so the corollary's premise fails, and the locks order them |
| `var x = x + 1` | A: `n_U` writes the computed value. The old writes reach consumers through `H*_x`. B: one event that reads the old `x` |
| `var before = x; var x = 2;` | Both: `before` gets the old value. A: if `t_w` wrote both `x` and `z`, the draft allows `def d = before + z` to combine `before`, derived from `t_w`, with a `z` older than `t_w`. B: `t_w ⪯_T t`, and `t_w` is relevant at `d` through `z`, so it is forced into `d`'s history |
| `var x0 = x; def x = x0 + y;` | A: correct, but the draft allows a history at the new def without `t_x`. B: `t_x` is forced in. The case also needs H2 and version agreement (M3) |
| `def r = 10 / x; var x = 2;` from `x == 0` | Both: `r` is evaluated only at the end, as propagation after the step, giving `r == 5` |
| `def r = 10 / x; var x = 0;` | Both: final evaluation fails, the update aborts, and there is no step |
| `atomic { update s { var x = x + 1; } update s { var x = x * 2; } }` | Both: one patch whose final `x` is `(x + 1) * 2`. `R = {x}`. The intermediate version is never installed |
| An update declaring only defs | A: `i_U` alone. B: one event with `w_t = ∅`. Values come from propagation |

## Recommendation

Adopt Alternative B in the draft, if Anrui agrees.

- The implementation and A0 already treat a code update as one event.
- B's causal guarantee covers migration reads, which A's doesn't.
- The edits are local, and most of the proof obligations reduce to the
  existing theorems through A's mapping.

If the draft stays as it is, use Alternative A. Then state its weaker
guarantee for reads of redeclared members, and have A0 record that its
single patch event stands for A's pair.

Under both alternatives, Theorem 8 needs the initializer read footprint,
which the plan's "Combined events" definition already states.

## What this does not settle

- **Vector clocks.** §7 assumes a fixed graph and fixed node generations. This
  correspondence is with §§5–6's explicit histories. How the implementation's
  clocks represent installations, and version agreement for delayed or
  retained old values, belongs to M3 and #295.
- **Intermediate checking environments.** This is the sequential design's
  open question on code that is temporarily incompatible during an update.
  B's T-Var change inherits it.
- **Distributed execution.** SC fixes the abstract event. M2 shows that the
  protocol (finalize, freeze, prepare) refines that event across nodes.
- **The initial program.** Startup evaluates a service's expression
  initializers before any transaction. The draft's `G0` takes constant
  initial code. Treating the computed values as `G0`'s literals matches
  Alternative A's step 1. Treating startup as one update from an empty
  program matches B. Neither affects a running system.
- **Mechanized proof.** These are proof sketches against the draft's proof
  ideas. Checking them in TLA+ (M2) or Lean is separate work.

## Questions for Anrui

1. Is B acceptable as a change to §§5–6, or should the draft keep separate
   events and A's mapping?
2. Under A, is the weaker guarantee for reads of redeclared members acceptable
   to state in the paper?
3. Do Theorems 5–7 carry over under B by merging the installation and
   source-commit cases, as sketched above?
4. Is evaluating final defs before commit correctly modeled as internal
   propagation steps immediately after the patch step, covering every
   incomplete active ancestor of each finalized def in topological order?
   That requires the implementation to publish, at the same commit, the
   unchanged defs that final evaluation reads.
5. §3.3.1's Client-Transaction orders a transaction after `A_f` for each
   name it reads, while its observation is the committed snapshot
   `V_f(Relevant_G(f))`. For a def that hasn't caught up, `A_f` is smaller
   than `H*_f`. If `t_1` writes `x`, a stale `def d = x` hasn't propagated
   it, and `t` reads `d` and writes `y`, then `t_1 ⋠_T t`, so a consumer of
   `y` and `x` can combine `t`'s write with the `x` from before `t_1`.
   Should the rule order after `H*_f`, as B does for code updates?
