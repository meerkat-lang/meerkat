# V1 and the code-installation model

Assessment of the Antigravity review of PR #428 at `cbb63b9`, 2026-12-31.
The implementation contract is [code-version fencing](code-version-fencing.md).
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
The named `ReadEntry` struct is a useful independent cleanup, not necessary
for these corrections.

Capacity rejection prevents publishing locally constructed receipts that
peers cannot accept. It does not guarantee progress: a def whose history
exceeds the limit keeps its previous value and logs a recomputation error.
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

### Paired clocks and event boundaries

A unified clock with tagged data/code coordinates and a pair of clocks can
represent the same event stamp. Paired clocks minimize disruption to the
current runtime; a unified clock may simplify the model's event-reconstruction
notation. Neither is sound if it treats code and value causality as independent:
initializer reads and code-derived writes cross that boundary. Define the
complete stamp of each event first, then prove either encoding preserves it.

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
has already published is too late. Choose counter representation with J2/J3's
finalized event protocol rather than treating a per-member increment as that
protocol.

### Dynamic dependencies and typing need explicit choices

Pushed recomputation uses graph inputs; pulled memoisation records evaluated
reads. In `if c then g else h`, a pull through the `g` branch omits `h`.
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
3. Build M3's small executable reference model with explicit event IDs and
   versioned nodes. Compare runtime traces under reordered deliveries,
   dependency addition/removal, repeated replacements, failed recomputation,
   unchanged producers, and code-derived writes. Include queue and receipt
   exhaustion as explicit error/stall outcomes. State-by-state agreement and
   stale-input exclusion matter as well as final values.
4. Write the abstraction and forward-simulation obligations for code/data
   stamps, selected declarations, retained inputs, and installation. Prove
   safety first. Prove completion separately under the stated resource and
   delivery assumptions; model checking supplies counterexamples and bounded
   evidence, not an unbounded proof.
5. Extend that bridge through J2/J3's common cross-owner decision and stamp,
   then add restart/incarnation and safe reclamation. Dropping historical
   dimensions requires a stability frontier, epoch, or equivalent evidence
   that delayed messages cannot need them. Zero elision helps untouched
   programs but does not collect nonzero causal history or source identities.

This changes both sides where warranted: fix implementation defects now,
extend the model for intended sequential behavior, and add the missing bridge
without weakening the abstract safety properties to match current accidents.
