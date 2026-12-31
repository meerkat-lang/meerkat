# First paper goals

 - Theory: semantics pinned down along with key theorems.  Scope includes scalar vars, defs, actions, and code updates, but not tables.  See current draft in docs/meerkat-semantics.pdf
   - Ideally formalize in Lean and extend to the full semantics of the language
   - Key theorems include type soundness, atomicity for transactions and code updates, and glitch freedom for data propagation
 - Implementation: consistent with the theory, no bugs that affect major consistency / semantic claims, robust enough to support the application case studies and performance evaluation.
   - Implementation may extend the theory in various ways, such as tables
   - For distributed data transactions with fixed code (milestone 1 of the [distributed transactions plan](distributed-transactions-plan.md)), atomicity, isolation, consistency and glitch freedom are claimed for executions in which no participant loses its state after voting (a restart, or a browser originator vanishing with local writes), as M1's refinement is checked ("Faults and progress"). For such a loss, the claim is that it is never reported as a successful delivery. Code updates have their own claims and evidence (milestones 2 and 3)
   - Safety is enforced
   - Progress, under appropriate assumptions
 - Performance evaluation: answer research questions about the implementation.  These might include:
   - Is our implementation reasonably efficient compared to related applications?  DREAM is a possible comparison point.
   - What is the cost imposed by our consistency rules for (A) transactional updates and (B) glitch-free propagation?
   - Will probably focus only on scalar variables which is what is present in the theory; implementation optimization on tables is future work.
 - Application case studies: implement a suite of several small but realistic applications in Meerkat.  Example: a small todo application, like the one in the Angular tutorial.  Requires extensions and bug fixes in the UI and tables plus associated operations.

# Usable language goals
 - To really be usable for applications, we also need durability, which should complete ACID for transaction data and code updates. We probably want to think about what state needs to be durable; leaving some as ephemeral may allow some significant optimizations.

# Distributed virtual machines
 - the next big research push.  the goal is a security model and a way for meerkat clusters operated as part of different organizations to interoperate.

# Later priorities
 - disconnected operation and support for upgrades over time. could benefit from DVM infrastructure.
