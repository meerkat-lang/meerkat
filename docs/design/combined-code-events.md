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
  every version it installs starts uninitialized (`˝`);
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
consumer in the draft can, for example, observe a new binding still at `˝`.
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

**Final def evaluation is internal propagation.** Before commit, the
implementation evaluates every def the update introduces or replaces whose
binding survives. It publishes the values at commit. In the draft, these are
internal propagation steps that run immediately after the patch step, one for
each new def in topological order. Theorem 6's proof gives one enabled step
for each def: take `H = A_u ∪ H*_f`. History determinacy (Lemma 3, restated
by Lemma 6) says the value is the one the implementation computed from the
same inputs. In the distributed case (J3), each node's finalized defs are the
propagation steps on that node, and the plan already requires that they get
the clocks and retained inputs propagation would give them. A deferred def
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

**Histories.** The implementation gives `U` one transaction ID, and the draft
has two. Map an implementation history `H` at name `f` to the set of draft
events `{ i_U, n_U | U ∈ H }`, intersected with
`(Relevant_G @H')(f)`, where `H'` is the mapped set. The two events have
distinct origins: `Opt(n_U)` is the set of new vars, and it is contained in
`Opt(i_U) = dom(p_{i_U})`. So a node where `n_U` is relevant also has `i_U`
relevant, and `i_U ⪯_T n_U` gives the downward closure Definition 11 needs.
The projection keeps only events relevant at `f`, as the draft's histories
do. With #297's writes to existing vars, `Opt(n_U)` would grow beyond the
patch, and the projection still applies.

**Mapped states are well formed.** The implementation's histories are at
least as large as the draft requires, as checked below. A larger history is
still well formed when it is downward closed and its local checks hold. The
implementation ensures both: it waits for the inputs its clocks say it needs
before publishing. The remaining clauses of the extended Definition 8 follow
from preservation (Theorem 5), applied to `i_U`, `n_U` and the propagation
steps in turn.

**The lost read edges.** In the Client-Transaction rule (§3.3.1), a value
transaction is causally after the histories of everything it reads. `n_U`
reads nothing. For a committed read of a member that `U` does not redeclare,
`n_U` can be given that read too, if the rule's read set may be a sound bound,
as Theorem 8's "sound read and write bounds" suggest. The member is still
current after `i_U`, its history hasn't changed since the implementation read
it, and the edge is the same. A committed read of a member that `U` redeclares
has no counterpart. After `i_U`, the draft's current version is the new one,
still `˝`. The old version, which the implementation read, is not available to
`n_U`. So in Alternative A, writes that the old version incorporated are not
causal predecessors of `n_U`.

In most cases the draft still forces those writes into consumers' histories,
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

**Commutation.** Theorem 8 assumes fixed initializers. With expression
initializers it needs one more premise, and it then follows from the theorem
as stated. For a code update, put `C_i` = the declared names,
`R_i = R̂_u` and `W_i = ∅`, so `M_i = C_i`. Take `R_i*` in the initial
active graph, as T-Par does. Assume Theorem 8's three disjointness premises
with these sets.

*Corollary.* With these footprints, the conclusion of Theorem 8 holds for
code updates whose initializers are expressions.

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
   returns `⟨Δ_u, R, ∅⟩`, where `R` is the static bound on committed reads
   (`R̂_u` above), rather than `⟨Δ_u, ∅, ∅⟩`. The judgment
   already has the slot. Which environment checks `e` (the preceding view, or
   `Δ ⊎ Δ_u`) is the existing open question on intermediate checking
   environments. This change doesn't settle it.
2. **Definition 10.** Drop "code installations have `w_t = ∅`". Require that
   `dom(w_t)` consists of versions `p_t` installs, until #297 allows writes to
   existing vars.
3. **The installation clause (§6).** The step takes the update's ordered
   steps as input, not only the collapsed patch. It checks typing and
   acyclicity as before. It evaluates the steps in source order against the
   committed state, with the earlier steps' staged declarations and values laid
   over it, and only then forms the collapsed patch `p_t` and the final writes
   `w_t`. Then it adds one fresh event. That event is ordered after the earlier
   installations of each name it changes, as now. Following Client-Transaction,
   it is also ordered after `A_f` for each actual committed read `f` in `R_u`,
   including old versions of names it redeclares and reads by steps that don't
   survive. New source versions start concrete, each holding the value written
   by `w_t`, with history `H*_x` computed in the extended log, as for any
   source write. New def versions start at `˝`, as now. Evaluation is a premise
   of the step, so failure means no step.
4. **Consequences.** Definition 11 needs no change: `K@H` already makes `t`
   mandatory at each source it writes, and an event that installs only defs is
   still not mandatory. In Definition 12, the remark that a new source's
   literal "does not agree until an initializing value transaction has written
   that version" no longer arises, because the installing event writes it.
   Theorem 6's premise that each active source version "is initial or has a
   committed write" becomes an invariant.
5. **Theorem 8.** Use the footprints from Alternative A's corollary:
   `R_i = R̂_u`, `W_i = ∅` and `M_i = C_i`. Drop "by separate writes". The
   proof idea is unchanged: the other operation doesn't touch `R_i*`, so the
   initializers compute the same values in both orders.

**Proofs.** Most of B follows from A. Without its added read edges, B's event
is A's pair `i_U; n_U` given one ID. The added edges go only into a fresh
event, so they add no predecessor to an old event, and Theorem 5's log
condition still holds. When `t` is created, the histories that contain it
are the new sources' `H*_x`. The local check forces a predecessor into those
histories only if it is relevant there, and the old writes an initializer
read are not relevant at a var. Later propagation steps enforce the local
checks as before, and Theorem 6's step with `H = A_u ∪ H*_f` already
includes every relevant event. So Theorems 5–7 should carry over by merging
the installation and source-commit cases. Anrui should confirm this.

**What B buys.**

- One event per implementation transaction, so A0 transcribes the draft
  directly.
- In the kind-change example, the read edge from `t_x` to `t` is in `⪯_T`.
  The local check at the new def then forces `t_x` into any history that
  contains `t`. So the draft's causal consistency covers migration reads as
  the implementation does.
- `˝` remains only for defs awaiting propagation. No new source is ever
  uninitialized.

**What B costs.** Edits to Definition 10, the §6 installation clause, T-Var
and T-Update, and the statements of Theorems 6 and 8. It also needs Anrui's
review of the merged preservation argument.

## Examples

Each example says which alternative handles it and how. "Both" means the
outcome is the same under A and B.

| Update | Outcome |
|---|---|
| `var y = x` against `var x = 2`, from `x == 1` | Both: not independent. `R = {x}` meets `M = {x}`, so the corollary's premise fails, and the locks order them |
| `var x = x + 1` | A: `n_U` writes the computed value. The old writes reach consumers through `H*_x`. B: one event that reads the old `x` |
| `var before = x; var x = 2;` | Both: `before` gets the old value. Its history holds only events that originate at `before`, as for any var |
| `var x0 = x; def x = x0 + y;` | A: correct, but the draft allows a history at the new def without `t_x`. B: `t_x` is forced in. The case also needs H3 and version agreement (M3) |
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
   propagation steps immediately after the patch step?
