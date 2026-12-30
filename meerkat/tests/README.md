# Example fixtures

Run the table example from the repository root:

    cargo run -p meerkat -- --local -f meerkat/tests/test7.meerkat

Expected: `@test(test7) passed`. The example adds rows with `insert`, filters
and projects them with `map`, and checks the sum and product with `fold`.
The MKN integration suite also runs it.
# Distributed transaction tests (issue #44)

These exercise transactions that compose actions across services, including
across separate network nodes. A transaction starting in one service can run
an action defined in another service atomically; commit and abort coordinate
across all participating nodes.

**Transaction boundaries in `@test` and the REPL.** Each top-level action
statement commits in its own transaction. A `for` loop runs all iterations and
nested `do` actions in that transaction. A failing assertion in the loop
discards its buffered writes. Earlier top-level statements stay committed.
Within the loop, reads of a written variable see its buffered value, and so
does a `def` computed from it: inside a transaction a def is computed on read
from the transaction's view, while a `watch` shows the value propagated after
commit. A def on another node that reads back into the node running the
transaction fails at once with an error naming the transaction, until
suspendable execution (#213) can serve the read.

Each `@test` block and each REPL session keeps its own vector clock. A later
write carries the versions observed or written by earlier successful statements
in that session. For example, in `let t = s.d; x = t + 1;`, the write to `x`
carries the history of the read of `s.d`. An `@test` entered at the REPL starts
a fresh block, and background `watch` evaluations leave the session clock alone.

## Local (single process)

test_cross_service_txn.mkt runs two services in one process where an action in
s1 composes s2's action:

    cargo run -- -f meerkat/tests/test_cross_service_txn.mkt

Expected: @test(s1) passed.

## Cross-node (two nodes)

Run the two-node manifest from the repository root:

    cargo build -p meerkat
    python3 scripts/mkn.py scripts/tests/integration/examples/distributed_two.json

MKN starts the `s2` server and passes its service URL to the `s1` client.
`s1` increments its local value and calls `s2.bump` in the same transaction.
Expected: `@test(s1) passed` after checking both the local value (`x == 1`)
and the committed remote value (`s2.w_val == 15`).

## Transitive (three nodes)

Run the three-node manifest after building `meerkat`:

    python3 scripts/mkn.py scripts/tests/integration/examples/distributed_three.json

MKN starts `s3`, then `s2` with an import of `s3`, and finally the `s1`
client. Expected: `@test(s1) passed` after checking `x == 1`,
`s2.w_val == 15`, and `s3.z_val == 107`.

The fixture directories keep each server file named after the service it
exports. A remote `import s2` requests `s2.mkt`, so the two variants of `s2`
live in separate directories. The MKN integration suite runs both manifests.

## Derived values across nodes

These check that once an action commits, the `def`s derived from what it wrote
reflect it, including when the write happened on another node. Each runs
standalone as a single process (imports resolve from disk) and distributed
against real servers; the assertions are the same either way.

Their assertions sit at the `@test` level, so each runs after the preceding
`do` has committed (see "Transaction boundaries" above). They therefore test
propagation after commit, not read-your-own-writes inside one transaction,
which is what `txn_reactivity_test` (see Unit tests below) specifies.

Two remote services, so that a def over both reflects an action on each, the
second without losing the first:

    cargo run -- -f meerkat/tests/ryow_a.mkt -s -p 9200 --local
    cargo run -- -f meerkat/tests/ryow_b.mkt -s -p 9300 --local
    cargo run -- -f meerkat/tests/dist_ryow_two_remotes.mkt -i <ryow_a URL> -i <ryow_b URL> --local

Expected: @test(two_rem) passed.

A remote action and then a local write, both reflected in a def over the two:

    cargo run -- -f meerkat/tests/ryow_a.mkt -s -p 9200 --local
    cargo run -- -f meerkat/tests/dist_ryow_local_write.mkt -i <ryow_a URL> --local

Expected: @test(loc_write) passed.

A nested action, so that a write made on a node this client never contacted
directly reaches a local def derived from it (client -> ryow_mid -> ryow_c):

    cargo run -- -f meerkat/tests/ryow_c.mkt -s -p 9400 --local
    cargo run -- -f meerkat/tests/ryow_mid.mkt -s -p 9500 --local -i <ryow_c URL>
    cargo run -- -f meerkat/tests/dist_ryow_nested.mkt -i <ryow_mid URL> -i <ryow_c URL>

Expected: @test(nested_cli) passed.

The single-process forms need no server:

    cargo run -- -f meerkat/tests/dist_ryow_two_remotes.mkt
    cargo run -- -f meerkat/tests/dist_ryow_local_write.mkt
    cargo run -- -f meerkat/tests/dist_ryow_nested.mkt

## Unit tests

The transaction logic also has Rust unit tests (cross-service composition,
read-then-write lock upgrade, nested do, and no partial writes on failure
*within a single transaction* -- note that an `@test` block is not one, so a
`do` that already committed survives a later failure in the block):

    cargo test --lib

Read-your-own-writes inside a transaction (a def read after a write it depends
on sees the new value, `var`s stay non-reactive, a failed recompute aborts the
transaction) is specified by its own suite (tasks/12-compute-on-read.md):

    cargo test --test txn_reactivity_test

Commit ordering for a node in the middle of a chain -- it must commit the nodes
it composed onto before recomputing its own derived members from them -- is
covered by a test that stands in for the node below with a bare network peer,
so the ordering is observable rather than timing-dependent:

    cargo test --test participant_commit_order_test

What happens when that commit does not get through -- a participant refusing it
or never answering -- uses the same stand-in peer, so the outcome is chosen by
the test. The originator must report the failure rather than let the CLI print
`@test(...) passed` for a transaction only part of which committed:

    cargo test --test commit_failure_test

Wait-die's "wait" half at the node that started the transaction: a participant
parks a contended request in the server's wait queue, but an originator has no
queue to park in, so it waits by running the transaction again:

    cargo test --test originator_wait_test

## Standalone fixture tests

Run the standalone `.mkt` and `.meerkat` fixture suite with:

    cargo test -p meerkat --test fixtures

`meerkat/tests/fixtures.rs` invokes the `meerkat` CLI with `-f <path> --local`
(which does not open a network socket) and covers the top-level fixtures below:

- **Positive `@test` fixtures (16)**: `test_types.mkt`, `type_annotations.mkt`,
  `test_lists.mkt`, `test_two.mkt`, `test_cross_service_txn.mkt`,
  `net_orch1.mkt` (asserts both `@test(node1_a) passed` and
  `@test(node1_b) passed`), `s1.mkt` (also used by `scripts/test_browser.py`),
  `test7.meerkat` (also run by `scripts/test_mkn.py`), `client_button.mkt`
  (placeholder `@test(s1) { assert(true); }`; also used by
  `scripts/test_browser.py`), `dist_ryow_local_write.mkt`,
  `dist_ryow_nested.mkt`, `dist_ryow_two_remotes.mkt`, `poke_s1.mkt` (also used
  by `scripts/test_browser.py`), `test_client.mkt`, `test_distrib.mkt`, and
  `test_import.mkt`.
- **Positive static-check fixtures (2)**: `html_local.mkt` (no `@test`
  block; not exercised by `scripts/test_browser.py` or `scripts/test_mkn.py`,
  so `--local` covers parsing, static checks, and loading) and
  `test_typecheck_delayed_fwd.mkt` (no `@test` block; exits `0` under
  `--local` and `--check --local`).
- **Expected-failure static-check fixtures (3)**: `test_cycle.mkt`
  (`dependency cycle detected`), `test_nameres_lexical.mkt` (`illegal eager
  forward reference or dependency cycle on 'x'`), and
  `test_typecheck_hof_delayed_fwd.mkt` (`illegal eager forward reference or
  dependency cycle on 'a'`).

The remaining top-level files are intentionally excluded from `fixtures.rs`:

- **Browser / server helper fixtures without `@test` (8)**: `html_client.mkt`,
  `html_local_shadows_import.mkt`, and `html_not_html.mkt` (exits `0` in CLI
  `--local` mode and is rejected only by the browser renderer) are exercised by
  `scripts/test_browser.py`; `dist_commit_server.mkt`, `ryow_a.mkt`,
  `ryow_b.mkt`, `ryow_c.mkt`, and `ryow_mid.mkt` are peer helper files
  imported by distributed fixtures.
- **Multi-node / remote-import fixtures lacking local peer filenames (3)**:
  `dist_commit_client.mkt` (imports `na`), `net_orch2.mkt` (imports `node1_a`),
  and `net_orch3.mkt` (imports `node2`).
- **Legacy / stale fixtures (8)**: `closure_bug.mkt`, `test0.meerkat`, and
  `test_func_update.meerkat` (`cannot infer type.`), `test1.meerkat` (legacy
  `fn x,y =>` syntax), `test_cross_action.mkt` (`dependency cycle detected` at
  `s1.action1`), `test_mutual_services.mkt` (`Service 'B' not found`),
  `test_update.mkt` (eager forward reference error on `is_celsius`; referenced
  as planned work in `docs/plan/sequential-code-updates-plan.md`), and
  `test_nameres_warnings.mkt` (stale Issue `#34` prototype importing nonexistent
  `s2`).
