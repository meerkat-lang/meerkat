---------------------------- MODULE MCSemantics ----------------------------
(***************************************************************************)
(* A small instance of A0 for TLC. Two vars, three defs, four             *)
(* transactions:                                                           *)
(*   d1 and d2 both read x and y, so they can observe t1 and t2 in        *)
(*   opposite orders;                                                      *)
(*   d3 reads d1 and x, a diamond on x that exercises the glitch check;   *)
(*   t3 reads d3 and writes both vars, exercising the simultaneous bump;  *)
(*   t4 reads d2 but writes only y, so its read of x must come from the   *)
(*   snapshot, not from a lagging clock at d2.                             *)
(***************************************************************************)
EXTENDS Semantics

MCVars == {"x", "y"}
MCDefs == {"d1", "d2", "d3"}
MCDeps == [f \in MCDefs |->
             CASE f = "d1" -> {"x", "y"}
               [] f = "d2" -> {"x", "y"}
               [] f = "d3" -> {"d1", "x"}]
MCTxns == {"t1", "t2", "t3", "t4"}
MCTxR == [t \in MCTxns |->
            CASE t = "t1" -> {}
              [] t = "t2" -> {}
              [] t = "t3" -> {"d3"}
              [] t = "t4" -> {"d2"}]
MCTxW == [t \in MCTxns |->
            CASE t = "t1" -> {"x"}
              [] t = "t2" -> {"y"}
              [] t = "t3" -> {"x", "y"}
              [] t = "t4" -> {"y"}]
MCInit == "init"

(***************************************************************************)
(* A second instance, for isolation: the write-skew pair. ta reads x and  *)
(* writes y; tb reads d, so both x and y, and writes x. If either read a  *)
(* stale snapshot, the two would form a conflict cycle. The def d makes   *)
(* tb's reads go through the snapshot of a def as well as of a var.       *)
(***************************************************************************)
SkewDefs == {"d"}
SkewDeps == [f \in SkewDefs |-> {"x", "y"}]
SkewTxns == {"ta", "tb"}
SkewTxR == [t \in SkewTxns |-> IF t = "ta" THEN {"x"} ELSE {"d"}]
SkewTxW == [t \in SkewTxns |-> IF t = "ta" THEN {"y"} ELSE {"x"}]

(***************************************************************************)
(* A third instance, for isolation: a cycle of three transactions. Each   *)
(* reads, through a def, the var the previous one writes: ta reads x and  *)
(* writes y, tb reads y and writes z, tc reads z and writes x. Stale      *)
(* snapshots would close the cycle ta -> tc -> tb -> ta, which no         *)
(* reciprocal pair shows.                                                  *)
(***************************************************************************)
CycleVars == {"x", "y", "z"}
CycleDefs == {"dx", "dy", "dz"}
CycleDeps == [f \in CycleDefs |->
                CASE f = "dx" -> {"x"}
                  [] f = "dy" -> {"y"}
                  [] f = "dz" -> {"z"}]
CycleTxns == {"ta", "tb", "tc"}
CycleTxR == [t \in CycleTxns |->
               CASE t = "ta" -> {"dx"}
                 [] t = "tb" -> {"dy"}
                 [] t = "tc" -> {"dz"}]
CycleTxW == [t \in CycleTxns |->
               CASE t = "ta" -> {"y"}
                 [] t = "tb" -> {"z"}
                 [] t = "tc" -> {"x"}]

(***************************************************************************)
(* A fourth instance with sparse dependencies: each def's sources leave   *)
(* out some vars, and j joins dx and dy, which share no source. tc reads  *)
(* j, so its snapshot clock combines two disjoint source sets.            *)
(***************************************************************************)
SparseDefs == {"dx", "dy", "j"}
SparseDeps == [f \in SparseDefs |->
                 CASE f = "dx" -> {"x"}
                   [] f = "dy" -> {"y"}
                   [] f = "j" -> {"dx", "dy"}]
SparseTxR == [t \in CycleTxns |->
                CASE t = "ta" -> {} [] t = "tb" -> {"z"} [] t = "tc" -> {"j"}]
SparseTxW == [t \in CycleTxns |->
                CASE t = "ta" -> {"z"}
                  [] t = "tb" -> {"x"}
                  [] t = "tc" -> {"y"}]
=============================================================================
