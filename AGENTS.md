## Agentic Workflows

After modifying any `.md` workflow file under `.github/workflows/`, always
recompile and commit the generated workflow files with the source change:

```bash
gh aw compile
apm compile
```

For Goal issues, keep the completion contract evidence-based. A goal is complete
only when the issue's stated verification evidence supports it.

## Testing

CI (`.github/workflows/ci.yml`) and the pre-commit hooks cover the same Rust checks: formatting, `cargo clippy` with `-D warnings`, the wasm32 `cargo check`, and `cargo test --workspace`. CI checks formatting with `cargo fmt --all -- --check`; the pre-commit hook runs `cargo fmt --all --` and may rewrite files. CI also runs a `meerkat -- --help` smoke test; see both config files for exact flags.

A full regression run also includes `python3 scripts/test_mkn.py`, the
multi-node network tests. CI runs it after the smoke test; the pre-commit hooks
don't, so run it locally before pushing a change that could affect it. It takes
about a minute. Run `cargo build -p meerkat` first: it launches nodes with
`cargo run`, and the hooks build with `--all-features`, so after a commit the
first node can spend its startup time compiling and fail with "Timeout waiting
for node ... to initialize".

The tests use fixed ports, so a node left running from an earlier run, or a
server started by hand, makes a test's server fail with "cannot listen on ...:
Address already in use (is another node still running on this port?)". Find and
stop it with `ps -C meerkat -o pid,args`. Stop any server you start by hand
when you're done with it.

CI also runs a parallel `Browser` job (`python3 scripts/test_browser.py`) that
builds `meerkat-wasm` with `wasm-pack`, starts a live server on OS-assigned
ports, and verifies initial rendering and reactive WebSocket updates in
headless Chromium via Playwright (#243).

When adding or changing `.mkt` or `.meerkat` fixtures under `meerkat/tests/`,
identify their automated coverage: register standalone fixtures in
`meerkat/tests/fixtures.rs`, and document other coverage or explicit exclusions
in `meerkat/tests/README.md`. Reviewers should flag new fixtures that lack
either automated coverage or a documented exclusion.

## Rust Toolchain

`rust-toolchain.toml` pins the Rust version for local builds, the pre-commit
hooks and CI. Renovate opens version-bump PRs through its `rust-toolchain`
manager. Keep compiler upgrades in their own PRs, run the full regression run
above, and fix any new warnings in that PR. When you upgrade, also check
whether the `#[expect(...)]` workarounds still apply: an unfulfilled expectation
fails CI's warnings-as-errors checks, so remove an obsolete workaround rather
than switching it to `allow`.

## Known Flaky Tests

These fail intermittently for reasons unrelated to most changes. If one fails,
check its issue before investigating. When the issue closes, remove its line
here.

(None currently.)

List all known flaky tests with `gh issue list --label flaky`.

## Drafting Reviews

When drafting a PR review for a maintainer to edit and post, end it with this
line:

Disclosure: AI helped draft this review; I checked, directed, and edited it.
