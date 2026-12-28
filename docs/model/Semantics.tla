----------------------------- MODULE Semantics -----------------------------
(***************************************************************************)
(* A0: the abstract spec of Meerkat's value semantics for fixed programs.  *)
(*                                                                         *)
(* This module transcribes the fragment of the draft semantics             *)
(* (docs/meerkat-semantics.pdf) that the distributed protocol must         *)
(* implement, as planned in docs/plan/distributed-transactions-plan.md:    *)
(*   - a client transaction commits as one atomic step (section 3.3.1,     *)
(*     Client-Transaction);                                                *)
(*   - every write is stamped with one clock V_new (section 7.2,           *)
(*     Simultaneous Bump);                                                 *)
(*   - propagation delivers (value, clock) pairs, and a def accepts a      *)
(*     batch only if it passes the glitch-freedom check (section 7.3).     *)
(*                                                                         *)
(* The program graph is fixed (section 7 assumes this). Code patches are   *)
(* not modeled yet: task SC (docs/plan/distributed-transactions-plan.md)   *)
(* settles the shape of the patch event first. See README.md.              *)
(*                                                                         *)
(* There is no global order of transactions. Each name has its own store   *)
(* and clock, and each edge its own queue. History variables record only   *)
(* per-name or per-transaction facts, never the order of steps of          *)
(* unrelated transactions.                                                 *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Vars,     \* var names: the sources, V = Var_G in section 7.1
    Defs,     \* def names
    Deps,     \* Deps[f]: the names def f reads, deps_G(f); acyclic
    Txns,     \* transaction identifiers; each commits at most once
    TxR,      \* TxR[t]: the names t reads (R in section 7.2)
    TxW,      \* TxW[t]: the vars t writes (W in section 7.2), nonempty
    Init      \* the initial value of every var

Names == Vars \cup Defs

ASSUME /\ Vars \cap Defs = {}
       /\ \A f \in Defs : Deps[f] \subseteq Names /\ Deps[f] # {}
       /\ \A t \in Txns : TxR[t] \subseteq Names
       /\ \A t \in Txns : TxW[t] \subseteq Vars /\ TxW[t] # {}
       /\ Init \notin Txns

\* Above(f): the names f reads transitively. A cycle through f has at most
\* Cardinality(Defs) edges, so that many expansions of Deps[f] reach it.
\* Checked here so that a cyclic configuration fails at once, rather than
\* when Sources recurses without end.
Expand(S) == S \cup UNION {Deps[g] : g \in S \cap Defs}
RECURSIVE ExpandN(_, _)
ExpandN(S, k) == IF k = 0 THEN S ELSE ExpandN(Expand(S), k - 1)
Above(f) == ExpandN(Deps[f], Cardinality(Defs))
ASSUME \A f \in Defs : f \notin Above(f)

Edges == UNION {{<<g, f>> : g \in Deps[f]} : f \in Defs}

\* Sources(n): the vars from which n is transitively reachable (section 7.3).
\* Recursion terminates because Deps is acyclic.
RECURSIVE Sources(_)
Sources(n) == IF n \in Vars THEN {n}
              ELSE UNION {Sources(g) : g \in Deps[n]}

\* Precomputed: TLC evaluates a constant definition once.
SourcesOf == [n \in Names |-> Sources(n)]

-----------------------------------------------------------------------------
(* Vector clocks (section 7.1).                                            *)

Clock == [Vars -> Nat]
Zero == [u \in Vars |-> 0]
Max2(a, b) == [u \in Vars |-> IF a[u] >= b[u] THEN a[u] ELSE b[u]]
RECURSIVE MaxOfSet(_)
MaxOfSet(S) == IF S = {} THEN Zero
               ELSE LET c == CHOOSE c \in S : TRUE
                    IN  Max2(c, MaxOfSet(S \ {c}))
Leq(a, b) == \A u \in Vars : a[u] <= b[u]

-----------------------------------------------------------------------------
VARIABLES
    store,      \* store[n]: the current value of n, sigma(n)
    clock,      \* clock[n]: the clock stored with it, V_n
    retained,   \* retained[e]: the input last incorporated on edge e
    pending,    \* pending[e]: the set of pending (value, clock) pairs on e
    committed,  \* the committed transactions
    stamp,      \* stamp[t]: V_new of committed t (history variable)
    base,       \* base[t]: V_base of committed t (history variable)
    readSnap,   \* readSnap[t]: the values t read (history variable)
    seenAt      \* seenAt[f][t]: f's count of steps when it first
                \* incorporated t, or 0 (history variable, per def)

vars == <<store, clock, retained, pending, committed, stamp, base,
          readSnap, seenAt>>

\* The history variables are part of vars, so a model that refines Next,
\* such as M1b, maps them too. For seenAt, it carries an auxiliary
\* variable updated as Propagate updates it, which is how it reuses
\* NoOppositeOrders through the refinement mapping.

\* A var's value is the identifier of the transaction that last wrote it,
\* so every write is distinguishable. A def's value is the record of the
\* input values it was computed from, so a glitch shows in the value.
Apply(f, in) == [g \in Deps[f] |-> in[g]]

\* The value of name n in the cut whose clock is V: each source takes the
\* value of its V[u]-th write. Writes to a var u are totally ordered by
\* coordinate u, because each one bumps it (section 7.2).
WriterAt(u, V) == CHOOSE t \in committed : u \in TxW[t] /\ stamp[t][u] = V[u]
RECURSIVE EvalAt(_, _)
EvalAt(n, V) ==
    IF n \in Vars
    THEN IF V[n] = 0 THEN Init ELSE WriterAt(n, V)
    ELSE [g \in Deps[n] |-> EvalAt(g, V)]

\* The committed snapshot immediately before a transaction's commit, the
\* "logically latest" interpretation chosen in section 3.3.1. Latest[u] is
\* the number of committed writes to u. A def is read at the value it has
\* once every relevant transaction is incorporated, with the clock it
\* would then carry.
Latest == [u \in Vars |-> clock[u][u]]
SnapValue(n) == EvalAt(n, Latest)
SnapClock(n) == MaxOfSet({clock[x] : x \in SourcesOf[n]})

-----------------------------------------------------------------------------
\* Values are nested records, so TypeOK checks clocks and sets only;
\* Agrees pins down every value.
TypeOK ==
    /\ DOMAIN store = Names
    /\ clock \in [Names -> Clock]
    /\ committed \subseteq Txns
    /\ \A e \in Edges : retained[e][2] \in Clock
    /\ \A e \in Edges : \A p \in pending[e] : p[2] \in Clock

InitState ==
    /\ committed = {}
    /\ stamp = [t \in Txns |-> Zero]
    /\ base = [t \in Txns |-> Zero]
    /\ readSnap = [t \in Txns |-> <<>>]
    /\ clock = [n \in Names |-> Zero]
    \* The initial graph G0: every var at its initial value, every def at
    \* the value computed from them, all clocks zero (section 7.1).
    /\ store = [n \in Names |-> EvalAt(n, Zero)]
    /\ retained = [e \in Edges |-> <<EvalAt(e[1], Zero), Zero>>]
    /\ pending = [e \in Edges |-> {}]
    /\ seenAt = [f \in Defs |-> [t \in Txns |-> 0]]

(***************************************************************************)
(* Client-Transaction (section 3.3.1), with clocks from section 7.2.       *)
(* The transaction reads the committed snapshot and commits atomically.    *)
(* V_base is the pointwise maximum of the clocks of everything in R and    *)
(* W; V_new bumps each written var once; every written var adopts V_new    *)
(* and enqueues (value, V_new) on each outgoing edge. The consumer's       *)
(* retained input is unchanged.                                            *)
(***************************************************************************)
ClientTxn(t) ==
    /\ t \notin committed
    /\ LET Vbase == MaxOfSet({SnapClock(n) : n \in TxR[t] \cup TxW[t]})
           Vnew  == [u \in Vars |->
                       IF u \in TxW[t] THEN Vbase[u] + 1 ELSE Vbase[u]]
       IN  /\ committed' = committed \cup {t}
           /\ stamp' = [stamp EXCEPT ![t] = Vnew]
           /\ base' = [base EXCEPT ![t] = Vbase]
           /\ readSnap' = [readSnap EXCEPT
                             ![t] = [n \in TxR[t] |-> SnapValue(n)]]
           /\ store' = [n \in Names |->
                          IF n \in TxW[t] THEN t ELSE store[n]]
           /\ clock' = [n \in Names |->
                          IF n \in TxW[t] THEN Vnew ELSE clock[n]]
           /\ pending' = [e \in Edges |->
                            IF e[1] \in TxW[t]
                            THEN pending[e] \cup {<<t, Vnew>>}
                            ELSE pending[e]]
    /\ UNCHANGED <<retained, seenAt>>

