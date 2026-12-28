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
(* writes y; tb reads y and writes x. If either read a stale snapshot,    *)
(* the two would form a conflict cycle. The def d makes both reads go     *)
(* through the snapshot of a def as well as of a var.                     *)
(***************************************************************************)
SkewDefs == {"d"}
SkewDeps == [f \in SkewDefs |-> {"x", "y"}]
SkewTxns == {"ta", "tb"}
SkewTxR == [t \in SkewTxns |-> IF t = "ta" THEN {"x"} ELSE {"d"}]
SkewTxW == [t \in SkewTxns |-> IF t = "ta" THEN {"y"} ELSE {"x"}]
=============================================================================
