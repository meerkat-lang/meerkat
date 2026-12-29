----------------------------- MODULE Protocol -----------------------------
(***************************************************************************)
(* M1: the TLA+ model of Meerkat's distributed decision protocol (#191),   *)
(* refining A0 (Semantics.tla) for fixed scalar programs (milestone 1).    *)
(*                                                                         *)
(* Scope (docs/plan/distributed-transactions-plan.md):                     *)
(*   - Explicit participant states: Unknown, ActiveExec, ActiveIdle,       *)
(*     Prepared, Committing, Committed, Aborting, Aborted.                 *)
(*   - Full decision table for Prepare, Commit, Abort, and StatusQuery     *)
(*     (docs/design/distributed-transactions.md, "The decision protocol"). *)
(*   - Strict two-phase locking (read-only participants hold read locks    *)
(*     until the decision) with wait-die conflict resolution.              *)
(*   - Freeze, explicit Prepare, flat decision delivery with retries, and  *)
(*     presumed abort (including Aborted records for unknown transactions  *)
(*     and Coordinator forgetting an aborted transaction once acked).      *)
(*   - Duplicate and late work requests: repeated request ids return the   *)
(*     recorded reply while the transaction is live; recorded work replies *)
(*     are dropped when the Committed/Aborted outcome record is written,   *)
(*     and the outcome record refuses later work (open question 3).        *)
(*   - Unreliable network: arbitrary message loss, duplication, and        *)
(*     reordering (monotonic set of sent messages).                        *)
(*   - Node restarts that wipe in-flight transaction state, locks, work    *)
(*     replies, and outcome records, bumping node incarnations, assuming   *)
(*     the coordinator stays alive.                                        *)
(*                                                                         *)
(* Out of scope here (tracked as separate models in the plan):             *)
(*   - M1b: def propagation with vector clocks and section 7.3 glitch      *)
(*     freedom under per-node lock release (Defs = {} here).               *)
(*   - M1c: vanishing browser originator with server coordination (D6).    *)
(*   - M2/M3/M4: code updates, finalization, and version/type agreement.   *)
(*   - Durability and DVM-boundary interposition ("covered" reply).        *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS
    Nodes,                  \* set of node identifiers
    Restartable,            \* subset of Nodes that may restart
    Vars,                   \* set of scalar var names (Defs = {} in M1)
    Owner,                  \* Owner[u] \in Nodes: owning node of var u
    Txns,                   \* finite set of transaction identifiers
    Coord,                  \* Coord[t] \in Nodes: coordinator of txn t
    TxRank,                 \* TxRank[t] \in Nat: wait-die rank (smaller = older)
    Steps,                  \* Steps[t]: sequence of work-step records:
                            \*   [node |-> n, reads |-> R, writes |-> W, parent |-> j]
                            \*   parent = 0 for direct coordinator call;
                            \*   parent = j \in 1..(i-1) for nested sub-call from step j
    Init,                   \* initial value of every var
    MaxRestarts,            \* bound on total participant restarts
    AllowPostVoteRestart,   \* BOOLEAN: TRUE allows restarts while Prepared/Committing
    AllowSpontaneousAbort,  \* BOOLEAN: TRUE allows coordinator to abort during Running
    AllowStatusQuery,       \* BOOLEAN: TRUE allows StatusQuery/StatusReply actions
    DropCommitTo            \* subset of Nodes to which direct Commit delivery is blocked
                            \* (used to verify status-query commit recovery, scenario 5)

NONE == "NONE"
EmptyMap == [x \in {} |-> 0]

\* Derive A0's TxR and TxW directly from Steps so M1 and A0 always agree.
TxR == [t \in Txns |->
          UNION {Steps[t][i].reads : i \in 1..Len(Steps[t])}]
TxW == [t \in Txns |->
          UNION {Steps[t][i].writes : i \in 1..Len(Steps[t])}]

\* Unique child step of step j in txn t, or 0 if step j has no nested sub-call.
ChildSteps(t, j) == {i \in 1..Len(Steps[t]) : Steps[t][i].parent = j}
HasChild(t, j) == ChildSteps(t, j) # {}
ChildOf(t, j) == CHOOSE i \in ChildSteps(t, j) : TRUE

\* Next top-level step index >= idx, or Len(Steps[t]) + 1 if none remain.
RECURSIVE NextTopStep(_, _)
NextTopStep(t, idx) ==
    IF idx > Len(Steps[t]) THEN Len(Steps[t]) + 1
    ELSE IF Steps[t][idx].parent = 0 THEN idx
    ELSE NextTopStep(t, idx + 1)

\* All vars written by txn t that are owned by node n.
NodeWrites(n, t) == {u \in TxW[t] : Owner[u] = n}

ASSUME
    /\ Restartable \subseteq Nodes
    /\ \A u \in Vars : Owner[u] \in Nodes
    /\ \A t \in Txns : Coord[t] \in Nodes /\ Coord[t] \notin Restartable
    /\ \A t1, t2 \in Txns : t1 # t2 => TxRank[t1] # TxRank[t2]
    /\ \A t \in Txns :
         /\ Len(Steps[t]) >= 1
         /\ TxW[t] # {}
         /\ NextTopStep(t, 1) <= Len(Steps[t])
         /\ \A i \in 1..Len(Steps[t]) :
              LET s == Steps[t][i]
              IN  /\ s.node \in Nodes
                  /\ s.reads \subseteq Vars
                  /\ s.writes \subseteq Vars
                  /\ \A u \in s.reads \cup s.writes : Owner[u] = s.node
                  /\ s.parent \in 0..(i - 1)
                  /\ Cardinality(ChildSteps(t, i)) <= 1
    /\ Init \notin Txns
    /\ MaxRestarts \in Nat
    /\ AllowPostVoteRestart \in BOOLEAN
    /\ AllowSpontaneousAbort \in BOOLEAN
    /\ AllowStatusQuery \in BOOLEAN
    /\ DropCommitTo \subseteq Nodes

-----------------------------------------------------------------------------
(* Vector clocks, matching Semantics.tla (section 7.1).                    *)

Clock == [Vars -> Nat]
Zero == [u \in Vars |-> 0]
Max2(a, b) == [u \in Vars |-> IF a[u] >= b[u] THEN a[u] ELSE b[u]]
RECURSIVE MaxOfSet(_)
MaxOfSet(S) == IF S = {} THEN Zero
               ELSE LET c == CHOOSE c \in S : TRUE
                    IN  Max2(c, MaxOfSet(S \ {c}))

-----------------------------------------------------------------------------
VARIABLES
    \* --- Node-local committed state and lock table ---
    nodeStore,          \* nodeStore[u]: committed value of var u at Owner[u]
    nodeClock,          \* nodeClock[u]: committed clock of var u at Owner[u]
    rLocks,             \* rLocks[u] \subseteq Txns: shared read-lock holders
    wLock,              \* wLock[u] \in Txns \cup {NONE}: exclusive write-lock holder
    inc,                \* inc[n] \in Nat: current incarnation of node n (>= 1)

    \* --- Participant per-transaction state ---
    pState,             \* pState[n][t] \in {"Unknown", "ActiveExec", "ActiveIdle",
                        \*   "Prepared", "Committing", "Committed", "Aborting", "Aborted"}
    pActiveSteps,       \* pActiveSteps[n][t] \subseteq 1..Len(Steps[t]): executing/suspended steps
    pWrites,            \* pWrites[n][t] \subseteq Vars: vars buffered for write at n
    pLockedVars,        \* pLockedVars[n][t] \subseteq Vars: vars locked (read or write) at n
    pReplies,           \* pReplies[n][t]: map step |-> recorded WorkReply while txn is live
    pCommitClock,       \* pCommitClock[n][t]: V_new recorded when entering Committing

    \* --- Coordinator per-transaction state ---
    cState,             \* cState[t] \in {"Init", "Running", "Preparing",
                        \*   "DecidedCommit", "DecidedAbort", "ForgottenAbort"}
    cNextStep,          \* cNextStep[t] \in 1..(Len(Steps[t]) + 1): next top-level step
    cWaitingStep,       \* cWaitingStep[t] \in 0..Len(Steps[t]): in-flight top-level step
    cSentTo,            \* cSentTo[t] \subseteq Nodes: nodes directly sent WorkReq
    cParticipants,      \* cParticipants[t] \subseteq Nodes: discovered/frozen participants
    cPartInc,           \* cPartInc[t][n] \in Nat: incarnation recorded at first contact (0=unseen)
    cVotedYes,          \* cVotedYes[t] \subseteq Nodes: participants that voted yes in matching inc
    cVbase,             \* cVbase[t]: merged history clock from Prepare yes-votes
    cVnew,              \* cVnew[t]: V_new chosen at commit decision
    cReadSnap,          \* cReadSnap[t]: map u |-> value read during execution
    cAbortTargets,      \* cAbortTargets[t] \subseteq Nodes: targets for Abort delivery
    cAcked,             \* cAcked[t] \subseteq Nodes: participants that acked the decision
    cFaulted,           \* cFaulted[t] \subseteq Nodes: participants with terminal Commit fault

    \* --- Unreliable network (loss, duplication, reordering) ---
    msgs,               \* monotonic set of sent messages

    \* --- Auxiliary history variables for properties & bounds ---
    restartCount,       \* total restarts performed (<= MaxRestarts)
    hasVotedYes,        \* hasVotedYes[n][t]: TRUE once n entered Prepared for t
    appliedCommit,      \* appliedCommit[n][t]: TRUE once n applied Commit for t
    lostPostVote,       \* lostPostVote[n][t]: TRUE if n restarted while Prepared/Committing
    lostUnackedOutcome, \* lostUnackedOutcome[n][t]: TRUE if n restarted while Committed & unacked
    lateRefusedAfterOut,\* witness flag: WorkReq refused by Committed/Aborted outcome record
    orphanResolved      \* witness flag: unreported ActiveIdle participant cleaned up via StatusQuery

vars == <<nodeStore, nodeClock, rLocks, wLock, inc,
          pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
          cState, cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
          cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets, cAcked, cFaulted,
          msgs, restartCount, hasVotedYes, appliedCommit, lostPostVote,
          lostUnackedOutcome, lateRefusedAfterOut, orphanResolved>>

-----------------------------------------------------------------------------
(* Lock helpers (strict 2PL + wait-die).                                   *)

CanReadLock(t, u) == wLock[u] \in {NONE, t}
CanWriteLock(t, u) == wLock[u] \in {NONE, t} /\ (rLocks[u] \ {t}) = {}

CanAcquireStepLocks(t, R, W) ==
    /\ \A u \in R : CanReadLock(t, u)
    /\ \A u \in W : CanWriteLock(t, u)

\* Other transactions holding a lock that conflicts with (R, W) for txn t.
ConflictingHolders(t, R, W) ==
    LET wConflicts == {wLock[u] : u \in R \cup W} \ {NONE, t}
        rConflicts == (UNION {rLocks[u] : u \in W}) \ {t}
    IN  wConflicts \cup rConflicts

\* Wait-die: a younger transaction (higher rank) dies if an older one holds a
\* conflicting lock; an older transaction waits for younger holders.
MustDieOnConflict(t, R, W) ==
    \E t2 \in ConflictingHolders(t, R, W) : TxRank[t2] < TxRank[t]

ReleaseNodeLocks(n, t) ==
    /\ rLocks' = [u \in Vars |->
                    IF Owner[u] = n THEN rLocks[u] \ {t} ELSE rLocks[u]]
    /\ wLock' = [u \in Vars |->
                   IF Owner[u] = n /\ wLock[u] = t THEN NONE ELSE wLock[u]]

