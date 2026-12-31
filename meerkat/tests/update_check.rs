//! `meerkat --check` on the update examples in `tests/updates/` (E1 of
//! `docs/plan/sequential-code-updates-plan.md`). Each example's first line
//! states the expected result; `tests/updates/README.md` describes the form.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Checking evaluates nothing, so it finishes quickly; an example whose
/// check ran a nonterminating initializer would hit this limit instead
const LIMIT: Duration = Duration::from_secs(60);

/// What `--check` reports for an example
enum Expected {
    Ok,
    /// The check fails with an error containing this text
    Error(String),
}

fn expected(file: &Path) -> Expected {
    let source = std::fs::read_to_string(file).expect("readable example");
    let header = source
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("// check: "))
        .unwrap_or_else(|| panic!("{} must start with `// check: `", file.display()));
    match header.strip_prefix("error: ") {
        Some(text) => Expected::Error(text.to_string()),
        None if header == "ok" => Expected::Ok,
        None => panic!("{}: unknown expectation `{header}`", file.display()),
    }
}

fn read_pipe<R: Read + Send + 'static>(mut pipe: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        pipe.read_to_end(&mut buf).expect("readable output");
        buf
    })
}

/// Run `meerkat --check -f file`: whether it succeeded, and its output
fn check(file: &Path) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_meerkat"))
        .args(["--check", "-f"])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("meerkat starts");
    // Read the output while waiting, so that a full pipe can't block the child
    let stdout = read_pipe(child.stdout.take().expect("stdout piped"));
    let stderr = read_pipe(child.stderr.take().expect("stderr piped"));
    let deadline = Instant::now() + LIMIT;
    let status = loop {
        match child.try_wait().expect("waits") {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "--check on {} didn't finish within {LIMIT:?}; did it evaluate an initializer?",
                    file.display()
                );
            }
            None => thread::sleep(Duration::from_millis(20)),
        }
    };
    let text = String::from_utf8_lossy(&stdout.join().expect("stdout read")).to_string()
        + &String::from_utf8_lossy(&stderr.join().expect("stderr read"));
    (status.success(), text)
}

#[test]
fn check_mode_gives_each_update_example_its_expected_result() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/updates");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("tests/updates exists")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "mkt"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no examples in {}", dir.display());

    let mut failures = Vec::new();
    for file in &files {
        let name = file.file_name().unwrap().to_string_lossy();
        let (passed, output) = check(file);
        match expected(file) {
            Expected::Ok if !passed => failures.push(format!(
                "{name}: expected the check to pass, got:\n{output}"
            )),
            Expected::Error(text) if passed => failures.push(format!(
                "{name}: expected an error containing `{text}`, but it passed"
            )),
            Expected::Error(text) if !output.contains(&text) => failures.push(format!(
                "{name}: expected an error containing `{text}`, got:\n{output}"
            )),
            _ => {}
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