(***************************************************************************)
(* Internal-Propagation (section 3.3.2), with the batch criterion of       *)
(* section 7.3 in place of explicit histories. For each dependency, the    *)
(* def selects one pending pair, or keeps the retained one. V_target is    *)
(* the pointwise maximum of its own clock and the inputs' clocks. The      *)
(* batch is glitch-free if no input lags V_target on a source it depends   *)
(* on. The step must strictly advance the def's clock (section 6 takes a   *)
(* step only when it initializes a node or strictly grows its history);    *)
(* with equal clocks the value would be the same.                          *)
(***************************************************************************)
\* The batches f can choose: one pair per dependency. Built one dependency
\* at a time, because pairs on different edges hold values of different
\* shapes, which TLC can't put in one set.
Options(f, g) == pending[<<g, f>>] \cup {retained[<<g, f>>]}
RECURSIVE Choices(_, _)
Choices(f, D) ==
    IF D = {} THEN {[g \in {} |-> 0]}
    ELSE LET g == CHOOSE g \in D : TRUE
         IN  {(g :> p) @@ c : p \in Options(f, g), c \in Choices(f, D \ {g})}
Candidates(f) == Choices(f, Deps[f])

Propagate(f, c) ==
    LET Vt == Max2(clock[f], MaxOfSet({c[g][2] : g \in Deps[f]}))
        v  == Apply(f, [g \in Deps[f] |-> c[g][1]])
        n  == 1 + Cardinality({t \in Txns : seenAt[f][t] # 0})
    IN  /\ \A g \in Deps[f] : \A u \in SourcesOf[g] : c[g][2][u] >= Vt[u]
        /\ Vt # clock[f]
        /\ store' = [store EXCEPT ![f] = v]
        /\ clock' = [clock EXCEPT ![f] = Vt]
        /\ retained' = [e \in Edges |->
                          IF e[2] = f THEN c[e[1]] ELSE retained[e]]
        /\ pending' = [e \in Edges |->
                         IF e[2] = f THEN pending[e] \ {c[e[1]]}
                         ELSE IF e[1] = f THEN pending[e] \cup {<<v, Vt>>}
                         ELSE pending[e]]
        \* History: record which relevant transactions f now incorporates
        \* for the first time, at position n: one more than the number of
        \* transactions f has already incorporated. So n grows, by one or
        \* more, with each step that adds a transaction. It is local to f.
        /\ seenAt' = [seenAt EXCEPT ![f] =
                        [t \in Txns |->
                           IF /\ seenAt[f][t] = 0
                              /\ t \in committed
                              /\ TxW[t] \cap SourcesOf[f] # {}
                              /\ Leq(stamp[t], Vt)
                           THEN n ELSE seenAt[f][t]]]
        /\ UNCHANGED <<committed, stamp, base, readSnap>>