\* Participant's history for t: pointwise max of clocks of all vars locked by t at n.
ParticipantHistory(n, t) ==
    MaxOfSet({nodeClock[u] : u \in pLockedVars[n][t]})

\* Check whether a set of <<node, inc>> pairs is internally consistent and
\* agrees with an existing incarnation map incMap (0 = not yet recorded).
IncConsistent(incMap, pairs) ==
    /\ \A p1, p2 \in pairs : p1[1] = p2[1] => p1[2] = p2[2]
    /\ \A pair \in pairs :
         incMap[pair[1]] = 0 \/ incMap[pair[1]] = pair[2]

MergePartInc(incMap, pairs) ==
    [n \in Nodes |->
       IF \E pair \in pairs : pair[1] = n
       THEN (CHOOSE pair \in pairs : pair[1] = n)[2]
       ELSE incMap[n]]

NodesOfPairs(pairs) == {pair[1] : pair \in pairs}

-----------------------------------------------------------------------------
(* Initial state.                                                          *)

InitState ==
    /\ nodeStore = [u \in Vars |-> Init]
    /\ nodeClock = [u \in Vars |-> Zero]
    /\ rLocks = [u \in Vars |-> {}]
    /\ wLock = [u \in Vars |-> NONE]
    /\ inc = [n \in Nodes |-> 1]
    /\ pState = [n \in Nodes |-> [t \in Txns |-> "Unknown"]]
    /\ pActiveSteps = [n \in Nodes |-> [t \in Txns |-> {}]]
    /\ pWrites = [n \in Nodes |-> [t \in Txns |-> {}]]
    /\ pLockedVars = [n \in Nodes |-> [t \in Txns |-> {}]]
    /\ pReplies = [n \in Nodes |-> [t \in Txns |-> EmptyMap]]
    /\ pCommitClock = [n \in Nodes |-> [t \in Txns |-> Zero]]
    /\ cState = [t \in Txns |-> "Init"]
    /\ cNextStep = [t \in Txns |-> NextTopStep(t, 1)]
    /\ cWaitingStep = [t \in Txns |-> 0]
    /\ cSentTo = [t \in Txns |-> {}]
    /\ cParticipants = [t \in Txns |-> {}]
    /\ cPartInc = [t \in Txns |-> [n \in Nodes |-> 0]]
    /\ cVotedYes = [t \in Txns |-> {}]
    /\ cVbase = [t \in Txns |-> Zero]
    /\ cVnew = [t \in Txns |-> Zero]
    /\ cReadSnap = [t \in Txns |-> EmptyMap]
    /\ cAbortTargets = [t \in Txns |-> {}]
    /\ cAcked = [t \in Txns |-> {}]
    /\ cFaulted = [t \in Txns |-> {}]
    /\ msgs = {}
    /\ restartCount = 0
    /\ hasVotedYes = [n \in Nodes |-> [t \in Txns |-> FALSE]]
    /\ appliedCommit = [n \in Nodes |-> [t \in Txns |-> FALSE]]
    /\ lostPostVote = [n \in Nodes |-> [t \in Txns |-> FALSE]]
    /\ lostUnackedOutcome = [n \in Nodes |-> [t \in Txns |-> FALSE]]
    /\ lateRefusedAfterOut = FALSE
    /\ orphanResolved = FALSE

-----------------------------------------------------------------------------
(* Coordinator actions: execution, freeze/prepare, decisions, status.      *)

\* Start a transaction and dispatch its first top-level work step.
CoordStartTxn(t) ==
    /\ cState[t] = "Init"
    /\ LET i == cNextStep[t]
           dst == Steps[t][i].node
           req == [type |-> "WorkReq", txn |-> t, step |-> i,
                   from |-> Coord[t], to |-> dst]
       IN  /\ cState' = [cState EXCEPT ![t] = "Running"]
           /\ cWaitingStep' = [cWaitingStep EXCEPT ![t] = i]
           /\ cSentTo' = [cSentTo EXCEPT ![t] = cSentTo[t] \cup {dst}]
           /\ msgs' = msgs \cup {req}
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cNextStep, cParticipants, cPartInc, cVotedYes, cVbase, cVnew,
                   cReadSnap, cAbortTargets, cAcked, cFaulted, restartCount,
                   hasVotedYes, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Dispatch the next top-level work step once the previous one replied.
CoordSendNextStep(t) ==
    /\ cState[t] = "Running"
    /\ cWaitingStep[t] = 0
    /\ cNextStep[t] <= Len(Steps[t])
    /\ LET i == cNextStep[t]
           dst == Steps[t][i].node
           req == [type |-> "WorkReq", txn |-> t, step |-> i,
                   from |-> Coord[t], to |-> dst]
       IN  /\ cWaitingStep' = [cWaitingStep EXCEPT ![t] = i]
           /\ cSentTo' = [cSentTo EXCEPT ![t] = cSentTo[t] \cup {dst}]
           /\ msgs' = msgs \cup {req}
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cState, cNextStep, cParticipants, cPartInc, cVotedYes, cVbase,
                   cVnew, cReadSnap, cAbortTargets, cAcked, cFaulted, restartCount,
                   hasVotedYes, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Process a WorkReply for the coordinator's currently awaited top-level step.
\* Checks ok and incarnation consistency (including every reported participant);
\* any failure or incarnation mismatch aborts the transaction.
CoordHandleWorkReply(t, m) ==
    /\ cState[t] = "Running"
    /\ m \in msgs
    /\ m.type = "WorkReply"
    /\ m.txn = t
    /\ m.to = Coord[t]
    /\ m.step = cWaitingStep[t]
    /\ IF m.ok /\ IncConsistent(cPartInc[t], m.parts)
       THEN /\ cParticipants' = [cParticipants EXCEPT ![t] =
                                   cParticipants[t] \cup NodesOfPairs(m.parts)]
            /\ cPartInc' = [cPartInc EXCEPT ![t] =
                              MergePartInc(cPartInc[t], m.parts)]
            /\ cReadSnap' = [cReadSnap EXCEPT ![t] = cReadSnap[t] @@ m.reads]
            /\ cWaitingStep' = [cWaitingStep EXCEPT ![t] = 0]
            /\ cNextStep' = [cNextStep EXCEPT ![t] = NextTopStep(t, m.step + 1)]
            /\ UNCHANGED <<cState, cAbortTargets, msgs>>
       ELSE LET targets == cParticipants[t] \cup cSentTo[t] \cup NodesOfPairs(m.parts)
                aborts == {[type |-> "Abort", txn |-> t, to |-> p] : p \in targets}
            IN  /\ cState' = [cState EXCEPT ![t] = "DecidedAbort"]
                /\ cWaitingStep' = [cWaitingStep EXCEPT ![t] = 0]
                /\ cAbortTargets' = [cAbortTargets EXCEPT ![t] = targets]
                /\ msgs' = msgs \cup aborts
                /\ UNCHANGED <<cParticipants, cPartInc, cReadSnap, cNextStep>>
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cSentTo, cVotedYes, cVbase, cVnew, cAcked, cFaulted, restartCount,
                   hasVotedYes, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Spontaneous abort while Running (e.g., timeout, lost reply, local abort).
