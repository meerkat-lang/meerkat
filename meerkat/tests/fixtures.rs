//! Runs standalone `.mkt` and `.meerkat` fixtures under `meerkat/tests/` through
//! the compiled `meerkat` CLI in `--local` mode (no listening socket is opened).
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Positive fixtures that exit 0 and print each listed `@test(<name>) passed` line.
///
/// Local-import fixtures resolve peer `.mkt` files from `meerkat/tests/` in a single
/// process. `s1.mkt` and `test7.meerkat` are also covered by `scripts/test_browser.py`
/// and `scripts/test_mkn.py`, respectively; running them here validates them under
/// `cargo test` without requiring Python or Chromium.
const POSITIVE_TEST_FIXTURES: &[(&str, &[&str])] = &[
    ("test_types.mkt", &["type_inference_demo"]),
    ("type_annotations.mkt", &["type_suite"]),
    ("test_lists.mkt", &["list_test"]),
    ("test_two.mkt", &["s2"]),
    ("test_cross_service_txn.mkt", &["s1"]),
    ("net_orch1.mkt", &["node1_a", "node1_b"]),
    ("s1.mkt", &["s1"]),
    ("test7.meerkat", &["test7"]),
    // Contains a placeholder `@test(s1) { assert(true); }`; still checks parse/nameres/load.
    ("client_button.mkt", &["s1"]),
    ("dist_ryow_local_write.mkt", &["loc_write"]),
    ("dist_ryow_nested.mkt", &["nested_cli"]),
    ("dist_ryow_two_remotes.mkt", &["two_rem"]),
    ("poke_s1.mkt", &["poke"]),
    ("test_client.mkt", &["s2"]),
    ("test_distrib.mkt", &["s2"]),
    ("test_import.mkt", &["s2"]),
];

/// Fixtures without `@test` blocks that must pass static checks and instantiation.
///
/// Running with `--local` covers parsing, static checks, and service instantiation
/// (`--check --local` also exits 0 for `test_typecheck_delayed_fwd.mkt`).
const POSITIVE_STATIC_CHECK_FIXTURES: &[&str] =
    &["html_local.mkt", "test_typecheck_delayed_fwd.mkt"];

/// Expected-failure static-check fixtures. Each assertion checks a specific
/// static-check error substring so a parse regression cannot falsely pass.
///
/// See [`EXCLUDED_FIXTURES`] for the fixtures omitted here and why.
const NEGATIVE_STATIC_CHECK_FIXTURES: &[(&str, &str)] = &[
    ("test_cycle.mkt", "dependency cycle detected"),
    (
        "test_nameres_lexical.mkt",
        "illegal eager forward reference or dependency cycle on 'x'",
    ),
    (
        "test_typecheck_hof_delayed_fwd.mkt",
        "illegal eager forward reference or dependency cycle on 'a'",
    ),
];

/// Top-level fixtures this suite does not run, each with the reason: the
/// automated coverage it has elsewhere, the fixtures that import it, manual use,
/// or the issue that tracks its failure.
const EXCLUDED_FIXTURES: &[(&str, &str)] = &[
    ("html_client.mkt", "run by scripts/test_browser.py"),
    (
        "html_local_shadows_import.mkt",
        "run by scripts/test_browser.py",
    ),
    (
        "html_not_html.mkt",
        "run by scripts/test_browser.py; only the browser renderer rejects it",
    ),
    (
        "dist_commit_server.mkt",
        "manual only: scripts/mkn/examples/manifest_dist_commit.json",
    ),
    (
        "ryow_a.mkt",
        "imported by dist_ryow_local_write.mkt and dist_ryow_two_remotes.mkt",
    ),
    ("ryow_b.mkt", "imported by dist_ryow_two_remotes.mkt"),
    ("ryow_c.mkt", "imported by dist_ryow_nested.mkt"),
    ("ryow_mid.mkt", "imported by dist_ryow_nested.mkt"),
    (
        "dist_commit_client.mkt",
        "manual only: scripts/mkn/examples/manifest_dist_commit.json",
    ),
    (
        "net_orch2.mkt",
        "manual only: scripts/mkn/examples/manifest1.json",
    ),
    (
        "net_orch3.mkt",
        "manual only: scripts/mkn/examples/manifest1.json",
    ),
    ("closure_bug.mkt", "fails with `cannot infer type.` (#423)"),
    ("test0.meerkat", "fails with `cannot infer type.` (#423)"),
    (
        "test_func_update.meerkat",
        "fails with `cannot infer type.` (#423)",
    ),
    ("test1.meerkat", "uses the legacy `fn x,y =>` syntax (#423)"),
    (
        "test_cross_action.mkt",
        "fails with a dependency cycle at `s1.action1` (#423)",
    ),
    (
        "test_mutual_services.mkt",
        "fails with `Service 'B' not found` (#423)",
    ),
    (
        "test_update.mkt",
        "passes `--check`, but running it still fails with an eager forward \
         reference on `is_celsius` until E2 of \
         docs/plan/sequential-code-updates-plan.md (#423); \
         updates/weather_station_265.mkt checks the same update",
    ),
    (
        "test_nameres_warnings.mkt",
        "stale prototype for #34 that imports a missing `s2` (#423)",
    ),
];