Next ==
    \/ \E t \in Txns : ClientTxn(t)
    \/ \E f \in Defs : \E c \in Candidates(f) : Propagate(f, c)

\* SafetySpec lets a refining model check safety separately from fairness.
SafetySpec == InitState /\ [][Next]_vars
Spec == SafetySpec
        /\ \A f \in Defs : WF_vars(\E c \in Candidates(f) : Propagate(f, c))

-----------------------------------------------------------------------------
(***************************************************************************)
(* Definitions of the plan's properties, and invariants that check them    *)
(* on A0. M1 and M1b reuse these definitions through the refinement        *)
(* mapping.                                                                *)
(***************************************************************************)

\* T(V) in section 7.4: the committed transactions a clock covers.
Covers(V, t) == Leq(stamp[t], V)

\* A clock names a cut, a set of committed transactions closed downward
\* under the clock order, and contains each transaction whole: if it
\* covers one of t's writes, it covers t (Lemma 7).
\*
\* The clock order carries write-write and write-read causality, not
\* read-write anti-dependencies. If t1 reads x = 0 and writes y, and t2
\* then overwrites x, locks order t1 before t2, yet their clocks are
\* incomparable. So a cut is causal, not a prefix of a serialization
\* order: a def on {x, y} may show t2's x with the y from before t1.
\* That is expected of propagation by vector clocks. Carrying such edges
\* would require each writer to learn the clocks of earlier readers.
\* Isolation is therefore stated over conflicts, and glitch freedom over
\* the clock order; NoCutSkipsAntiDependency below checks that the
\* observation is reachable.
AllOrNone(V) ==
    \A t \in committed :
        (\E w \in TxW[t] : V[w] >= stamp[t][w]) => Covers(V, t)

\* Atomicity: every clock in the system, at a node or in transit, sees each
\* committed transaction whole or not at all.
Atomicity ==
    /\ \A n \in Names : AllOrNone(clock[n])
    /\ \A e \in Edges : AllOrNone(retained[e][2])
    /\ \A e \in Edges : \A p \in pending[e] : AllOrNone(p[2])

\* No clock is ahead of the committed state, and no input, retained or in
\* transit, is ahead of its producer.
ClocksBounded ==
    /\ \A n \in Names : Leq(clock[n], Latest)
    /\ \A e \in Edges : Leq(retained[e][2], clock[e[1]])
    /\ \A e \in Edges : \A p \in pending[e] : Leq(p[2], clock[e[1]])

\* Two committed writes to the same var have distinct stamps on it
\* (Definition 8, clause 2). WriterAt and the write-write case of
\* Conflict rely on this; A0 has it by construction, and a model checking
\* these invariants on its own, outside the refinement, checks it here.
WritesOrdered ==
    \A t1, t2 \in committed :
        t1 # t2 => \A x \in TxW[t1] \cap TxW[t2] : stamp[t1][x] # stamp[t2][x]

\* Glitch freedom: each def's value, and each value in transit, equals
\* the program applied to the inputs of the cut its clock names
\* (agreement, Definition 7, through Theorem 9).
Agrees ==
    /\ \A n \in Names : store[n] = EvalAt(n, clock[n])
    /\ \A e \in Edges : retained[e][1] = EvalAt(e[1], retained[e][2])
    /\ \A e \in Edges : \A p \in pending[e] : p[1] = EvalAt(e[1], p[2])

\* Consistency: a transaction's reads come from one cut, V_base, and a
\* def's read is its function applied to the inputs in that cut.
Consistency ==
    \A t \in committed :
        /\ AllOrNone(base[t])
        /\ \A n \in TxR[t] : readSnap[t][n] = EvalAt(n, base[t])

\* Isolation: the conflict graph over committed transactions is acyclic.
\* A read of a def reads its sources, which the transaction locks (the
\* note in section 3.3.1). Edges come from each transaction's clocks, not
\* from a global order: t1 -> t2 when t2 overwrites t1's write, reads it
\* (or a later write), or overwrites what t1 read.
ReadVars == [t \in Txns |-> UNION {SourcesOf[n] : n \in TxR[t]}]
Conflict(t1, t2) ==
    /\ t1 # t2
    /\ \E x \in Vars :
        \/ /\ x \in TxW[t1] /\ x \in TxW[t2]
           /\ stamp[t1][x] < stamp[t2][x]
        \/ /\ x \in TxW[t1] /\ x \in ReadVars[t2]
           /\ stamp[t1][x] <= base[t2][x]
        \/ /\ x \in ReadVars[t1] /\ x \in TxW[t2]
           /\ base[t1][x] < stamp[t2][x]
ConflictEdges ==
    {<<t1, t2>> \in committed \X committed : Conflict(t1, t2)}
RECURSIVE Closure(_)
Closure(R) ==
    LET R2 == R \cup {<<a, c>> \in Txns \X Txns :
                         \E b \in Txns : <<a, b>> \in R /\ <<b, c>> \in R}
    IN  IF R2 = R THEN R ELSE Closure(R2)
Isolation == \A t \in committed : <<t, t>> \notin Closure(ConflictEdges)

\* Queue knows latest value (Definition 8, clause 7).
QueueKnowsLatest ==
    \A e \in Edges :
        LET cur == <<store[e[1]], clock[e[1]]>>
        IN  retained[e] = cur \/ cur \in pending[e]

\* One def's successive values use growing cuts.
GrowingCuts == [][\A f \in Defs : Leq(clock[f], clock'[f])]_vars

\* Value completion (Definition 9, Theorems 6 and 7): once transactions
\* stop committing, every def reaches the snapshot value. Transactions are
\* finite, so this is an eventually-always property.
Complete == \A f \in Defs : store[f] = SnapValue(f)
EventuallyComplete == <>[]Complete

\* The anti-dependency reachability check. A def's clock covers t2 but not
\* t1, although t1 read a var that t2 later overwrote. This must be
\* reachable: cuts follow the clock order, which has no read-write edges
\* (see AllOrNone). TLC checks it by reporting this invariant violated.
\* The def must depend on a var t1 writes, so it could observe t1; on a
\* sparse graph a def that can't would otherwise be a vacuous witness.
NoCutSkipsAntiDependency ==
    ~ \E f \in Defs : \E t1, t2 \in committed :
        /\ \E x \in ReadVars[t1] \cap TxW[t2] : base[t1][x] < stamp[t2][x]
        /\ TxW[t1] \cap SourcesOf[f] # {}
        /\ Covers(clock[f], t2)
        /\ ~ Covers(clock[f], t1)

\* The opposite-orders reachability check. Two defs observe two
\* transactions in opposite orders. This must be reachable: the semantics
\* imposes no global order on transactions that don't conflict. TLC
\* checks it by reporting this invariant violated.
NoOppositeOrders ==
    ~ \E f1, f2 \in Defs : \E t1, t2 \in Txns :
        /\ 0 < seenAt[f1][t1] /\ seenAt[f1][t1] < seenAt[f1][t2]
        /\ 0 < seenAt[f2][t2] /\ seenAt[f2][t2] < seenAt[f2][t1]
=============================================================================