\* Sends Abort to every participant the coordinator knows of (cParticipants \cup cSentTo).
\* Unreported nested sub-participants are not in this set and clean up via StatusQuery.
CoordAbortRunning(t) ==
    /\ AllowSpontaneousAbort
    /\ cState[t] = "Running"
    /\ cSentTo[t] # {}
    /\ LET targets == cParticipants[t] \cup cSentTo[t]
           aborts == {[type |-> "Abort", txn |-> t, to |-> p] : p \in targets}
       IN  /\ cState' = [cState EXCEPT ![t] = "DecidedAbort"]
           /\ cWaitingStep' = [cWaitingStep EXCEPT ![t] = 0]
           /\ cAbortTargets' = [cAbortTargets EXCEPT ![t] = targets]
           /\ msgs' = msgs \cup aborts
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cNextStep, cSentTo, cParticipants, cPartInc, cVotedYes, cVbase,
                   cVnew, cReadSnap, cAcked, cFaulted, restartCount,
                   hasVotedYes, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Freeze execution once all steps have replied, and send Prepare in parallel
\* to every participant in the frozen set, carrying each participant's recorded
\* incarnation (expectedInc) so a restarted node cannot prepare recreated work.
CoordFreezeAndPrepare(t) ==
    /\ cState[t] = "Running"
    /\ cWaitingStep[t] = 0
    /\ cNextStep[t] > Len(Steps[t])
    /\ LET preps == {[type |-> "Prepare", txn |-> t, to |-> p,
                      expectedInc |-> cPartInc[t][p]] : p \in cParticipants[t]}
       IN  /\ cState' = [cState EXCEPT ![t] = "Preparing"]
           /\ msgs' = msgs \cup preps
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
                   cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets, cAcked,
                   cFaulted, restartCount, hasVotedYes, appliedCommit,
                   lostPostVote, lostUnackedOutcome, lateRefusedAfterOut,
                   orphanResolved>>

\* Process a PrepareReply from a frozen participant.
\* A yes vote with matching incarnation merges its reported history into cVbase;
\* a no vote or an incarnation mismatch aborts the transaction cleanly (no fault).
CoordHandlePrepareReply(t, m) ==
    /\ cState[t] = "Preparing"
    /\ m \in msgs
    /\ m.type = "PrepareReply"
    /\ m.txn = t
    /\ m.from \in cParticipants[t]
    /\ m.from \notin cVotedYes[t]
    /\ IF m.vote = "yes" /\ m.inc = cPartInc[t][m.from]
       THEN /\ cVotedYes' = [cVotedYes EXCEPT ![t] = cVotedYes[t] \cup {m.from}]
            /\ cVbase' = [cVbase EXCEPT ![t] = Max2(cVbase[t], m.hist)]
            /\ UNCHANGED <<cState, cAbortTargets, msgs>>
       ELSE LET targets == cParticipants[t]
                aborts == {[type |-> "Abort", txn |-> t, to |-> p] : p \in targets}
            IN  /\ cState' = [cState EXCEPT ![t] = "DecidedAbort"]
                /\ cAbortTargets' = [cAbortTargets EXCEPT ![t] = targets]
                /\ msgs' = msgs \cup aborts
                /\ UNCHANGED <<cVotedYes, cVbase>>
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
                   cVnew, cReadSnap, cAcked, cFaulted, restartCount,
                   hasVotedYes, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Decide Commit once every frozen participant has voted yes in its recorded
\* incarnation. Computes V_new via Simultaneous Bump (section 7.2) and sends
\* Commit flat to every participant in parallel, carrying expectedInc.
\* This is the A0 commit point.
CoordDecideCommit(t) ==
    /\ cState[t] = "Preparing"
    /\ cVotedYes[t] = cParticipants[t]
    /\ LET vnew == [u \in Vars |->
                      IF u \in TxW[t] THEN cVbase[t][u] + 1 ELSE cVbase[t][u]]
           commits == {[type |-> "Commit", txn |-> t, to |-> p,
                        vnew |-> vnew, expectedInc |-> cPartInc[t][p]] :
                         p \in cParticipants[t]}
       IN  /\ cState' = [cState EXCEPT ![t] = "DecidedCommit"]
           /\ cVnew' = [cVnew EXCEPT ![t] = vnew]
           /\ msgs' = msgs \cup commits
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
                   cVotedYes, cVbase, cReadSnap, cAbortTargets, cAcked, cFaulted,
                   restartCount, hasVotedYes, appliedCommit, lostPostVote,
                   lostUnackedOutcome, lateRefusedAfterOut, orphanResolved>>

\* Process a DecisionReply for Commit or Abort.
\* For Commit: only "done" with the recorded incarnation retires the obligation as
\* acknowledged; "unknown", "refused", or an incarnation mismatch is a terminal
\* fault and is NEVER accepted as delivery.
\* For Abort: "done" retires the obligation even from a new incarnation (presumed abort).
CoordHandleDecisionReply(t, m) ==
    /\ m \in msgs
    /\ m.type = "DecisionReply"
    /\ m.txn = t
    /\ \/ /\ cState[t] = "DecidedCommit"
          /\ m.for = "commit"
          /\ m.from \in cParticipants[t]
          /\ m.from \notin cAcked[t]
          /\ m.from \notin cFaulted[t]
          /\ IF m.kind = "done" /\ m.inc = cPartInc[t][m.from]
             THEN /\ cAcked' = [cAcked EXCEPT ![t] = cAcked[t] \cup {m.from}]
                  /\ UNCHANGED cFaulted
             ELSE /\ cFaulted' = [cFaulted EXCEPT ![t] = cFaulted[t] \cup {m.from}]
                  /\ UNCHANGED cAcked
       \/ /\ cState[t] = "DecidedAbort"
          /\ m.for = "abort"
          /\ m.from \in cAbortTargets[t]
          /\ m.from \notin cAcked[t]
          /\ m.from \notin cFaulted[t]
          /\ IF m.kind = "done"
             THEN /\ cAcked' = [cAcked EXCEPT ![t] = cAcked[t] \cup {m.from}]
                  /\ UNCHANGED cFaulted
             ELSE /\ cFaulted' = [cFaulted EXCEPT ![t] = cFaulted[t] \cup {m.from}]
                  /\ UNCHANGED cAcked
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cState, cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
                   cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets, msgs,
                   restartCount, hasVotedYes, appliedCommit, lostPostVote,
                   lostUnackedOutcome, lateRefusedAfterOut, orphanResolved>>

\* Presumed abort: once all known abort targets have acknowledged, the coordinator
\* may forget the aborted transaction and answer "unknown" to later status queries.
CoordForgetAbort(t) ==
    /\ cState[t] = "DecidedAbort"
    /\ cAbortTargets[t] \subseteq cAcked[t]
    /\ cState' = [cState EXCEPT ![t] = "ForgottenAbort"]
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
                   cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets, cAcked,
                   cFaulted, msgs, restartCount, hasVotedYes, appliedCommit,
                   lostPostVote, lostUnackedOutcome, lateRefusedAfterOut,
                   orphanResolved>>

