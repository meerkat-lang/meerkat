//! CLI regressions for piped input, EOF, and slice E's overlap with #211/#283.
use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn run(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_meerkat"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("frontend hung: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn piped_burst_is_drained_before_eof_exits() {
    let input = (0..100).map(|n| format!("{n};")).collect::<String>() + "\n";
    let output = run(&[], input.as_bytes());
    assert!(output.status.success(), "{output:?}");
    let expected = (0..100).map(|n| format!("{n}\n")).collect::<String>();
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

#[test]
fn invalid_input_exits_with_failure() {
    let output = run(&[], b"\xff\n");
    assert!(
        !output.status.success(),
        "read error was reported as success: {output:?}"
    );
    assert!(!output.stderr.is_empty());
}

#[test]
fn watch_includes_startup_updates_and_local_recomputations_at_eof() {
    let path = std::env::temp_dir().join(format!("meerkat-watch-{}.mkt", std::process::id()));
    std::fs::write(&path, "service s { var x = 1; pub def d = x + 1; pub def bump = action { x = 4; }; } update s { pub def extra = x + 10; }").unwrap();
    let output = run(
        &[
            "-f",
            path.to_str().unwrap(),
            "--local",
            "--watch",
            "--interactive",
        ],
        b"do s.bump;\ns.extra;\n",
    );
    std::fs::remove_file(path).unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Watching: s.extra (current value: 11)"),
        "{stdout}"
    );
    assert!(stdout.contains("[watch] s.extra: 11 => 14"), "{stdout}");
    assert!(stdout.contains("[watch] s.d: 2 => 5"), "{stdout}");
}

// SIGTERM takes a server through the runtime's shutdown instead of killing
// it: the process reports the shutdown and exits successfully.
#[cfg(unix)]
#[test]
fn sigterm_shuts_a_server_down_gracefully() {
    use std::io::{BufRead, BufReader, Read};
    use std::sync::mpsc;
    let mut child = Command::new(env!("CARGO_BIN_EXE_meerkat"))
        .args([
            "-s",
            "-f",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/s1.mkt"),
            "--local",
            "-p",
            "0",
            "--ws-port",
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The server announces readiness only after its signal handlers are
    // registered, so SIGTERM may follow at once. Bound the wait for it.
    let (lines, read) = mpsc::channel();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match read.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) if line.contains("Server running") => break,
            Ok(_) => {}
            Err(_) => {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!("server did not become ready: {output:?}");
            }
        }
    }
    let pid = child.id().to_string();
    assert!(Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap()
        .success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("server did not shut down after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "{status:?}: {stderr}");
    assert!(stderr.contains("Shutting down"), "{stderr}");
}