fn read_pipe<R: Read + Send + 'static>(mut pipe: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        pipe.read_to_end(&mut buf)
            .expect("failed to read child output pipe");
        buf
    })
}

fn run_fixture(name: &str) -> Output {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name);
    let mut child = Command::new(env!("CARGO_BIN_EXE_meerkat"))
        .arg("-f")
        .arg(&path)
        .arg("--local")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn meerkat for {name}: {e}"));

    // Drain stdout and stderr concurrently before waiting so verbose output
    // cannot fill an OS pipe buffer and deadlock `try_wait()`.
    let stdout_handle = read_pipe(child.stdout.take().expect("stdout piped"));
    let stderr_handle = read_pipe(child.stderr.take().expect("stderr piped"));

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait().expect("failed to poll child process") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let stdout =
                    String::from_utf8_lossy(&stdout_handle.join().unwrap_or_default()).into_owned();
                let stderr =
                    String::from_utf8_lossy(&stderr_handle.join().unwrap_or_default()).into_owned();
                panic!(
                    "fixture {name} timed out after {TIMEOUT:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
                );
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };

    let stdout = stdout_handle.join().expect("stdout reader panicked");
    let stderr = stderr_handle.join().expect("stderr reader panicked");
    Output {
        status,
        stdout,
        stderr,
    }
}

#[test]
fn every_top_level_fixture_is_registered_or_excluded() {
    let names = POSITIVE_TEST_FIXTURES
        .iter()
        .map(|&(name, _)| name)
        .chain(POSITIVE_STATIC_CHECK_FIXTURES.iter().copied())
        .chain(NEGATIVE_STATIC_CHECK_FIXTURES.iter().map(|&(name, _)| name))
        .chain(EXCLUDED_FIXTURES.iter().map(|&(name, _)| name));
    let mut listed = BTreeSet::new();
    let mut problems = Vec::new();
    for name in names {
        if !listed.insert(name.to_string()) {
            problems.push(format!("{name} is listed more than once"));
        }
    }

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let on_disk: BTreeSet<String> = std::fs::read_dir(&dir)
        .expect("failed to read meerkat/tests")
        .map(|entry| entry.expect("failed to read a meerkat/tests entry").path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext == "mkt" || ext == "meerkat")
        })
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();

    for name in on_disk.difference(&listed) {
        problems.push(format!(
            "{name} is not listed: add it to one of the fixture lists this suite runs, \
             or to EXCLUDED_FIXTURES with a reason"
        ));
    }
    for name in listed.difference(&on_disk) {
        problems.push(format!(
            "{name} is listed but not in meerkat/tests: remove its entry"
        ));
    }
    for &(name, reason) in EXCLUDED_FIXTURES {
        if reason.trim().is_empty() {
            problems.push(format!("{name} is excluded without a reason"));
        }
    }
    assert!(
        problems.is_empty(),
        "meerkat/tests/fixtures.rs is out of date:\n{}",
        problems.join("\n")
    );
}

#[test]
fn positive_test_fixtures_pass() {
    for &(name, expected_tests) in POSITIVE_TEST_FIXTURES {
        let output = run_fixture(name);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "fixture {name} failed with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        for expected_test in expected_tests {
            let expected_line = format!("@test({expected_test}) passed");
            assert!(
                stdout.lines().any(|line| line == expected_line),
                "fixture {name} did not print {expected_line:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
        }
    }
}

#[test]
fn positive_static_check_fixtures_pass() {
    for &name in POSITIVE_STATIC_CHECK_FIXTURES {
        let output = run_fixture(name);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "fixture {name} failed with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }
}

#[test]
fn negative_static_check_fixtures_fail_with_expected_error() {
    for &(name, expected_error) in NEGATIVE_STATIC_CHECK_FIXTURES {
        let output = run_fixture(name);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "fixture {name} unexpectedly succeeded\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("Static check error:") && stderr.contains(expected_error),
            "fixture {name} failed without expected static check error {expected_error:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}
