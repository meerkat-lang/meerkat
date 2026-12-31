# Code-version fencing (V1, #295)

Data clocks do not distinguish code-only replacements. The regression in
`meerkat-lib/tests/code_version_test.rs` reproduces a consumer reverting from
30 to 20 after receiving the old definition's value late, although both
messages have the same data clock.

## Receipts

A value now has a `CodeVersions` receipt in addition to its data clock and
Sources. It contains two maps keyed by the producer's service identity and
member name:

- `reads` identifies the declarations whose code contributes to this reactive
  value, including its own declaration. First creation starts at version zero;
  service replacement allocates a new generation and retains the previous
  installed and cached histories.
- `history` records lower bounds on the declaration versions selected by
  patches the value has observed. A patch contributes all the declarations
  installed together, not just the producer that happens to deliver first.

The distinction matters. If one patch replaces `g` and `h`, a consumer must
not combine new `g` with old `h`. But after a later patch changes only `h`,
the unchanged `g` must remain usable. Its receipt remembers the earlier
patch's `h` as a lower bound, without claiming that `g`'s code depends on `h`.
Missing `reads` entries mean no dependency, not an implicit version zero.

Each successful local patch assigns a fresh increasing version to its
redeclared members: one plus the maximum of locally installed declarations'
own `reads` generations. Received histories do not allocate local generations;
a remote counter at the accepted wire limit cannot exhaust local patches.
The new patch's history includes the histories of the
values and installed declarations it replaces, plus those its initializers read.
Installed declarations can be newer than cached values after evaluation fails.
This prevents a second
patch from forgetting the other members of the first before the first was
delivered. The existing data clocks remain unchanged by code-only edits.
Service replacement also reinitializes its sources: it joins the previous
instance's data clocks and applies §5.2's simultaneous bump to the new source
members. Every replacement member starts with that common stamp, so remote
consumers accept the replacement after earlier data writes. Clock exhaustion
rejects the replacement before discarding the old service.

## Selection and propagation

Batch selection joins the candidate histories and the consuming declaration's
history. Each contributing `reads` entry must reach that joined history for
its name. An incompatible retained input waits for a compatible pending
input. The consumer's own declaration must satisfy the same check. A
successfully evaluated def carries the joined receipt, so diamonds and
longer paths retain the constraint.

Pending pairs are ordered by data and code history together: ahead in at
least one and behind in neither. Adopting an input also removes pending pairs
that are now behind it. Once an edge incorporates a code history, a delayed
receipt that goes backwards on one of its contributing declarations is
refused. Batch selection also preserves the histories of retained inputs and
the previous result, so
an old value queued before adoption cannot later undo it. Only their histories
are retained, not dependencies that the selected code has dropped. Function
values use the same check before replacing the code already queued on the
edge. A changed receipt propagates even if the computed value and data clock
did not change.

When an admitted batch fails evaluation, its history is retained with the
installed declaration. The cached value keeps its original receipt. A later
repair therefore keeps the observed history even if it removes the input
that delivered it, without claiming the old cached value used the new code.

Lookup replies and reactive `Update` messages carry these receipts. Identities
remain strings on the wire; they are not reinterpreted in the receiver's
interner. Receipt dimensions, counters and identity lengths are validated at
the receiving boundary. Local patch installation checks these bounds before
mutating code. Locally joined receipts are also checked before initialization,
memoisation, recomputation, and write installation. Transaction-history unions
are checked before retention. Exceeding capacity fails the operation; it is not
history collection or a guarantee of continued progress. A recomputation
whose joined receipt exceeds capacity consumes the selected pending inputs
without advancing retained history. A later representable candidate can
proceed after a transient oversized candidate whose extra history does not
recur. This is not recovery from sustained history growth: an honest producer
retains its history, so later receipts with the same overflowing union remain
unrepresentable. Removing a dependency can stop requiring that producer's
rejected input, but does not reclaim history already retained elsewhere.
Continued progress with unbounded history needs a reclamation protocol or
another representation. These fields are required on the wire; mixed old/new
binaries are not wire-compatible.

## Transactions

Reading new code and storing its result in a var must not erase the observed
patch. Transactions accumulate code history through local reads, remote
lookup replies and participant action replies. The commit carries that
history to every participant. Written vars retain it as a causal lower bound,
without becoming reactive dependencies of the code that computed their
stored value. Reads of buffered writes carry that causal history too.
Top-level statement execution retains this history between statements
alongside the existing data clock. The public `execute_statement` API
therefore takes both histories, and callers must retain both.

## Scope and evidence

The targeted tests cover delayed old values, code-only changes, retained
inputs in both delivery orders, unchanged producers, patches with several
members, successive patches, and code history carried through action writes
separate client statements, function replacement, and type-preserving def-to-var
replacement. A two-node TCP test checks lookup replies, action replies and
commit history using the CLI's canonical service identities. Additional cases
cover already-queued stale values, repairs that drop inputs after failed
recomputation, service replacement after data writes and at clock exhaustion,
and local patches after receiving a remote history at the counter limit.
Deterministic delivery tests encode values and clocks with the owner's
interner and decode them at the consumer, with controlled delivery order
rather than sleeps.

These are implementation regressions, not a proof of the semantics or the
planned M3 model. V1 does not replace distributed finalization and atomic
code installation (J2/J3), interface checking (IB and H1), or dependent voting
(J4). In particular it does not enable cross-node type or kind changes, or
claim that main's local-then-forward installation is atomic. Incarnation and
restart recovery retain the decision layer's separate obligations.

V1 also does not yet implement SC Alternative B's complete combined-event
clock: a def installed beside an initializer can lose that initializer's data
history. The [cross-channel counterexample](code-version-model-gap.md#cross-channel-causality-counterexample)
shows how this can admit a stale data input despite correct code-version
fencing. This remains an explicit SC/M3 follow-up before claiming B's causal
guarantee.

The [model-gap assessment](code-version-model-gap.md) evaluates the proposed
clock representation changes, the missing refinement argument, and a path
through SC, M3, and J2/J3.
