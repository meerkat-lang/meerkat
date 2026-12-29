----------------------------- MODULE MCProtocol -----------------------------
(***************************************************************************)
(* Bounded instances of M1 (Protocol.tla) for TLC.                         *)
(*                                                                         *)
(* Configurations match the plan's separation of concerns                  *)
(* (docs/plan/distributed-transactions-plan.md, "Configurations and        *)
(* manifest"):                                                             *)
(*   1. Refinement (AllowPostVoteRestart = FALSE): 3 nodes, 2 vars, 2      *)
(*      conflicting transactions (one multi-node writer, one               *)
(*      read-only+writer), 1 pre-vote restart (MCProtocolRefine.cfg).      *)
(*   2. All-behaviors fault safety (AllowPostVoteRestart = TRUE): A->B->A  *)
(*      callback topology with post-vote restarts, spontaneous aborts, and *)
(*      status queries; checks decision safety and fault detection across  *)
(*      all behaviors (MCProtocolFaults.cfg).                              *)
(*   3. Callback restart (scenario 3, A -> B -> restart A -> A): 1 txn     *)
(*      visiting n1 twice around n2, writing x1 on visit 1 and x2 on       *)
(*      visit 3, with pre-vote restarts (MCProtocolCallback.cfg).          *)
(*   4. Unreported orphans (scenario 4): nested sub-call B -> C            *)
(*      (MCProtocolOrphan.cfg) and depth-2 chain n1 -> n2 -> n3            *)
(*      (MCProtocolOrphanChain.cfg) where unreported participants clean up *)
(*      via StatusQuery.                                                   *)
(*   5. Isolation cycle (3 txns, 3 vars, 3 participant nodes): ta, tb, tc  *)
(*      forming a potential 3-transaction conflict cycle                   *)
(*      (MCProtocolCycle.cfg).                                             *)
(*   6. Conditional progress: post-vote decision resolution and lock       *)
(*      release (MCProtocolProgress.cfg), status-query-only commit         *)
(*      recovery (scenario 5, MCProtocolStatusCommit.cfg), opposite-order  *)
(*      wait-die deadlock prevention (MCProtocolWaitDie.cfg), and          *)
(*      re-entrant nested callback n1 -> n2 -> n1                          *)
(*      (MCProtocolNestedCallback.cfg).                                    *)
(***************************************************************************)
EXTENDS Protocol

MCInit == "init"
EmptySet == {}
DropN2 == {"n2"}

\* --- Topology 1: 3 nodes (n0 coordinator, n1 owns x, n2 owns y) ---
Nodes3 == {"n0", "n1", "n2"}
RestartP2 == {"n1", "n2"}
Vars2 == {"x", "y"}
Owner2 == [u \in Vars2 |-> IF u = "x" THEN "n1" ELSE "n2"]

\* Two transactions:
\*   t1 (older): writes x on n1, then writes y on n2.
\*   t2 (younger): reads x on n1 (read-only participant!), then writes y on n2.
Txns2 == {"t1", "t2"}
Coord2 == [t \in Txns2 |-> "n0"]
Rank2 == [t \in Txns2 |-> IF t = "t1" THEN 1 ELSE 2]
Steps2 ==
    [t \in Txns2 |->
       CASE t = "t1" ->
              << [node |-> "n1", reads |-> {},    writes |-> {"x"}, parent |-> 0],
                 [node |-> "n2", reads |-> {},    writes |-> {"y"}, parent |-> 0] >>
         [] t = "t2" ->
              << [node |-> "n1", reads |-> {"x"}, writes |-> {},    parent |-> 0],
                 [node |-> "n2", reads |-> {},    writes |-> {"y"}, parent |-> 0] >>]

\* Two transactions in opposite lock-acquisition order (can form a 2-lock cycle):
\*   t1 (older): writes x on n1, then writes y on n2.
\*   t2 (younger): writes y on n2, then reads x on n1.
\* Without wait-die, t1 holding x and t2 holding y would deadlock.
StepsWaitDie ==
    [t \in Txns2 |->
       CASE t = "t1" ->
              << [node |-> "n1", reads |-> {},    writes |-> {"x"}, parent |-> 0],
                 [node |-> "n2", reads |-> {},    writes |-> {"y"}, parent |-> 0] >>
         [] t = "t2" ->
              << [node |-> "n2", reads |-> {},    writes |-> {"y"}, parent |-> 0],
                 [node |-> "n1", reads |-> {"x"}, writes |-> {},    parent |-> 0] >>]

\* Single multi-node transaction (fast instance for post-vote fault & progress checks):
\*   t1: reads nothing, writes x on n1 and y on n2.
Txns1 == {"t1"}
Coord1 == [t \in Txns1 |-> "n0"]
Rank1 == [t \in Txns1 |-> 1]
Steps1 ==
    [t \in Txns1 |->
       << [node |-> "n1", reads |-> {}, writes |-> {"x"}, parent |-> 0],
          [node |-> "n2", reads |-> {}, writes |-> {"y"}, parent |-> 0] >>]

\* --- Topology 2: Callback A -> B -> A (Scenario 3) ---
\* n1 owns x1 and x2; n2 owns y.
\* t1 visits n1 (writes x1), then n2 (writes y), then n1 again (writes x2).
\* If n1 restarts between step 1 and step 3, incarnation mismatch must abort t1
\* so x2 is never committed without x1.
VarsCB == {"x1", "x2", "y"}
OwnerCB == [u \in VarsCB |-> IF u = "y" THEN "n2" ELSE "n1"]
StepsCB ==
    [t \in Txns1 |->
       << [node |-> "n1", reads |-> {}, writes |-> {"x1"}, parent |-> 0],
          [node |-> "n2", reads |-> {}, writes |-> {"y"},  parent |-> 0],
          [node |-> "n1", reads |-> {}, writes |-> {"x2"}, parent |-> 0] >>]

\* Re-entrant nested callback A -> B -> A (n1 -> n2 -> n1 while n1 is ActiveExec):
StepsNestedCB ==
    [t \in Txns1 |->
       << [node |-> "n1", reads |-> {}, writes |-> {"x1"}, parent |-> 0],
          [node |-> "n2", reads |-> {}, writes |-> {"y"},  parent |-> 1],
          [node |-> "n1", reads |-> {}, writes |-> {"x2"}, parent |-> 2] >>]

\* --- Topology 3: Nested call B -> C (Scenario 4: unreported Active orphan) ---
\* t1 calls n1 (step 1, writes x), which delegates nested step 2 to n2 (writes y).
\* If Coord aborts t1 before n1's reply arrives, n2 is never in cAbortTargets[t1]
\* and cleans up only via StatusQuery.
StepsOrphan1 ==
    [t \in Txns1 |->
       << [node |-> "n1", reads |-> {}, writes |-> {"x"}, parent |-> 0],
          [node |-> "n2", reads |-> {}, writes |-> {"y"}, parent |-> 1] >>]

\* Depth-2 nested chain n1 -> n2 -> n3: if coordinator aborts before n1 replies,
\* both n2 (initially ActiveExec waiting on n3) and n3 are unreported and must
\* complete their nested call and clean up via StatusQuery under ProgressSpec.
StepsOrphanChain ==
    [t \in Txns1 |->
       << [node |-> "n1", reads |-> {}, writes |-> {"x"}, parent |-> 0],
          [node |-> "n2", reads |-> {}, writes |-> {"y"}, parent |-> 1],
          [node |-> "n3", reads |-> {}, writes |-> {"z"}, parent |-> 2] >>]

\* --- Topology 4: 3-transaction isolation cycle (matches A0's MCCycle) ---
\* 4 nodes: n0 coordinator; n1 owns x, n2 owns y, n3 owns z.
\* ta reads x (n1), writes y (n2);
\* tb reads y (n2), writes z (n3);
\* tc reads z (n3), writes x (n1).
Nodes4 == {"n0", "n1", "n2", "n3"}
RestartP3 == {"n1", "n2", "n3"}
Vars3 == {"x", "y", "z"}
Owner3 == [u \in Vars3 |->
             CASE u = "x" -> "n1"
               [] u = "y" -> "n2"
               [] u = "z" -> "n3"]
Txns3 == {"ta", "tb", "tc"}
Coord3 == [t \in Txns3 |-> "n0"]
Rank3 == [t \in Txns3 |->
            CASE t = "ta" -> 1
              [] t = "tb" -> 2
              [] t = "tc" -> 3]
Steps3 ==
    [t \in Txns3 |->
       CASE t = "ta" ->
              << [node |-> "n1", reads |-> {"x"}, writes |-> {},    parent |-> 0],
                 [node |-> "n2", reads |-> {},    writes |-> {"y"}, parent |-> 0] >>
         [] t = "tb" ->
              << [node |-> "n2", reads |-> {"y"}, writes |-> {},    parent |-> 0],
                 [node |-> "n3", reads |-> {},    writes |-> {"z"}, parent |-> 0] >>
         [] t = "tc" ->
              << [node |-> "n3", reads |-> {"z"}, writes |-> {},    parent |-> 0],
                 [node |-> "n1", reads |-> {},    writes |-> {"x"}, parent |-> 0] >>]
=============================================================================
