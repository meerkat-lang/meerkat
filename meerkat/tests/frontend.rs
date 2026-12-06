//! CLI regressions for piped input, EOF, and slice E's overlap with #211/#283.
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

fn run(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_meerkat"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let deadline = Instant::now() + TIMEOUT;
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

/// A running `meerkat` whose stdout arrives line by line
struct Node {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Node {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_meerkat"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, lines) = mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        Node {
            child,
            stdin,
            lines,
        }
    }

    /// The first stdout line that contains `wanted`, within the timeout
    fn expect(&mut self, wanted: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) if line.contains(wanted) => return line,
                Ok(_) => {}
                Err(_) => {
                    // Stop it first: its stderr ends only when it exits
                    let _ = self.child.kill();
                    panic!("no line containing {wanted:?}: {}", self.stderr());
                }
            }
        }
    }

    /// Send SIGTERM, which takes a server through the runtime's shutdown
    #[cfg(unix)]
    fn terminate(&self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success());
    }

    fn send(&mut self, input: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    /// Close stdin, then wait for the process to exit
    fn finish(mut self) -> (ExitStatus, String) {
        drop(self.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("process did not exit: {}", self.stderr());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        (status, self.stderr())
    }

    fn stderr(&mut self) -> String {
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut stderr).unwrap();
        }
        stderr
    }
}

impl Drop for Node {
    /// A test that fails midway must not leave its process running: an
    /// interactive server outlives its input. `finish` has already reaped a
    /// process that exited
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A temporary directory, removed when dropped, even by a failing test
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("meerkat-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    /// Write `code` to `name` in this directory, returning its path
    fn file(&self, name: &str, code: &str) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, code).unwrap();
        path.to_str().unwrap().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// SIGTERM takes a server through the runtime's shutdown instead of killing
// it: the process reports the shutdown and exits successfully.
#[cfg(unix)]
#[test]
fn sigterm_shuts_a_server_down_gracefully() {
    let mut server = Node::spawn(&[
        "-s",
        "-f",
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/s1.mkt"),
        "--local",
        "-p",
        "0",
        "--ws-port",
        "0",
    ]);
    // The server announces readiness only after its signal handlers are
    // registered, so SIGTERM may follow at once
    server.expect("Server running");
    server.terminate();
    let (status, stderr) = server.finish();
    assert!(status.success(), "{status:?}: {stderr}");
    assert!(stderr.contains("Shutting down"), "{stderr}");
}

// #28's first acceptance criterion: a `--server --interactive` node with a
// partly typed line still serves its peers. A watcher imports its service (a
// source request) and subscribes; a client runs a remote code update and a
// remote action; the watcher's subscription then delivers the change. Only
// after that is the line completed. Input ending does not stop a server, so
// SIGTERM ends it.
#[cfg(unix)]
#[test]
fn interactive_server_serves_peers_while_a_line_is_incomplete() {
    // Declared first, so it is removed after the processes stop
    let dir = TempDir::new("interactive");
    let server_file = dir.file(
        "a.mkt",
        "service a { var x = 0; pub def bump = action { x = x + 1; }; }",
    );
    let watcher_file = dir.file("w.mkt", "import a\nservice w { pub def seen = a.x; }");
    let client_file = dir.file(
        "c.mkt",
        "import a\nservice c {}\nupdate a { pub def tenfold = x * 10; }\n\
         @test(c) { do a.bump; assert(a.x == 1); assert(a.tenfold == 10); }",
    );
    let ephemeral = ["--local", "-p", "0", "--ws-port", "0"];
    let mut server =
        Node::spawn(&[&["-s", "-f", &server_file, "--interactive"], &ephemeral[..]].concat());
    let url = server.expect("Service URL:");
    let url = url.rsplit(' ').next().unwrap();
    server.send("service t {\n");

    let mut watcher = Node::spawn(&[
        "-f",
        &watcher_file,
        "--local",
        "--watch",
        "--interactive",
        "-i",
        url,
    ]);
    watcher.expect("Watching: w.seen (current value: 0)");
    let client = run(&["-f", &client_file, "--local", "-i", url], b"");
    assert!(client.status.success(), "{client:?}");
    assert!(String::from_utf8_lossy(&client.stdout).contains("@test(c) passed"));
    watcher.expect("[watch] w.seen: 0 => 1");

    server.send("var y = 1; }\n");
    server.expect("Service 't' loaded.");
    server.terminate();
    let (status, stderr) = server.finish();
    assert!(status.success(), "{status:?}: {stderr}");
    let (status, stderr) = watcher.finish();
    assert!(status.success(), "{status:?}: {stderr}");
}