\* Coordinator answers a StatusQuery from a participant once decided.
\* Answering "pending" while Running or Preparing leaves participant state
\* unchanged (a stuttering step), so pending replies are omitted to avoid
\* multiplying the state space with no-op messages.
\* A committed reply carries the full Commit payload (V_new) only when the
\* participant's incarnation matches cPartInc[t][m.from]; if a participant of a
\* DecidedCommit queries from a new incarnation, the coordinator records a fault
\* (if not already acked) and replies "aborted" so any recreated Active state is
\* discarded without applying a partial commit.
CoordHandleStatusQuery(t, m) ==
    /\ m \in msgs
    /\ m.type = "StatusQuery"
    /\ m.txn = t
    /\ cState[t] \in {"DecidedCommit", "DecidedAbort", "ForgottenAbort"}
    /\ LET staleCommitPart ==
             /\ cState[t] = "DecidedCommit"
             /\ m.from \in cParticipants[t]
             /\ m.inc # cPartInc[t][m.from]
           reply ==
             CASE cState[t] = "DecidedCommit" /\ m.from \in cParticipants[t] /\ m.inc = cPartInc[t][m.from] ->
                    [type |-> "StatusReply", txn |-> t, to |-> m.from, inc |-> m.inc,
                     status |-> "committed", vnew |-> cVnew[t]]
               [] cState[t] = "DecidedCommit" ->
                    [type |-> "StatusReply", txn |-> t, to |-> m.from, inc |-> m.inc,
                     status |-> "aborted", vnew |-> Zero]
               [] cState[t] = "DecidedAbort" ->
                    [type |-> "StatusReply", txn |-> t, to |-> m.from, inc |-> m.inc,
                     status |-> "aborted", vnew |-> Zero]
               [] OTHER ->
                    [type |-> "StatusReply", txn |-> t, to |-> m.from, inc |-> m.inc,
                     status |-> "unknown", vnew |-> Zero]
           addFault == staleCommitPart /\ m.from \notin cAcked[t] /\ m.from \notin cFaulted[t]
       IN  /\ (reply \notin msgs \/ addFault)
           /\ msgs' = msgs \cup {reply}
           /\ cFaulted' = IF addFault
                          THEN [cFaulted EXCEPT ![t] = cFaulted[t] \cup {m.from}]
                          ELSE cFaulted
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pState, pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cState, cNextStep, cWaitingStep, cSentTo, cParticipants, cPartInc,
                   cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets, cAcked,
                   restartCount, hasVotedYes, appliedCommit, lostPostVote,
                   lostUnackedOutcome, lateRefusedAfterOut, orphanResolved>>

-----------------------------------------------------------------------------
(* Participant actions: work execution, duplicates/late work, decision     *)
(* table (Prepare, Commit, Abort), local apply/discard, and status queries.*)

\* Receive a WorkReq at participant n:
\*   1. Repeated step id while txn is live -> answer from recorded reply (idempotent).
\*   2. Freeze / outcome record (Prepared, Committing, Committed, Aborting, Aborted)
\*      -> refuse without executing or mutating state.
\*   3. Unknown / ActiveIdle -> acquire locks (or die on wait-die conflict),
\*      enter ActiveExec, and forward any nested child step.
ParticipantReceiveWork(n, m) ==
    /\ m \in msgs
    /\ m.type = "WorkReq"
    /\ m.to = n
    /\ LET t == m.txn
           i == m.step
           s == Steps[t][i]
           st == pState[n][t]
       IN  \/ \* Case 1: duplicate request id while transaction is live
              /\ i \in DOMAIN pReplies[n][t]
              /\ LET rec == pReplies[n][t][i]
                 IN  /\ rec \notin msgs
                     /\ msgs' = msgs \cup {rec}
              /\ UNCHANGED <<rLocks, wLock, pState, pActiveSteps, lateRefusedAfterOut>>

           \/ \* Case 2: frozen or outcome record -> refuse without mutating state
              /\ i \notin DOMAIN pReplies[n][t]
              /\ st \in {"Prepared", "Committing", "Committed", "Aborting", "Aborted"}
              /\ LET refusal == [type |-> "WorkReply", txn |-> t, step |-> i,
                                 from |-> n, to |-> m.from, inc |-> inc[n],
                                 ok |-> FALSE, parts |-> {<<n, inc[n]>>},
                                 reads |-> EmptyMap]
                     isOut == st \in {"Committed", "Aborted"}
                     callerWaiting ==
                       \/ (m.from = Coord[t] /\ cState[t] = "Running" /\ cWaitingStep[t] = i)
                       \/ (m.from # Coord[t] /\ pState[m.from][t] = "ActiveExec")
                 IN  /\ \/ (callerWaiting /\ refusal \notin msgs)
                        \/ (isOut /\ ~lateRefusedAfterOut)
                     /\ msgs' = IF callerWaiting THEN msgs \cup {refusal} ELSE msgs
                     /\ lateRefusedAfterOut' = (lateRefusedAfterOut \/ isOut)
              /\ UNCHANGED <<rLocks, wLock, pState, pActiveSteps>>

           \/ \* Case 3a: Unknown, ActiveIdle, or ActiveExec (nested callback), locks available
              /\ i \notin DOMAIN pReplies[n][t]
              /\ i \notin pActiveSteps[n][t]
              /\ st \in {"Unknown", "ActiveIdle", "ActiveExec"}
              /\ CanAcquireStepLocks(t, s.reads, s.writes)
              /\ rLocks' = [u \in Vars |->
                              IF u \in s.reads THEN rLocks[u] \cup {t} ELSE rLocks[u]]
              /\ wLock' = [u \in Vars |->
                             IF u \in s.writes THEN t ELSE wLock[u]]
              /\ pState' = [pState EXCEPT ![n][t] = "ActiveExec"]
              /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = pActiveSteps[n][t] \cup {i}]
              /\ IF HasChild(t, i)
                 THEN LET ci == ChildOf(t, i)
                          creq == [type |-> "WorkReq", txn |-> t, step |-> ci,
                                   from |-> n, to |-> Steps[t][ci].node]
                      IN  msgs' = msgs \cup {creq}
                 ELSE UNCHANGED msgs
              /\ UNCHANGED lateRefusedAfterOut

           \/ \* Case 3b: Unknown, ActiveIdle, or ActiveExec, wait-die conflict with older txn -> die
              /\ i \notin DOMAIN pReplies[n][t]
              /\ i \notin pActiveSteps[n][t]
              /\ st \in {"Unknown", "ActiveIdle", "ActiveExec"}
              /\ ~CanAcquireStepLocks(t, s.reads, s.writes)
              /\ MustDieOnConflict(t, s.reads, s.writes)
              /\ LET refusal == [type |-> "WorkReply", txn |-> t, step |-> i,
                                 from |-> n, to |-> m.from, inc |-> inc[n],
                                 ok |-> FALSE, parts |-> {<<n, inc[n]>>},
                                 reads |-> EmptyMap]
                 IN  /\ refusal \notin msgs
                     /\ msgs' = msgs \cup {refusal}
              /\ UNCHANGED <<rLocks, wLock, pState, pActiveSteps, lateRefusedAfterOut>>
    /\ UNCHANGED <<nodeStore, nodeClock, inc, pWrites, pLockedVars, pReplies,
                   pCommitClock, cState, cNextStep, cWaitingStep, cSentTo,
                   cParticipants, cPartInc, cVotedYes, cVbase, cVnew, cReadSnap,
                   cAbortTargets, cAcked, cFaulted, restartCount, hasVotedYes,
                   appliedCommit, lostPostVote, lostUnackedOutcome, orphanResolved>>

\* Complete an ActiveExec leaf step i (with no child step) at participant n.
ParticipantFinishLeafWork(n, t, i) ==
    /\ pState[n][t] = "ActiveExec"
    /\ i \in pActiveSteps[n][t]
    /\ LET s == Steps[t][i]
           caller == IF s.parent = 0 THEN Coord[t] ELSE Steps[t][s.parent].node
           rvals == [u \in s.reads |-> nodeStore[u]]
           reply == [type |-> "WorkReply", txn |-> t, step |-> i,
                     from |-> n, to |-> caller, inc |-> inc[n],
                     ok |-> TRUE, parts |-> {<<n, inc[n]>>}, reads |-> rvals]
           rem == pActiveSteps[n][t] \ {i}
       IN  /\ ~HasChild(t, i)
           /\ pState' = [pState EXCEPT ![n][t] = IF rem = {} THEN "ActiveIdle" ELSE "ActiveExec"]
           /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = rem]
           /\ pWrites' = [pWrites EXCEPT ![n][t] = pWrites[n][t] \cup s.writes]
           /\ pLockedVars' = [pLockedVars EXCEPT ![n][t] =
                                pLockedVars[n][t] \cup s.reads \cup s.writes]
           /\ pReplies' = [pReplies EXCEPT ![n][t] = pReplies[n][t] @@ (i :> reply)]
           /\ msgs' = msgs \cup {reply}
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc, pCommitClock,
                   cState, cNextStep, cWaitingStep, cSentTo, cParticipants,
                   cPartInc, cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets,
                   cAcked, cFaulted, restartCount, hasVotedYes, appliedCommit,
                   lostPostVote, lostUnackedOutcome, lateRefusedAfterOut,
                   orphanResolved>>

