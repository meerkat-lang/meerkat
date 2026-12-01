//! Blocking input and terminal printing live on their own threads. Prompt
//! completion has a separate path, so a full rustyline printer queue cannot
//! prevent the next readline from starting.

use directories::ProjectDirs;
use meerkat_lib::runtime::driver::{Command, Output, RuntimeHandle};
use rustyline::error::ReadlineError;
use rustyline::{DefaultEditor, ExternalPrinter};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{mpsc as std_mpsc, Mutex};
use tokio::sync::{mpsc, oneshot};

const PROMPT: &str = "meerkat> ";
const PROMPT_CONT: &str = "       > ";
pub const CONSOLE: u64 = 0;

// Adapted from Matthew Milunic's channel writer in PR #283. Never call the
// editor's printer from inside env_logger: rustyline itself logs while printing.
static LOG_OUTPUT: Mutex<Option<std_mpsc::Sender<Output>>> = Mutex::new(None);
pub struct LogWriter;
impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let output = LOG_OUTPUT.lock().unwrap();
        if let Some(tx) = output.as_ref() {
            let line = String::from_utf8_lossy(bytes)
                .trim_end_matches('\n')
                .to_string();
            if tx.send(Output::Error(line)).is_ok() {
                return Ok(bytes.len());
            }
        }
        io::stderr().write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

/// Drive frontend output alongside `Runtime::run`. Input errors stop clients
/// and are returned to main; servers report them and keep serving without input.
pub async fn run(
    handle: RuntimeHandle,
    mut outputs: mpsc::UnboundedReceiver<Output>,
    stop_at_end: bool,
) -> Result<(), ReadlineError> {
    let mut editor = match DefaultEditor::new() {
        Ok(editor) => editor,
        Err(error) => {
            if stop_at_end {
                let _ = handle.stop();
            } else {
                eprintln!("Input error: {error}");
            }
            while let Some(output) = outputs.recv().await {
                print(output);
            }
            return Err(error);
        }
    };
    let is_tty = io::stdin().is_terminal();
    let terminal = if is_tty {
        editor.create_external_printer().ok()
    } else {
        None
    };
    let (prompts, prompt) = std_mpsc::channel();
    let (printing, printed) = std_mpsc::channel();
    let (finished, finish) = oneshot::channel();
    let (input_done, mut input_result) = oneshot::channel();
    if is_tty {
        *LOG_OUTPUT.lock().unwrap() = Some(printing.clone());
    }
    std::thread::spawn(move || {
        show(printed, terminal);
        let _ = finished.send(());
    });
    std::thread::spawn(move || {
        let result = read(editor, &handle, prompt, is_tty);
        if !stop_at_end {
            if let Err(error) = &result {
                log::error!("Input error: {error}");
            }
        }
        // Publish the outcome before Stop so main can inspect it after run.
        let _ = input_done.send(result);
        if stop_at_end {
            let _ = handle.stop();
        }
    });
    route(&mut outputs, &printing, &prompts).await;
    // Future logs go directly to stderr. Drain already accepted output before
    // returning, including when piped input ends immediately after a command.
    *LOG_OUTPUT.lock().unwrap() = None;
    drop(printing);
    drop(prompts);
    let _ = finish.await;
    input_result.try_recv().unwrap_or(Ok(()))
}

async fn route(
    outputs: &mut mpsc::UnboundedReceiver<Output>,
    printing: &std_mpsc::Sender<Output>,
    prompts: &std_mpsc::Sender<bool>,
) {
    while let Some(output) = outputs.recv().await {
        match output {
            Output::Prompt { incomplete } => {
                let _ = prompts.send(incomplete);
            }
            output => {
                let _ = printing.send(output);
            }
        }
    }
}

fn read(
    mut editor: DefaultEditor,
    handle: &RuntimeHandle,
    prompt: std_mpsc::Receiver<bool>,
    is_tty: bool,
) -> Result<(), ReadlineError> {
    let history = history_path();
    let _ = editor.load_history(&history);
    if is_tty {
        println!("Meerkat REPL  (Ctrl-D to exit)");
        println!("Enter service definitions, @test blocks, statements, or expressions.\n");
    }
    let mut buffer = String::new();
    let mut incomplete = false;
    let result = loop {
        let line = match editor.readline(if incomplete { PROMPT_CONT } else { PROMPT }) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                buffer.clear();
                incomplete = false;
                continue;
            }
            Err(ReadlineError::Eof) => break Ok(()),
            Err(e) => break Err(e),
        };
        buffer.push_str(&line);
        buffer.push('\n');
        if handle
            .submit(CONSOLE, Command::Input(buffer.clone()))
            .is_err()
        {
            break Ok(());
        }
        let Ok(more) = prompt.recv() else {
            break Ok(());
        };
        incomplete = more;
        if !incomplete {
            if !buffer.trim().is_empty() {
                if let Err(e) = editor.add_history_entry(buffer.trim_end()) {
                    log::warn!("Failed to save history: {e}");
                }
            }
            buffer.clear();
        }
    };
    if let Err(e) = editor.save_history(&history) {
        log::warn!("Failed to save history: {e}");
    }
    // Dropping the editor closes rustyline's receiver and releases a printer
    // blocked by Enter/EOF; the output worker falls back to ordinary printing.
    result
}

fn history_path() -> PathBuf {
    match ProjectDirs::from("", "", "meerkat") {
        Some(proj) => {
            let _ = std::fs::create_dir_all(proj.data_dir());
            proj.data_dir().join(".meerkat_history.txt")
        }
        None => PathBuf::from(".meerkat_history.txt"),
    }
}

fn show(outputs: std_mpsc::Receiver<Output>, mut terminal: Option<impl ExternalPrinter>) {
    for output in outputs {
        if let Some(printer) = terminal.as_mut() {
            let text = match &output {
                Output::Line(text) | Output::Error(text) => text,
                Output::Prompt { .. } => unreachable!("prompts bypass printing"),
            };
            if printer.print(format!("{text}\n")).is_ok() {
                continue;
            }
            terminal = None;
        }
        print(output);
    }
}

pub fn print(output: Output) {
    match output {
        Output::Line(text) => println!("{}", text),
        Output::Error(text) => eprintln!("{}", text),
        Output::Prompt { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A printer blocked in rustyline must not hold up the Prompt that lets
    // readline resume and drain rustyline's bounded queue.
    #[tokio::test]
    async fn prompt_bypasses_a_blocked_printer() {
        struct BlockedPrinter(std_mpsc::Receiver<()>);
        impl ExternalPrinter for BlockedPrinter {
            fn print(&mut self, _: String) -> rustyline::Result<()> {
                self.0.recv().unwrap();
                Ok(())
            }
        }
        let (printing, printed) = std_mpsc::channel();
        let (release, blocked) = std_mpsc::channel();
        let worker = std::thread::spawn(move || show(printed, Some(BlockedPrinter(blocked))));
        let (tx, mut outputs) = mpsc::unbounded_channel();
        for n in 0..3 {
            tx.send(Output::Line(n.to_string())).unwrap();
        }
        tx.send(Output::Prompt { incomplete: false }).unwrap();
        drop(tx);
        let (prompts, prompt) = std_mpsc::channel();
        route(&mut outputs, &printing, &prompts).await;
        assert!(!prompt.try_recv().expect("prompt cannot depend on printing"));
        for _ in 0..3 {
            release.send(()).unwrap();
        }
        drop(printing);
        worker.join().unwrap();
    }
}
