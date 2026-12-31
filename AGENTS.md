## Where things live

- `docs/design/`: designs, with their decisions and open questions.
- `docs/plan/`: implementation plans, split into slices that are each a
  reviewable PR. `docs/plan/roadmap.md` states the first paper's claims.
  Mark a slice done only after its Verification steps have run, and note any
  that didn't.
- `docs/internals/`: how the implementation works, such as the static checks
  (`statics.md`) and live updates.
- `docs/meerkat-semantics.pdf`: the draft formal semantics. It is a copy of
  `main.pdf` from the
  [theoretical-foundation](https://github.com/meerkat-lang/theoretical-foundation)
  repository, which is its source; check there for a newer version.

## Running Meerkat programs

`cargo run -p meerkat -- -f file.mkt` runs a program, including its `@test`
blocks. `cargo run -p meerkat -- --check -f file.mkt` runs only the static
checks. Pass the file with `-f`; a bare file argument is a usage error. See
`--help` for server and REPL modes.

## Testing

CI (`.github/workflows/ci.yml`) and the pre-commit hooks cover the same Rust checks: formatting, `cargo clippy` and the wasm32 `cargo check` with `-D warnings`, and `cargo test --workspace`. CI checks formatting with `cargo fmt --all -- --check`; the pre-commit hook runs `cargo fmt --all --` and may rewrite files. CI also runs a `meerkat -- --help` smoke test; see both config files for exact flags.

CI runs the library tests a second time with `MEERKAT_TEST_KEEPALIVE_MS=1`, so
keepalives arrive before the replies. A peer-side test skips them by reading
replies with `receive_reply`. `MEERKAT_TEST_KEEPALIVE_MS=1 cargo test -p
meerkat-lib --lib` runs the same check locally.

CI runs the `typos` spell checker over every file, and the hook over every
staged file, identifiers in code included. Rename a flagged word; for a genuine false positive, add it under
`[default.extend-words]` in a `_typos.toml`.

A full regression run also includes `python3 scripts/test_mkn.py`, the
multi-node network tests. CI runs it after the smoke test; the pre-commit hooks
don't, so run it locally before pushing a change that could affect it. It takes
about a minute; to rerun only some tests, pass substrings of their names, or
full names with `--exact`. Run `cargo build -p meerkat` first: it launches
nodes with `cargo run`, and the hooks build with `--all-features`, so after a
commit the first node can spend its startup time compiling and fail with
"Timeout waiting for node ... to initialize". For the same reason, don't run it
while another build or test run is loading the machine.

The tests use fixed ports, so a node left running from an earlier run, or a
server started by hand, makes a test's server fail with "cannot listen on ...:
Address already in use (is another node still running on this port?)". Find and
stop it with `ps -C meerkat -o pid,args`. Start a server by hand with
`--local`, so it listens on 127.0.0.1 rather than 0.0.0.0, and stop it when
you're done with it.

CI also runs a parallel `Browser` job (`python3 scripts/test_browser.py`) that
builds `meerkat-wasm` with `wasm-pack`, starts a live server on OS-assigned
ports, and verifies initial rendering and reactive WebSocket updates in
headless Chromium via Playwright (#243).

When adding or changing `.mkt` or `.meerkat` fixtures under `meerkat/tests/`,
identify their automated coverage: register standalone fixtures in
`meerkat/tests/fixtures.rs`, or list them in its `EXCLUDED_FIXTURES` with the
other coverage or the reason. `cargo test` fails for a top-level fixture in
neither; for one in a subdirectory, document the coverage in
`meerkat/tests/README.md`, and reviewers should flag it if that is missing.

When writing a Rust test that runs nodes in process, use the `TestNode`
helpers in `meerkat-lib/src/runtime/testing.rs`. Wait for a condition
(`wait_until`, a readiness signal or a barrier), not for a fixed time, and
bound each wait with `tokio::time::timeout` so a hang fails the test instead
of stalling it. `scripts/test_mkn.py` runs nodes as processes instead, and its
`run_cmd` bounds each one with a subprocess timeout.

## Rust Toolchain

`rust-toolchain.toml` pins the Rust version for local builds, the pre-commit
hooks and CI. Renovate opens version-bump PRs through its `rust-toolchain`
manager. Keep compiler upgrades in their own PRs, run the full regression run
above, and fix any new warnings in that PR. When you upgrade, also check
whether the `#[expect(...)]` workarounds still apply: an unfulfilled expectation
fails CI's warnings-as-errors checks, so remove an obsolete workaround rather
than switching it to `allow`.

## Known Flaky Tests

Before investigating an intermittent failure, check
`gh issue list --label flaky`. Open ones are listed here, and removed when
their issue closes.

(None currently.)

## Design

Before changing semantics or a distributed protocol, read its design and plan;
they describe intended behavior, which the code may not implement yet.

For transactions, commit, replication and other distributed mechanisms, start
from the standard design in the literature (for example two-phase commit with
presumed abort) and name it. Depart from it only with a stated reason, and cite
the system or paper a variant comes from.

## Issues, reviews and AI-written text

Before filing an issue, search open PRs as well as issues. When a PR fixes part
of an umbrella issue, name the item it resolves.

When drafting a PR review for a maintainer to edit and post, end it with this
line:

Disclosure: AI helped draft this review; I checked, directed, and edited it.

When an agent posts a comment, reply, issue or PR description on GitHub
itself, end it with a line naming the tool, for example "(Comment written by
Claude Code.)".

CodeRabbit sometimes puts findings in the body of its review ("outside diff
range" comments and nitpicks), not only in review threads. Read the body as
well as the threads.