\* Complete an ActiveExec parent step i that delegated to a nested child step,
\* upon receiving the child's WorkReply. Reports both self and child's participants.
ParticipantFinishParentWork(n, t, i, cm) ==
    /\ pState[n][t] = "ActiveExec"
    /\ i \in pActiveSteps[n][t]
    /\ cm \in msgs
    /\ cm.type = "WorkReply"
    /\ cm.txn = t
    /\ cm.to = n
    /\ LET s == Steps[t][i]
           caller == IF s.parent = 0 THEN Coord[t] ELSE Steps[t][s.parent].node
           allParts == cm.parts \cup {<<n, inc[n]>>}
           okChild == cm.ok /\ IncConsistent([x \in Nodes |-> 0], allParts)
           rvals == IF okChild
                    THEN [u \in s.reads |-> nodeStore[u]] @@ cm.reads
                    ELSE EmptyMap
           reply == [type |-> "WorkReply", txn |-> t, step |-> i,
                     from |-> n, to |-> caller, inc |-> inc[n],
                     ok |-> okChild, parts |-> allParts, reads |-> rvals]
           rem == pActiveSteps[n][t] \ {i}
       IN  /\ HasChild(t, i)
           /\ cm.step = ChildOf(t, i)
           /\ pState' = [pState EXCEPT ![n][t] = IF rem = {} THEN "ActiveIdle" ELSE "ActiveExec"]
           /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = rem]
           /\ pWrites' = [pWrites EXCEPT ![n][t] =
                            IF okChild THEN pWrites[n][t] \cup s.writes
                            ELSE pWrites[n][t]]
           /\ pLockedVars' = [pLockedVars EXCEPT ![n][t] =
                                pLockedVars[n][t] \cup s.reads \cup s.writes]
           /\ pReplies' = [pReplies EXCEPT ![n][t] = pReplies[n][t] @@ (i :> reply)]
           /\ msgs' = msgs \cup {reply}
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc, pCommitClock,
                   cState, cNextStep, cWaitingStep, cSentTo, cParticipants,
                   cPartInc, cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets,
                   cAcked, cFaulted, restartCount, hasVotedYes, appliedCommit,
                   lostPostVote, lostUnackedOutcome, lateRefusedAfterOut,
                   orphanResolved>>

\* Decision table column 1: Reply to Prepare at participant n.
\*   Incarnation mismatch (inc[n] # m.expectedInc): never prepare recreated state;
\*     stop/discard any Active state (or record Aborted if Unknown) and vote no.
\*   Matching incarnation:
\*     ActiveIdle                    -> become Prepared, vote yes (with history)
\*     ActiveExec                    -> vote no
\*     Prepared/Committing/Committed -> vote yes again (late repeat)
\*     Aborting/Aborted              -> vote no
\*     Unknown                       -> record Aborted, vote no
ParticipantHandlePrepare(n, m) ==
    /\ m \in msgs
    /\ m.type = "Prepare"
    /\ m.to = n
    /\ LET t == m.txn
           st == pState[n][t]
       IN  \/ /\ inc[n] # m.expectedInc
              /\ LET reply == [type |-> "PrepareReply", txn |-> t, from |-> n,
                               inc |-> inc[n], vote |-> "no", hist |-> Zero]
                 IN  \/ /\ st \in {"ActiveIdle", "ActiveExec"}
                        /\ pState' = [pState EXCEPT ![n][t] = "Aborting"]
                        /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = {}]
                        /\ msgs' = msgs \cup {reply}
                        /\ UNCHANGED <<pReplies, hasVotedYes>>
                     \/ /\ st = "Unknown"
                        /\ pState' = [pState EXCEPT ![n][t] = "Aborted"]
                        /\ pReplies' = [pReplies EXCEPT ![n][t] = EmptyMap]
                        /\ msgs' = msgs \cup {reply}
                        /\ UNCHANGED <<pActiveSteps, hasVotedYes>>
                     \/ /\ st \in {"Aborting", "Aborted"}
                        /\ reply \notin msgs
                        /\ msgs' = msgs \cup {reply}
                        /\ UNCHANGED <<pState, pActiveSteps, pReplies, hasVotedYes>>

           \/ /\ inc[n] = m.expectedInc
              /\ st = "ActiveIdle"
              /\ LET reply == [type |-> "PrepareReply", txn |-> t, from |-> n,
                               inc |-> inc[n], vote |-> "yes",
                               hist |-> ParticipantHistory(n, t)]
                 IN  /\ pState' = [pState EXCEPT ![n][t] = "Prepared"]
                     /\ hasVotedYes' = [hasVotedYes EXCEPT ![n][t] = TRUE]
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pActiveSteps, pReplies>>

           \/ /\ inc[n] = m.expectedInc
              /\ st \in {"Prepared", "Committing", "Committed"}
              /\ ~\E pm \in msgs :
                   /\ pm.type = "PrepareReply"
                   /\ pm.txn = t /\ pm.from = n /\ pm.inc = inc[n] /\ pm.vote = "yes"
              /\ LET reply == [type |-> "PrepareReply", txn |-> t, from |-> n,
                               inc |-> inc[n], vote |-> "yes",
                               hist |-> IF st = "Prepared"
                                        THEN ParticipantHistory(n, t)
                                        ELSE Zero]
                 IN  /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pReplies, hasVotedYes>>

           \/ /\ inc[n] = m.expectedInc
              /\ st \in {"ActiveExec", "Aborting", "Aborted"}
              /\ LET reply == [type |-> "PrepareReply", txn |-> t, from |-> n,
                               inc |-> inc[n], vote |-> "no", hist |-> Zero]
                 IN  /\ reply \notin msgs
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pReplies, hasVotedYes>>

           \/ /\ inc[n] = m.expectedInc
              /\ st = "Unknown"
              /\ LET reply == [type |-> "PrepareReply", txn |-> t, from |-> n,
                               inc |-> inc[n], vote |-> "no", hist |-> Zero]
                 IN  /\ pState' = [pState EXCEPT ![n][t] = "Aborted"]
                     /\ pReplies' = [pReplies EXCEPT ![n][t] = EmptyMap]
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pActiveSteps, hasVotedYes>>
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pWrites, pLockedVars, pCommitClock, cState, cNextStep,
                   cWaitingStep, cSentTo, cParticipants, cPartInc, cVotedYes,
                   cVbase, cVnew, cReadSnap, cAbortTargets, cAcked, cFaulted,
                   restartCount, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Decision table column 2: Reply to Commit at participant n.
\*   Incarnation mismatch (inc[n] # m.expectedInc, before durability):
\*     Unknown                       -> reply unknown (lost state; a fault)
\*     ActiveIdle/ActiveExec/Prepared -> discard bogus recreated state (Aborting),
\*                                       reply refused (a fault)
\*     Aborting/Aborted              -> reply refused (a fault)
\*   Matching incarnation:
\*     Prepared                      -> enter Committing (apply before done)
\*     Committing                    -> wait until applied (no done sent yet)
\*     Committed                     -> reply done
\*     ActiveIdle/ActiveExec         -> reply refused (never voted; a fault)
\*     Aborting/Aborted              -> reply refused (aborted)
\*     Unknown                       -> reply unknown (lost state; a fault)
ParticipantHandleCommit(n, m) ==
    /\ m \in msgs
    /\ m.type = "Commit"
    /\ m.to = n
    /\ n \notin DropCommitTo
    /\ LET t == m.txn
           st == pState[n][t]
       IN  \/ /\ inc[n] # m.expectedInc
              /\ \/ /\ st = "Unknown"
                    /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                                     inc |-> inc[n], for |-> "commit", kind |-> "unknown"]
                       IN  /\ reply \notin msgs
                           /\ msgs' = msgs \cup {reply}
                           /\ UNCHANGED <<pState, pActiveSteps, pCommitClock>>
                 \/ /\ st \in {"ActiveIdle", "ActiveExec", "Prepared"}
                    /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                                     inc |-> inc[n], for |-> "commit", kind |-> "refused"]
                       IN  /\ pState' = [pState EXCEPT ![n][t] = "Aborting"]
                           /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = {}]
                           /\ msgs' = msgs \cup {reply}
                           /\ UNCHANGED pCommitClock
                 \/ /\ st \in {"Aborting", "Aborted"}
                    /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                                     inc |-> inc[n], for |-> "commit", kind |-> "refused"]
                       IN  /\ reply \notin msgs
                           /\ msgs' = msgs \cup {reply}
                           /\ UNCHANGED <<pState, pActiveSteps, pCommitClock>>

           \/ /\ inc[n] = m.expectedInc
              /\ st = "Prepared"
              /\ pState' = [pState EXCEPT ![n][t] = "Committing"]
              /\ pCommitClock' = [pCommitClock EXCEPT ![n][t] = m.vnew]
              /\ UNCHANGED <<pActiveSteps, msgs>>

           \/ /\ inc[n] = m.expectedInc
              /\ st = "Committed"
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "commit", kind |-> "done"]
                 IN  /\ reply \notin msgs
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pCommitClock>>

           \/ /\ inc[n] = m.expectedInc
              /\ st \in {"ActiveIdle", "ActiveExec", "Aborting", "Aborted"}
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "commit", kind |-> "refused"]
                 IN  /\ reply \notin msgs
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pCommitClock>>

           \/ /\ inc[n] = m.expectedInc
              /\ st = "Unknown"
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "commit", kind |-> "unknown"]
                 IN  /\ reply \notin msgs
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pCommitClock>>
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc,
                   pWrites, pLockedVars, pReplies, cState, cNextStep,
                   cWaitingStep, cSentTo, cParticipants, cPartInc, cVotedYes,
                   cVbase, cVnew, cReadSnap, cAbortTargets, cAcked, cFaulted,
                   restartCount, hasVotedYes, appliedCommit, lostPostVote,
                   lostUnackedOutcome, lateRefusedAfterOut, orphanResolved>>

