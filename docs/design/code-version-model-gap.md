# V1 and the code-installation model

Status: assessment and proposed formalization work, 2026-12-31. Started from
the Antigravity review of PR #428 at `cbb63b9`, and extended with the
obligations remaining if SC's PR #407 is accepted. Recommendations below do
not establish the missing proofs or mark plan tasks complete.
The implementation contract is [code-version fencing](code-version-fencing.md).
The [distributed transactions plan](../plan/distributed-transactions-plan.md#model-and-spike-tasks)
tracks the corresponding work; this document keeps its rationale and alternatives.
The authoritative model checked here is
[theoretical-foundation at `550fc20`](https://github.com/meerkat-lang/theoretical-foundation/tree/550fc20fc0c224e3ca9b11ac1a5aa0915681ca3d).
Its `main.pdf` matches the workspace’s `docs/meerkat-semantics.pdf` byte for byte
(SHA-256 `6024554e01bdfae8792412f495d82f8e6d8f1a7fb41af2a0f9651386566b47cc`).
The included sections are `06-code-installation.tex`,
`09-code-installation-safety.tex`, and `08-vector-clocks.tex`; the older
`06-code-evolution-and-generations.tex` is not included.

## Concrete review findings

The queue ordering, service replacement, receipt bounds, and buffered-read
findings are valid. V1 now orders pending pairs by both clocks, prunes pairs
behind an adopted input, allocates replacement generations from local
installed identities, and preserves the replaced service's code history.
Removed names retain their last installed generations. Completed receipts
are validated during initialization, recomputation, transaction memoisation,
and write installation; transaction-history unions are validated before being
retained. Write installation preflights all receipts before applying any write.
Buffered reads carry transaction history without acquiring its reactive reads.
The subsequent CodeRabbit corrections at `35b6d2d` also continue data history
across service replacement and retain an admitted failed recomputation's code
history with the installed declaration. Its cached old value keeps its
original receipt, and removing an input in a later repair cannot erase the
observed history.
The named `ReadEntry` struct is a useful independent cleanup, not necessary
for these corrections.

Capacity rejection prevents publishing locally constructed receipts that
peers cannot accept. It does not guarantee progress: a def whose history
exceeds the limit keeps its previous value and logs a recomputation error.
Discarding an unrepresentable pending batch permits a later representable
candidate after a transient oversized delivery. It does not cure monotonically
growing history: later receipts from an honest producer still contain the
dimensions that overflowed the join. Dropping a dependency can stop requiring
its rejected input, but cannot erase already observed history. Progress under
sustained dimensional growth needs reclamation or a different representation.
Dimensions count distinct declaration identities in the causal past, including
removed-member tombstones, not patches: repeatedly updating the same names
advances counters without adding keys. The 8,192-entry bound therefore limits
causal footprint, which may span services and exceed the current live program's
size. A fixed footprint below the limit avoids this source of exhaustion, but
does not imply indefinite progress: counters are finite too. Reclamation can
wait for the first paper only under explicit footprint and counter bounds.
Nor does local preflight make distributed commit atomic. A participant can
still refuse a commit after another node has installed it; finalization must
collect and check the complete receipt before the durable decision, alongside
all other commit validation in J3.

## What the current model establishes

Sections 5–6 use immutable declaration versions and event sets containing
both installations and value writes. A patch installs all its declarations
under one event. A source's initialization is a separate write ordered after
installation. Agreement selects `g@H`, uses static dependency effects, and
requires inputs to have the types expected in the consumer's historical
environment. Section 6 presents proposed transition clauses and proof ideas;
these are not an implementation refinement proof.

Section 7's clock equivalence assumes a fixed graph and fixed generations.
Its event stamps come from a simultaneous bump at every written coordinate.
V1's code clock is analogous, but those hypotheses do not establish its
correctness under graph changes. Section 7 also still refers to code
provenance `P` and `sec:code-generations`, from the superseded section. The
model repository should repair that reference when stating the new bridge.

## Remaining obligations after SC

Assume PR #407's recommended Alternative B is adopted in the formal semantics:
one event contains installation, initializing writes, and initializer-read
causality. Accepting the correspondence document alone still leaves its
proposed rule changes and preservation arguments to be completed in
`theoretical-foundation`. Choosing Alternative A instead retains the weaker
migration-read guarantee discussed under "Paired clocks and event boundaries".

Under B, extending the clock correspondence is the largest remaining piece.
The following obligations distinguish changes to the abstract model from
proofs relating the runtime to it.

| Obligation | Required result | Where it belongs |
| --- | --- | --- |
| Combined-event clocks under changing code | Define a complete data/code stamp incorporating initializer-read history and earlier installations. Establish event reconstruction, version selection, and agreement as dependencies change, including code-only patches, multi-member patches, unchanged producers, and delayed values. Paired clocks and tagged coordinates are alternative encodings of this contract. | Extend §7 to §§5–6's installation model; M3 supplies executable checks or the plan's reviewed argument with targeted tests. |
| Cached values and immutable versions | Give an abstraction for current code, cached old values, retained inputs, and pending messages. Explain failed recomputation and consistent publication of unchanged ancestors used during final def evaluation. Historical state retained only in the proof is the first approach to investigate. | Runtime-to-model simulation, with finalization obligations in I/J3 and M2. |
| History of transactional def reads | Order a transaction after the history of the snapshot it actually reads, including when that snapshot is newer than the def's reactive cache. B addresses initializer reads; ordinary data transactions need the same rule review. | Client-Transaction and its clock counterpart; A0/M1's transcription review, coordinated with SC. |
| Evaluated versus static dependencies | Justify a pulled value whose receipt records only evaluated dependencies, or change the implementation to obtain the model's full static observation. Preserve guards, function lookups, and every actual dependency in any path-sensitive extension. | A0/#408's fixed-code reconciliation decision before M1's refinement mapping relies on it; M3 extends that decision to changing code. |
| Failure and resource bounds | Separate safety from completion. State how failed recomputation, queue eviction, and receipt exhaustion map to abstract behavior, and the delivery, capacity, successful-evaluation, and scheduling assumptions needed for progress. | Simulation and theorem hypotheses; explicit failure/stall cases in model checks. |

### Transactional reads must carry the computed snapshot's history

PR #407's question 5 identifies a model issue beyond code installation.
Client-Transaction observes a committed snapshot but orders the transaction
after the cached histories `A_f`. For a def that has not caught up, those can
be smaller than the computed snapshot's history `H*_f`.

For example, let `d = x`. Transaction `t1` writes `x`, and `d`'s reactive
cache has not propagated it. Transaction `t2` computes the current `d` and
stores its value in `y`. Ordering `t2` only after `A_d` can omit `t1`, allowing
a consumer of `y` and `x` to combine the new `y` with an `x` older than `t1`.
The proposed correction is to use the history of the observation returned by
the read (`H*_f` for the draft's committed snapshot), while preserving the
existing overwrite-order obligations. The clock rule must likewise use the
computed receipt. Review this for ordinary transactions as well as B's code
events; it is relevant even with fixed code.

### Scope for the paper

For milestones 1–3, prioritize the clock correspondence, the cached-value
simulation, and transactional-read history. Resolve evaluated dependencies
explicitly, and state failure/progress assumptions with the results. Sparse
receipts and per-member increments may simplify the implementation or proof,
but do not discharge these obligations on their own.

SC leaves intermediate checking environments open. The interface-preserving
subset must still justify its intermediate judgments and enforce IB's kind,
type, effect, and capability bounds. General temporarily incompatible states
and stronger higher-order compatibility require further work before milestones
4–5 admit interface changes. Constant and closure-valued defs also need an
explicit treatment if included: the draft's nonempty immediate-read premise
for T-Def excludes cases the runtime permits.

M2 remains a separate protocol refinement: finalize, freeze, prepare, and
publication across owners must implement the combined event, including its
complete stamp and finalized ancestors. Settling the abstract event or its
clock encoding does not establish that refinement. Restart/incarnation and
safe history reclamation can remain outside the first paper's stated scope.

## Assessment of the proposed changes

| Proposal | Assessment and next step |
| --- | --- |
| Keep the abstract versioned-node model | Yes. It gives a useful independent specification. Add an explicit abstraction/simulation relation for the runtime; do not claim it already follows from nondeterministic scheduling. |
| Extend clock semantics to code installation | Yes, after settling SC's event boundaries. Prove event reconstruction, selection/agreement, and preservation under dependency changes; fixed-graph clock lemmas cannot simply be reused. |
| Replace `reads` with a set and omit zero history entries | A plausible representation optimization. Preserve each candidate's history until compatibility checks finish. It is not a substitute for the proof, and is deferred from this correction. |
| Increment each redeclared coordinate separately | Reasonable for a later unified commit stamp. Not needed to fix V1's safety defects; retain local-only allocation now. Changing counters alone does not make remote patches atomic. |
| Treat dynamic reads as low risk | Too strong without a correspondence argument. Model evaluated dependencies explicitly, or obtain receipts for the static dependency set in the implementation. |
| Defer type checks and history collection | Only with explicit scope and capacity limitations. Same result type alone is insufficient for higher-order effects, kind changes, or historical input typing. |

### Single slots need a simulation, including queue accounting

An abstraction can retain retired declarations and their frozen stores as
*ghost state* even though the implementation discards their executable state.
That is a promising way to avoid a multiversion runtime. But it must explain
which abstract version a still-cached value belongs to after a failed
recomputation, how each queued receipt selects that version, and how installing
new code maps to an initially uninitialized abstract node.

The model's queue invariant preserves the active producer's current pair on
every active edge. Its progress proof uses that availability. A bounded queue
can evict the only compatible candidate; an 8,192-entry receipt bound can
prevent an active def from advancing. Nondeterminism does not justify these
losses: allowing fewer steps can remove every completion path. Prove safety
separately from progress, and state the latter's delivery, initialization,
capacity, typing, and scheduling assumptions. A resnapshot/reseed protocol
could restore current-pair availability after eviction, but itself needs
version-aware validation. Merely hiding discarded versions is insufficient.

An actual multiversion store is another implementation alternative: retain
historical code, environments, and stores so that the concrete state resembles
the specification more directly. It can support readers pinned to older
versions, but adds retention, reclamation, and execution-policy obligations.
For V1's forward-moving observations, a ghost-history simulation is the smaller
candidate; adopt multiversion execution only if the language requires those
older snapshots or the simulation exposes an essential missing behavior.

Service replacement also needs an explicit scope boundary. `create_service`
can omit members that existed before replacement; V1 keeps their generation
tombstones and continues data history. Sections 5–6 have no service-replacement
or member-deletion transition: their logical name set `N@T` never shrinks.
Replacement with the same members is a candidate for a combined-patch
mapping, subject to its initializer and publication obligations. Replacement
that removes members is outside the paper's current update calculus until
deletion, retained clients, and old queued values receive a model extension
and simulation. Tombstones prevent version reuse but do not by themselves
justify deletion or establish that mapping. Runtime tests of this API do not
extend the paper's claimed fragment.

### Sparse receipts must preserve evidence until the gate

For an individually valid receipt, `reads[k] == history[k]`, so a set of
contributing names plus its history can encode the same information. Keep
source membership even at generation zero: an absent source is not a source
at zero. Missing history may mean zero only after updating all validation,
comparison, and serialization rules consistently.

For example, input A contributes `g@1`; input B records history `g:2` without
contributing `g`. Both receipts can be individually valid. Their combination
must reject A. If the implementation first unions the source sets and takes
the maximum history, then reconstructs source versions from that merged
history, A appears to contribute `g@2`: the stale value's evidence is lost.
A set representation remains sound if the gate compares **each original
candidate's** clock against the target. Alternatively, use the sparse form
only at the wire boundary and reconstruct the existing receipt there. That
can be tested independently and would reduce zero-history overhead without
rewriting batch selection in this bug fix.

The data-clock gate already uses this structure: `close_batch` calls
`reached(&target, entry)` on each original candidate's clock and Sources
before `advance_batch` constructs the resulting receipt with `join_receipts`.
A sparse code receipt should preserve that per-candidate evidence in the
analogous version gate.

Deferring a sparse wire representation also has a compatibility cost. If it
later replaces the serialized maps with a contributing-name set and zero
elision, that is another wire-format break unless a migration encoding is
provided. The scope choice here assumes coordinated upgrades of pre-1.0
nodes; it promises no mixed-version interoperability. Sparse in-memory storage
that preserves the existing wire format would not require that break.

### Paired clocks and event boundaries

Prefer **code as data at the logical level**: a patch transaction writes
declaration coordinates as well as initialized value coordinates, and each
def evaluation observes its own declaration coordinate. Every observation
carries the full event stamp, including initializer-read causality. This gives
SC one causal contract for code and data, while preserving the distinction
between declaration identity and a value write.

A unified clock with tagged data/code coordinates and a pair of clocks can
represent the same event stamp. Paired clocks minimize disruption to the
current runtime; a unified clock may simplify the model's event-reconstruction
notation. Neither is sound if it treats code and value causality as independent:
initializer reads and code-derived writes cross that boundary. Define the
complete stamp of each event first, then prove the chosen encoding preserves it.
SC/M3 should decide the encoding and counter rules before J3 implements them.
Prefer tagged coordinates for the reference model; paired runtime maps remain
an option if they implement that same contract at every event boundary.

This is more than representation work. Merging maps alone neither propagates
an installation's full history nor makes a transactional read use `H*_f`
instead of a stale `A_f`. The latter defect exists even with fixed code and one
clock. Changing graphs, historical typing, and the single-slot simulation also
remain proof obligations after unification.

Relevant precedents are Rae et al.'s
[online schema change in F1](https://www.vldb.org/pvldb/vol6/p1045-rae.pdf)
(VLDB 2013), which coordinates compatible schema transitions with data access,
and Neamtiu et al.'s
[transactional version consistency](https://www.cs.ucr.edu/~neamtiu/pubs/ctxeffs-tr.pdf)
(POPL 2008; linked full technical report), which makes a transaction appear to
execute under one code version. These motivate a common contract; neither
establishes Meerkat's proposed code-coordinate clock correspondence. F1 also
bounds schema lag, so it is not a solution for indefinitely disconnected peers.

[SC's PR #407](https://github.com/meerkat-lang/meerkat/pull/407), checked at
`875e6cc`, compares a combined event (B) with a mapping to separate installation
and initializing writes (A). Prefer B, subject to review of its preservation
argument: it records initializer reads even when the same patch redeclares the
read name. A can remain a correspondence fallback, but its existing rules can
lose those causal edges. For example, after one transaction writes both `x`
and `z`, `var before = x; var x = 2;` must not permit `before + z` to mix the
saved new `x` with an older `z`. This matters even without a kind change.
Both alternatives must include initializer-read footprints in commutation;
static bounds must follow staged definitions, not just the original graph.

An atomic macro-step of separate events with explicitly added read edges is
another model-side option. It could preserve more of the current presentation,
but it is an extension, not a free consequence of A. B states the intended
single publication event more directly. Neither option settles the clock
encoding. SC also identifies an implementation obligation for final evaluation:
unchanged ancestors used to finalize a def must have their corresponding
values/history published consistently with it. Include that in I/J3 and the
simulation rather than assuming that precomputing the final def is enough.

### Cross-channel causality counterexample

The current V1 implementation does not yet carry all of B's combined-event
causality across its two clocks. Start with `a.x = 1`, `a.y = 0`, `a.z = 0`,
`a.g` defined as `0`, and a remote consumer `f = a.z + a.x`. The following
controlled delivery order exhibits the gap (omit service prefixes and zero
clock entries below):

1. Transaction `t1` writes `x = 2`, with data clock `{x: 1}`. Delay this
   delivery to the consumer, which still retains `x = 1`.
2. Patch `p1` executes `update a { var y = x; pub def g = 42; }`.
   The initialized `y` carries `{x: 1, y: 1}`. The installed `g` carries
   `p1` in code history, including the new generations of both `a/y` and
   `a/g`, but recomputation from no inputs gives it an empty data clock.
3. Transaction `t2` reads `g` and writes `z = g`. Its `z = 42` carries
   `{z: 1}` and `p1`'s code history, but no `x: 1`.
4. Deliver the new `z` before `t1`'s `x`. Both gates accept it alongside
   the retained `x = 1`: the data clock has no `x` requirement, and `p1`
   did not redeclare `a/x`. The consumer publishes `43`, then `44` when
   the new `x` arrives.

Under B, `t1` precedes `p1` through its initializer read, and `p1` precedes
`t2` through the read of `g`. Observing `t2` with old `x` therefore violates
B's causal guarantee. The runtime permits constant defs; to avoid relying on
that separate difference from the draft, use `g = w + 42` with an unchanged
`w = 0`. Its inputs still carry no `t1` history, and the same gap remains.

This is a concrete limitation of V1 under the proposed B contract, not only a
missing proof. Defs installed by a patch must inherit its initializer-read
data history, or an equivalent complete event stamp. That history must survive
both pushed recomputation and pulled reads, later code replacements, and
code-derived writes; stamping initialized vars alone is insufficient. Repair
belongs in SC/M3's complete-stamp work, with I/J3 establishing its consistent
publication. It need not force a single physical clock representation.

### Counter shape is secondary to event identity

The node-wide maximum gives each redeclared local name a strictly increasing
sequence, with gaps. Comparisons on a fixed coordinate do not require
consecutive integers. An order-preserving relabeling is a possible bridge,
provided every patch's complete causal stamp is preserved. The current
scheme resembles simultaneous bump but is not literally Section 7's event
count, so its equivalence still needs an argument.

Per-member increments avoid coupling unrelated local services and fit the
clock presentation more directly. They also require retaining each name's
counter through deletion/recreation. Both schemes need an incarnation or
persisted generation across restart. For a distributed patch, all owners must
first agree on one event and its complete code/data stamp, then publish it
through the decision protocol. Sending the union in `Commit` after an owner
has already published is too late. Settle counter representation with SC/M3,
checking its feasibility against M2's finalization protocol before J3 starts.
A per-member increment alone does not implement that protocol.

### Installation alternatives and disconnected operation

For the current paper, all Meerkat nodes belong to one DVM. Installation
enforces consistency within that boundary and waits for all subscribers to the
affected bindings, including passive subscribers. An unreachable subscriber
can therefore prevent successful installation; disconnected operation is
outside this scope. M2/J3 must specify subscriber discovery, registration races,
and the installation completion condition. Owner agreement alone does not
discharge that obligation, and V1 does not yet establish it. J4 adds the
stronger compatibility checks needed when interfaces change.

Per-declaration fencing remains useful for delayed and retained values,
alongside J2/J3's coordinated installation. A barrier or quiescence protocol
over subscribers is a viable choice within the paper's boundary; waiting for
a slow subscriber is not grounds to reject it under this contract.
Per-edge markers can delimit versions, but the current transport opens a new
libp2p substream per message and sends concurrently (`net/actor.rs`,
`spawn_send`); it provides no message-level FIFO guarantee. Markers would need
sequencing and reordering rules, or an ordered transport. A global epoch with
an equality gate would also invalidate unchanged producers' receipts; a more
selective compatibility rule could avoid that, at additional protocol cost.
These alternatives remain possible, but none removes the need to relate
concrete publication and historical observations to SC's atomic event.

The [roadmap's later priorities](../plan/roadmap.md#later-priorities) include
disconnected operation and upgrades over time. The anticipated future boundary
for installation coordination is a DVM: preserve strict consistency and wait
for subscribers inside it, while allowing subscribers outside it to lag without
holding up installation. Interposition and compatibility across DVM boundaries
must justify that separation. This is a future design direction, not a J3
requirement to proceed past disconnected subscribers in the current single-DVM
setting. It also does not grant offline transactions access to unavailable
owners or remove required participants from a transaction's decision protocol.

Supporting old programs needs version identities, compatibility or translation
at boundaries, and an explicit retention/rejoin policy. Ajmani, Liskov and
Shrira's [simulation objects](https://doi.org/10.1007/11785477_26) (ECOOP 2006)
and [Cambria's schema lenses](https://www.inkandswitch.com/cambria/) are useful
starting points for compatibility across versions. Retaining a cached value
with an old receipt is weaker than executing old code. Ghost state is proof
bookkeeping, not retained executable code or an implementation of adapters;
multiversion execution would need its own refinement argument. Program-version
compatibility also does not imply compatibility between runtime wire formats.

For that future cross-DVM setting, reclamation cannot simply wait forever for
every disconnected peer to confirm a stability frontier. Define which old
versions remain supported and how a returning peer is validated, migrated, or
required to resnapshot before
discarding history it may still need. Timeout alone is not evidence that old
messages are safe. Offline writes and independently evolving code add further
questions about authority, conflict resolution, and reconciling branches;
V1's ordered per-name generations do not settle them. These are future work,
not additions to the first paper's completion criteria.

### Dynamic dependencies and typing need explicit choices

Pushed recomputation uses graph inputs; pulled memoisation records evaluated
reads. In `if c then g else h`, a pull through the `g` branch omits `h`.
This fixed-code difference predates V1 (#305). Follow the reconciliation
decision requested in [A0's PR #408](https://github.com/meerkat-lang/meerkat/pull/408)
before M1's refinement mapping relies on its static reads, locks, and base
clock. M3 should extend that decision, not choose a separate discipline for
updates. Compare static and evaluated reads in a guarded-def instance and
retain counterexamples; passing bounded checks motivates a semantic amendment
and proof, rather than establishing the general result. Keep propagation's
static batch selection separate from the proposed subscription changes (#306).

Section 5's agreement nevertheless requires a witness for every static
dependency. A path-sensitive model could justify omitting `h` if it records
and preserves the guard, function lookup, and every actual dependency, and
proves extension to a sound observation. Merely reducing `deps` to whatever
an execution happened to read would change the claim without proving it.

The implementation alternative is to obtain and validate a protected static
observation even for unused branches. That stays closer to the current model
but adds reads, locks, traffic, and possible blocking; it should not be slipped
into V1 as a bookkeeping fix. Compare both against the intended paper claim
and the existing pull-read semantics first.

Similarly, same-type numeric replacements are a useful tested subset, not a
proof of historical typing for stored closures and actions. IB must enforce
kind, type, effect, and capability preservation where required. H1/J4 must
supply the stronger checks before interface-changing distributed updates are
claimed. V1's def-to-var regression tests fencing, not permission to claim
that change belongs to milestone 2's interface-preserving subset.

## Recommended path to the paper

1. Land these concrete V1 corrections and keep its claims at tested fencing.
   Retain the current wire representation and generation rule for this review.
2. Settle SC's combined code/value event and initializer-read contract. The
   present model's separate installation and fixed initializer writes do not
   yet capture all sequential initializer behavior. Amend the abstract model
   for that intended language behavior, including its commutation premises.
   Review ordinary transactional-read history alongside SC, as described in
   "Remaining obligations after SC"; it also affects the fixed-code model.
3. Extend the A0/M1 TLA+ framework with M3's versioned nodes and complete event
   stamps, rather than introduce a separate reference formalism. Use TV's TLC
   trace-validation approach for selected runtime executions under reordered
   deliveries, dependency addition/removal, repeated replacements, failed recomputation,
   unchanged producers, and code-derived writes. Include queue and receipt
   exhaustion as explicit error/stall outcomes. State-by-state agreement and
   stale-input exclusion matter as well as final values.
4. Write the abstraction and forward-simulation obligations for code/data
   stamps, selected declarations, retained inputs, and installation. Prove
   safety with an explicit choice for evaluated versus static dependencies.
   Prove completion separately under the stated resource and
   delivery assumptions; model checking supplies counterexamples and bounded
   evidence, not an unbounded proof.
5. Decide the stamp encoding and counters in SC/M3 before J3 implementation;
   extend the bridge through J2/J3's common cross-owner decision and stamp.
   Later add restart/incarnation and safe reclamation. Dropping historical
   dimensions requires a stability frontier, epoch, or equivalent evidence
   that delayed messages cannot need them. Zero elision helps untouched
   programs but does not collect nonzero causal history or source identities.

This changes both sides where warranted: fix implementation defects now,
extend the model for intended sequential behavior, and add the missing bridge
without weakening the abstract safety properties to match current accidents.