\* Finish local commit application: install buffered writes at V_new, release
\* locks at n, drop recorded work replies (open question 3), record Committed,
\* and reply done.
ParticipantFinishCommit(n, t) ==
    /\ pState[n][t] = "Committing"
    /\ LET vnew == pCommitClock[n][t]
           reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                     inc |-> inc[n], for |-> "commit", kind |-> "done"]
       IN  /\ nodeStore' = [u \in Vars |->
                              IF u \in pWrites[n][t] THEN t ELSE nodeStore[u]]
           /\ nodeClock' = [u \in Vars |->
                              IF u \in pWrites[n][t] THEN vnew ELSE nodeClock[u]]
           /\ ReleaseNodeLocks(n, t)
           /\ pState' = [pState EXCEPT ![n][t] = "Committed"]
           /\ pWrites' = [pWrites EXCEPT ![n][t] = {}]
           /\ pLockedVars' = [pLockedVars EXCEPT ![n][t] = {}]
           /\ pReplies' = [pReplies EXCEPT ![n][t] = EmptyMap]
           /\ pCommitClock' = [pCommitClock EXCEPT ![n][t] = Zero]
           /\ appliedCommit' = [appliedCommit EXCEPT ![n][t] = TRUE]
           /\ msgs' = msgs \cup {reply}
    /\ UNCHANGED <<inc, pActiveSteps, cState, cNextStep, cWaitingStep, cSentTo,
                   cParticipants, cPartInc, cVotedYes, cVbase, cVnew, cReadSnap,
                   cAbortTargets, cAcked, cFaulted, restartCount, hasVotedYes,
                   lostPostVote, lostUnackedOutcome, lateRefusedAfterOut,
                   orphanResolved>>

\* Decision table column 3: Reply to Abort at participant n.
\*   ActiveIdle/ActiveExec/Prepared -> stop (if executing), enter Aborting
\*   Aborting            -> wait until discarded (no done sent yet)
\*   Aborted             -> reply done
\*   Unknown             -> record Aborted, reply done (presumed abort)
\*   Committing/Committed -> reply refused (committed)
ParticipantHandleAbort(n, m) ==
    /\ m \in msgs
    /\ m.type = "Abort"
    /\ m.to = n
    /\ LET t == m.txn
           st == pState[n][t]
       IN  \/ /\ st \in {"ActiveIdle", "ActiveExec", "Prepared"}
              /\ pState' = [pState EXCEPT ![n][t] = "Aborting"]
              /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = {}]
              /\ UNCHANGED <<pReplies, msgs>>

           \/ /\ st = "Aborted"
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "abort", kind |-> "done"]
                 IN  /\ reply \notin msgs
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pReplies>>

           \/ /\ st = "Unknown"
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "abort", kind |-> "done"]
                 IN  /\ pState' = [pState EXCEPT ![n][t] = "Aborted"]
                     /\ pReplies' = [pReplies EXCEPT ![n][t] = EmptyMap]
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED pActiveSteps

           \/ /\ st \in {"Committing", "Committed"}
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "abort", kind |-> "refused"]
                 IN  /\ reply \notin msgs
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED <<pState, pActiveSteps, pReplies>>
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc, pWrites,
                   pLockedVars, pCommitClock, cState, cNextStep, cWaitingStep,
                   cSentTo, cParticipants, cPartInc, cVotedYes, cVbase, cVnew,
                   cReadSnap, cAbortTargets, cAcked, cFaulted, restartCount,
                   hasVotedYes, appliedCommit, lostPostVote, lostUnackedOutcome,
                   lateRefusedAfterOut, orphanResolved>>

\* Finish local abort: discard buffered writes, release locks at n, drop
\* recorded work replies (open question 3), record Aborted, and reply done.
ParticipantFinishAbort(n, t) ==
    /\ pState[n][t] = "Aborting"
    /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                     inc |-> inc[n], for |-> "abort", kind |-> "done"]
       IN  /\ ReleaseNodeLocks(n, t)
           /\ pState' = [pState EXCEPT ![n][t] = "Aborted"]
           /\ pActiveSteps' = [pActiveSteps EXCEPT ![n][t] = {}]
           /\ pWrites' = [pWrites EXCEPT ![n][t] = {}]
           /\ pLockedVars' = [pLockedVars EXCEPT ![n][t] = {}]
           /\ pReplies' = [pReplies EXCEPT ![n][t] = EmptyMap]
           /\ msgs' = msgs \cup {reply}
           /\ orphanResolved' =
                (orphanResolved \/
                 (cState[t] \in {"DecidedAbort", "ForgottenAbort"} /\ n \notin cAbortTargets[t]))
    /\ UNCHANGED <<nodeStore, nodeClock, inc, pCommitClock, cState, cNextStep,
                   cWaitingStep, cSentTo, cParticipants, cPartInc, cVotedYes,
                   cVbase, cVnew, cReadSnap, cAbortTargets, cAcked, cFaulted,
                   restartCount, hasVotedYes, appliedCommit, lostPostVote,
                   lostUnackedOutcome, lateRefusedAfterOut>>

\* Participant holding a Prepared or idle Active transaction sends a StatusQuery
\* to the coordinator (same coordinator incarnation in M1). Queries sent before
\* the coordinator decides only receive "pending" (a no-op), so we fire the
\* query once the coordinator has decided (stuttering-equivalent for safety and
\* conditional progress).
ParticipantSendStatusQuery(n, t) ==
    /\ AllowStatusQuery
    /\ pState[n][t] \in {"Prepared", "ActiveIdle"}
    /\ cState[t] \in {"DecidedCommit", "DecidedAbort", "ForgottenAbort"}
    /\ LET q == [type |-> "StatusQuery", txn |-> t, from |-> n, inc |-> inc[n]]
       IN  /\ q \notin msgs
           /\ msgs' = msgs \cup {q}
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc, pState,
                   pActiveSteps, pWrites, pLockedVars, pReplies, pCommitClock,
                   cState, cNextStep, cWaitingStep, cSentTo, cParticipants,
                   cPartInc, cVotedYes, cVbase, cVnew, cReadSnap, cAbortTargets,
                   cAcked, cFaulted, restartCount, hasVotedYes, appliedCommit,
                   lostPostVote, lostUnackedOutcome, lateRefusedAfterOut,
                   orphanResolved>>

\* Participant handles a StatusReply from the coordinator:
\*   - committed(V_new) at Prepared: commit as if Commit(V_new) arrived.
\*   - committed(V_new) at ActiveIdle: NEVER commit (never voted in this inc; e.g.
\*     post-vote restart revived by delayed work); abort bogus state and report refused.
\*   - aborted or unknown (same coordinator incarnation) at Prepared or ActiveIdle:
\*     enter Aborting to release locks and record Aborted.
\*   - pending: keep state.
ParticipantHandleStatusReply(n, m) ==
    /\ m \in msgs
    /\ m.type = "StatusReply"
    /\ m.to = n
    /\ m.inc = inc[n]
    /\ LET t == m.txn
           st == pState[n][t]
       IN  \/ /\ st = "Prepared"
              /\ m.status = "committed"
              /\ pState' = [pState EXCEPT ![n][t] = "Committing"]
              /\ pCommitClock' = [pCommitClock EXCEPT ![n][t] = m.vnew]
              /\ UNCHANGED msgs

           \/ /\ st = "ActiveIdle"
              /\ m.status = "committed"
              /\ LET reply == [type |-> "DecisionReply", txn |-> t, from |-> n,
                               inc |-> inc[n], for |-> "commit", kind |-> "refused"]
                 IN  /\ pState' = [pState EXCEPT ![n][t] = "Aborting"]
                     /\ msgs' = msgs \cup {reply}
                     /\ UNCHANGED pCommitClock

           \/ /\ st \in {"Prepared", "ActiveIdle"}
              /\ m.status \in {"aborted", "unknown"}
              /\ pState' = [pState EXCEPT ![n][t] = "Aborting"]
              /\ UNCHANGED <<pCommitClock, msgs>>
    /\ UNCHANGED <<nodeStore, nodeClock, rLocks, wLock, inc, pActiveSteps,
                   pWrites, pLockedVars, pReplies, cState, cNextStep,
                   cWaitingStep, cSentTo, cParticipants, cPartInc, cVotedYes,
                   cVbase, cVnew, cReadSnap, cAbortTargets, cAcked, cFaulted,
                   restartCount, hasVotedYes, appliedCommit, lostPostVote,
                   lostUnackedOutcome, lateRefusedAfterOut, orphanResolved>>

-----------------------------------------------------------------------------
(* Node restart (no durability): wipes in-flight transaction state, locks, *)
(* recorded work replies, and outcome records, and bumps incarnation.      *)
(* Already-acknowledged committed var values/clocks are kept (loss of      *)
(* already-acknowledged state is explicitly excluded in the plan).         *)

Restart(n) ==
    /\ n \in Restartable
    /\ restartCount < MaxRestarts
    \* Only restart when n holds in-flight or unacknowledged state (loss of
    \* already-acknowledged state is explicitly excluded in the plan).
    /\ \E t \in Txns :
         \/ pState[n][t] \in {"ActiveExec", "ActiveIdle", "Prepared", "Committing", "Aborting"}
         \/ (pState[n][t] = "Committed" /\ n \notin cAcked[t])
    /\ (AllowPostVoteRestart \/
          (\A t \in Txns :
             /\ pState[n][t] \notin {"Prepared", "Committing"}
             /\ ~(pState[n][t] = "Committed" /\ n \notin cAcked[t])))
    /\ inc' = [inc EXCEPT ![n] = inc[n] + 1]
    /\ restartCount' = restartCount + 1
    /\ rLocks' = [u \in Vars |-> IF Owner[u] = n THEN {} ELSE rLocks[u]]
    /\ wLock' = [u \in Vars |-> IF Owner[u] = n THEN NONE ELSE wLock[u]]
    /\ pState' = [pState EXCEPT ![n] = [t \in Txns |-> "Unknown"]]
    /\ pActiveSteps' = [pActiveSteps EXCEPT ![n] = [t \in Txns |-> {}]]
    /\ pWrites' = [pWrites EXCEPT ![n] = [t \in Txns |-> {}]]
    /\ pLockedVars' = [pLockedVars EXCEPT ![n] = [t \in Txns |-> {}]]
    /\ pReplies' = [pReplies EXCEPT ![n] = [t \in Txns |-> EmptyMap]]
    /\ pCommitClock' = [pCommitClock EXCEPT ![n] = [t \in Txns |-> Zero]]
    /\ lostPostVote' = [lostPostVote EXCEPT ![n] =
                          [t \in Txns |-> lostPostVote[n][t]
                                          \/ pState[n][t] \in {"Prepared", "Committing"}]]
    /\ lostUnackedOutcome' = [lostUnackedOutcome EXCEPT ![n] =
                                [t \in Txns |-> lostUnackedOutcome[n][t]
                                                \/ (pState[n][t] = "Committed" /\ n \notin cAcked[t])]]
    /\ UNCHANGED <<nodeStore, nodeClock, cState, cNextStep, cWaitingStep,
                   cSentTo, cParticipants, cPartInc, cVotedYes, cVbase, cVnew,
                   cReadSnap, cAbortTargets, cAcked, cFaulted, msgs,
                   hasVotedYes, appliedCommit, lateRefusedAfterOut, orphanResolved>>

-----------------------------------------------------------------------------
(* Next-state relation and specifications.                                 *)

Next ==
    \/ \E t \in Txns :
         \/ CoordStartTxn(t)
         \/ CoordSendNextStep(t)
         \/ CoordAbortRunning(t)
         \/ CoordFreezeAndPrepare(t)
         \/ CoordDecideCommit(t)
         \/ CoordForgetAbort(t)
         \/ \E m \in msgs :
              \/ CoordHandleWorkReply(t, m)
              \/ CoordHandlePrepareReply(t, m)
              \/ CoordHandleDecisionReply(t, m)
              \/ CoordHandleStatusQuery(t, m)
    \/ \E n \in Nodes :
         \/ Restart(n)
         \/ \E t \in Txns :
              \/ \E i \in 1..Len(Steps[t]) : ParticipantFinishLeafWork(n, t, i)
              \/ ParticipantFinishCommit(n, t)
              \/ ParticipantFinishAbort(n, t)
              \/ ParticipantSendStatusQuery(n, t)
              \/ \E i \in 1..Len(Steps[t]) : \E cm \in msgs :
                   ParticipantFinishParentWork(n, t, i, cm)
         \/ \E m \in msgs :
              \/ ParticipantReceiveWork(n, m)
              \/ ParticipantHandlePrepare(n, m)
              \/ ParticipantHandleCommit(n, m)
              \/ ParticipantHandleAbort(n, m)
              \/ ParticipantHandleStatusReply(n, m)

SafetySpec == InitState /\ [][Next]_vars

\* Conditional progress fairness: once restarts cease (bounded by MaxRestarts),
\* message handlers (including nested work delivery and parent completion so
\* multi-hop unreported chains reach ActiveIdle), local commit/abort completion,
\* decision retries/replies, and status queries eventually run.
DecisionFairness ==
    /\ \A n \in Nodes : \A t \in Txns :
         /\ WF_vars(\E i \in 1..Len(Steps[t]) : ParticipantFinishLeafWork(n, t, i))
         /\ WF_vars(\E i \in 1..Len(Steps[t]) : \E cm \in msgs :
                      ParticipantFinishParentWork(n, t, i, cm))
         /\ WF_vars(ParticipantFinishCommit(n, t))
         /\ WF_vars(ParticipantFinishAbort(n, t))
         /\ WF_vars(ParticipantSendStatusQuery(n, t))
    /\ \A n \in Nodes :
         /\ WF_vars(\E m \in msgs : ParticipantReceiveWork(n, m))
         /\ WF_vars(\E m \in msgs : ParticipantHandleCommit(n, m))
         /\ WF_vars(\E m \in msgs : ParticipantHandleAbort(n, m))
         /\ WF_vars(\E m \in msgs : ParticipantHandleStatusReply(n, m))
    /\ \A t \in Txns :
         /\ WF_vars(\E m \in msgs : CoordHandleDecisionReply(t, m))
         /\ WF_vars(\E m \in msgs : CoordHandleStatusQuery(t, m))

\* Execution fairness (for checking that started transactions eventually decide).
ExecFairness ==
    /\ \A t \in Txns :
         /\ WF_vars(CoordSendNextStep(t))
         /\ WF_vars(CoordFreezeAndPrepare(t))
         /\ WF_vars(CoordDecideCommit(t))
         /\ WF_vars(\E m \in msgs : CoordHandleWorkReply(t, m))
         /\ WF_vars(\E m \in msgs : CoordHandlePrepareReply(t, m))
    /\ \A n \in Nodes :
         /\ WF_vars(\E m \in msgs : ParticipantHandlePrepare(n, m))

ProgressSpec == SafetySpec /\ DecisionFairness
FullProgressSpec == SafetySpec /\ DecisionFairness /\ ExecFairness

-----------------------------------------------------------------------------
(* Refinement mapping to A0 (Semantics.tla) for Defs = {}.                 *)
(*                                                                         *)
(* A transaction's commit point is CoordDecideCommit(t). For each var u,   *)
(* A0's store and clock reflect a decided-commit writer of u immediately,  *)
(* even while Owner[u] has not yet applied it: under strict 2PL (without   *)
(* post-vote restarts), Owner[u] still holds u's write lock, so at most    *)
(* one decided-commit writer of u is unapplied and no other transaction    *)
(* can observe the pre-commit value.                                       *)
(***************************************************************************)

absCommitted == {t \in Txns : cState[t] = "DecidedCommit"}
absStamp == [t \in Txns |-> IF cState[t] = "DecidedCommit" THEN cVnew[t] ELSE Zero]
absBase == [t \in Txns |-> IF cState[t] = "DecidedCommit" THEN cVbase[t] ELSE Zero]
absReadSnap == [t \in Txns |-> IF cState[t] = "DecidedCommit" THEN cReadSnap[t] ELSE <<>>]

UnappliedCommitWriters(u) ==
    {t \in absCommitted :
       u \in TxW[t] /\ pState[Owner[u]][t] \in {"Prepared", "Committing"}}

absStore ==
    [u \in Vars |->
       IF UnappliedCommitWriters(u) # {}
       THEN CHOOSE t \in UnappliedCommitWriters(u) : TRUE
       ELSE nodeStore[u]]

absClock ==
    [u \in Vars |->
       IF UnappliedCommitWriters(u) # {}
       THEN cVnew[CHOOSE t \in UnappliedCommitWriters(u) : TRUE]
       ELSE nodeClock[u]]

A0 == INSTANCE Semantics WITH
          Vars <- Vars,
          Defs <- {},
          Deps <- [f \in {} |-> {}],
          Txns <- Txns,
          TxR <- TxR,
          TxW <- TxW,
          Init <- Init,
          store <- absStore,
          clock <- absClock,
          retained <- [e \in {} |-> <<>>],
          pending <- [e \in {} |-> {}],
          committed <- absCommitted,
          stamp <- absStamp,
          base <- absBase,
          readSnap <- absReadSnap,
          seenAt <- [f \in {} |-> [t \in Txns |-> 0]]

\* Behavioral refinement of A0's safety specification (Init and every step).
RefinesA0 == A0!SafetySpec

\* A0's invariants lifted through the refinement mapping.
A0Atomicity == A0!Atomicity
A0ClocksBounded == A0!ClocksBounded
A0WritesOrdered == A0!WritesOrdered
A0Agrees == A0!Agrees
A0Consistency == A0!Consistency
A0Isolation == A0!Isolation

-----------------------------------------------------------------------------
(* M1 protocol invariants (safety on all behaviors, including post-vote    *)
(* restarts, plus strict refinement-regime invariants).                    *)

PStates == {"Unknown", "ActiveExec", "ActiveIdle", "Prepared",
            "Committing", "Committed", "Aborting", "Aborted"}
CStates == {"Init", "Running", "Preparing", "DecidedCommit",
            "DecidedAbort", "ForgottenAbort"}

TypeOK ==
    /\ DOMAIN nodeStore = Vars
    /\ nodeClock \in [Vars -> Clock]
    /\ \A u \in Vars : rLocks[u] \subseteq Txns /\ wLock[u] \in Txns \cup {NONE}
    /\ \A n \in Nodes : inc[n] \in Nat /\ inc[n] >= 1
    /\ \A n \in Nodes : \A t \in Txns :
         /\ pState[n][t] \in PStates
         /\ pActiveSteps[n][t] \subseteq 1..Len(Steps[t])
         /\ (pState[n][t] = "ActiveExec") <=> (pActiveSteps[n][t] # {})
         /\ pWrites[n][t] \subseteq Vars
         /\ pLockedVars[n][t] \subseteq Vars
         /\ pCommitClock[n][t] \in Clock
    /\ \A t \in Txns :
         /\ cState[t] \in CStates
         /\ cNextStep[t] \in 1..(Len(Steps[t]) + 1)
         /\ cWaitingStep[t] \in 0..Len(Steps[t])
         /\ cSentTo[t] \subseteq Nodes
         /\ cParticipants[t] \subseteq Nodes
         /\ cVotedYes[t] \subseteq cParticipants[t]
         /\ cVbase[t] \in Clock
         /\ cVnew[t] \in Clock
         /\ cAbortTargets[t] \subseteq Nodes
         /\ cAcked[t] \subseteq Nodes
         /\ cFaulted[t] \subseteq Nodes
    /\ restartCount \in 0..MaxRestarts

\* Lock table discipline: exclusive write lock never coexists with another txn's lock,
\* and locks are held only while the transaction is live at that node.
LockExclusivity ==
    \A u \in Vars : wLock[u] # NONE => (rLocks[u] \ {wLock[u]}) = {}

LocksHeldOnlyWhileLive ==
    \A u \in Vars : \A t \in Txns :
        (t \in rLocks[u] \/ wLock[u] = t) =>
            pState[Owner[u]][t] \in {"ActiveExec", "ActiveIdle", "Prepared",
                                     "Committing", "Aborting"}

\* Open question 3: recorded work replies are dropped once an outcome record
\* (Committed or Aborted) is written; the outcome record alone refuses late work.
OutcomeDropsReplyCache ==
    \A n \in Nodes : \A t \in Txns :
        pState[n][t] \in {"Committed", "Aborted"} => pReplies[n][t] = EmptyMap

\* Outcome-record stickiness: once n answers "done" to Abort or Commit in its
\* current incarnation, its outcome record stays in place and delayed work
\* (including Scenario 4b: Abort arriving before WorkReq) can never revive it.
AbortedOutcomeSticky ==
    \A n \in Nodes : \A t \in Txns :
        ([type |-> "DecisionReply", txn |-> t, from |-> n,
          inc |-> inc[n], for |-> "abort", kind |-> "done"] \in msgs)
            => pState[n][t] = "Aborted"

CommittedOutcomeSticky ==
    \A n \in Nodes : \A t \in Txns :
        ([type |-> "DecisionReply", txn |-> t, from |-> n,
          inc |-> inc[n], for |-> "commit", kind |-> "done"] \in msgs)
            => pState[n][t] = "Committed"

\* Decision safety (TCommit-style + 2PC discipline) on ALL behaviors.
CommitRequiresCoordDecision ==
    \A t \in Txns : \A n \in Nodes :
        (pState[n][t] \in {"Committing", "Committed"} \/ appliedCommit[n][t])
            => cState[t] = "DecidedCommit"

CommitRequiresAllVotes ==
    \A t \in Txns :
        cState[t] = "DecidedCommit" =>
            /\ cParticipants[t] # {}
            /\ \A n \in cParticipants[t] : hasVotedYes[n][t]

NoUnvotedCommit ==
    \A t \in Txns : \A n \in Nodes :
        (pState[n][t] \in {"Committing", "Committed"} \/ appliedCommit[n][t])
            => hasVotedYes[n][t]

\* No split decision: no participant in its recorded incarnation (i.e., that
\* did not restart after participating) can abort while another commits.
NoSplitOutcomeWithoutLoss ==
    \A t \in Txns : \A n1, n2 \in Nodes :
        (cPartInc[t][n2] = 0 \/ inc[n2] = cPartInc[t][n2]) =>
            ~(pState[n1][t] \in {"Committing", "Committed"}
              /\ pState[n2][t] \in {"Aborting", "Aborted"})

\* Fault-detection safety on ALL behaviors (plan, "Faults and progress"):
\*   - A participant that lost prepared/committing state is NEVER counted as acked.
\*   - An acked Commit participant actually applied its commit locally.
\*   - No participant is both acked and faulted.
\*   - A fault is only recorded on Commit (never on Abort) and only when the
\*     participant restarted after voting yes before being acknowledged.
NoLostCommitAcked ==
    \A t \in Txns : \A n \in Nodes :
        (cState[t] = "DecidedCommit" /\ lostPostVote[n][t]) => n \notin cAcked[t]

AckImpliesApplied ==
    \A t \in Txns : \A n \in Nodes :
        (cState[t] = "DecidedCommit" /\ n \in cAcked[t]) => appliedCommit[n][t]

FaultAndAckDisjoint ==
    \A t \in Txns : cAcked[t] \cap cFaulted[t] = {}

NoFalseFault ==
    \A t \in Txns : \A n \in Nodes :
        n \in cFaulted[t] =>
            /\ cState[t] = "DecidedCommit"
            /\ (lostPostVote[n][t] \/ lostUnackedOutcome[n][t])

\* Every Prepared participant that owns writes for t has buffered ALL of t's
\* writes on that node (catches dropped earlier steps across A -> B -> A restarts).
NoPartialWritesPrepared ==
    \A t \in Txns : \A n \in Nodes :
        (pState[n][t] \in {"Prepared", "Committing"} /\ n \in cParticipants[t])
            => NodeWrites(n, t) \subseteq pWrites[n][t]

\* Refinement-regime structural invariant (holds when AllowPostVoteRestart = FALSE):
\* at most one unapplied decided-commit writer per var, and no faults occur.
SingleUnappliedWriter ==
    \A u \in Vars : Cardinality(UnappliedCommitWriters(u)) <= 1

NoLostPostVote ==
    \A n \in Nodes : \A t \in Txns : ~lostPostVote[n][t]

-----------------------------------------------------------------------------
(* Conditional progress (temporal properties, checked under fairness).     *)

\* Every decided transaction's known targets eventually end in an
\* acknowledgement or (on Commit after post-vote loss) an observable fault.
DecisionEventuallyResolves ==
    \A t \in Txns :
        /\ (cState[t] = "DecidedCommit")
             ~> (\A p \in cParticipants[t] : p \in cAcked[t] \cup cFaulted[t])
        /\ (cState[t] = "DecidedAbort")
             ~> (\A p \in cAbortTargets[t] : p \in cAcked[t])

\* Once a transaction decides, EVERY node (including unreported Active
\* participants, via StatusQuery) eventually releases all locks for it.
DecidedLocksEventuallyReleased ==
    \A t \in Txns :
        (cState[t] \in {"DecidedCommit", "DecidedAbort"})
            ~> (\A u \in Vars : t \notin rLocks[u] /\ wLock[u] # t)

\* Scenario 5 check (when DropCommitTo # {}): any participant whose direct
\* Commit delivery is suppressed still applies the commit via StatusQuery
\* when there is no post-vote restart.
StatusQueryCommitsDropped ==
    \A t \in Txns : \A p \in DropCommitTo :
        (cState[t] = "DecidedCommit" /\ p \in cParticipants[t])
            ~> appliedCommit[p][t]

\* Execution progress under FullProgressSpec: every started transaction
\* eventually reaches a decision (wait-die prevents lock deadlocks).
StartedTxnsEventuallyDecide ==
    \A t \in Txns :
        (cState[t] = "Running")
            ~> (cState[t] \in {"DecidedCommit", "DecidedAbort", "ForgottenAbort"})

-----------------------------------------------------------------------------
(* Reachability witnesses (expected to be VIOLATED in witness configs,     *)
(* confirming key protocol scenarios are actually reachable).              *)

NoFaultEverReached ==
    \A t \in Txns : cFaulted[t] = {}

NoLateWorkRefusedAfterOutcome ==
    ~lateRefusedAfterOut

NoOrphanResolvedByStatus ==
    ~orphanResolved

=============================================================================
