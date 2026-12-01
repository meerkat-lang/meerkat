//! The REPL frontend. A thread of its own owns the line editor and its
//! history, and sends raw input to the runtime, which parses and runs it. The
//! runtime keeps serving the network while a line is partly typed. What it
//! shows, watch changes included, is printed as it arrives: above the prompt
//! on a terminal.

use meerkat_lib::runtime::driver::{Command, Output, RuntimeHandle};

use directories::ProjectDirs;
use rustyline::error::ReadlineError;
use rustyline::{DefaultEditor, ExternalPrinter};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use tokio::sync::mpsc;

const PROMPT: &str = "meerkat> ";
const PROMPT_CONT: &str = "       > ";

/// The session the REPL and `--watch` share
pub const CONSOLE: u64 = 0;

/// Read input until it ends, on a thread of its own: a blocking read must not
/// hold up the runtime, or its shutdown. At the end, a client asks the
/// runtime to stop (`stop_at_end`); a server detaches its input and keeps
/// serving.
pub fn spawn(
    handle: RuntimeHandle,
    outputs: mpsc::UnboundedReceiver<Output>,
    stop_at_end: bool,
) {
    std::thread::spawn(move || {
        if let Err(e) = read(&handle, outputs) {
            eprintln!("Input error: {}", e);
        }
        if stop_at_end {
            let _ = handle.stop();
        }
    });
}

fn read(
    handle: &RuntimeHandle,
    outputs: mpsc::UnboundedReceiver<Output>,
) -> Result<(), ReadlineError> {
    let mut editor = DefaultEditor::new()?;
    let history = history_path();
    let _ = editor.load_history(&history);

    let is_tty = io::stdin().is_terminal();
    if is_tty {
        println!("Meerkat REPL  (Ctrl-D to exit)");
        println!("Enter service definitions, @test blocks, statements, or expressions.");
        println!();
    }

    // The runtime answers each input with a prompt, after what it shows
    let (prompts, prompt) = std_mpsc::channel();
    let terminal = if is_tty {
        editor.create_external_printer().ok()
    } else {
        None
    };
    std::thread::spawn(move || show(outputs, terminal, prompts));

    let mut buffer = String::new();
    let mut incomplete = false;
    let result = loop {
        let line = match editor.readline(if incomplete { PROMPT_CONT } else { PROMPT }) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                buffer.clear();
                incomplete = false;
                if is_tty {
                    println!("Interrupt");
                }
                continue;
            }
            Err(ReadlineError::Eof) => break Ok(()),
            Err(e) => break Err(e),
        };
        buffer.push_str(&line);
        buffer.push('\n');
        let input = Command::Input(buffer.clone());
        if handle.submit(CONSOLE, input).is_err() {
            break Ok(());
        }
        let Ok(more) = prompt.recv() else {
            break Ok(());
        };
        incomplete = more;
        if !incomplete {
            if !buffer.trim().is_empty() {
                if let Err(e) = editor.add_history_entry(buffer.trim_end()) {
                    eprintln!("Warning: failed to save history: {}", e);
                }
            }
            buffer.clear();
        }
    };
    if let Err(e) = editor.save_history(&history) {
        eprintln!("Warning: failed to save history: {}", e);
    }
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

/// Print what the runtime shows, through the line editor on a terminal, and
/// pass each prompt on to the input thread
fn show(
    mut outputs: mpsc::UnboundedReceiver<Output>,
    mut terminal: Option<impl ExternalPrinter>,
    prompts: std_mpsc::Sender<bool>,
) {
    while let Some(output) = outputs.blocking_recv() {
        match (output, terminal.as_mut()) {
            (Output::Prompt { incomplete }, _) => {
                // A detached input takes no more prompts
                let _ = prompts.send(incomplete);
            }
            // Ending the line keeps text printed between reads on its own
            (Output::Line(text) | Output::Error(text), Some(terminal)) => {
                let _ = terminal.print(text + "\n");
            }
            (output, None) => print(output),
        }
    }
}

/// Print an output where no line editor is reading: results to standard
/// output, failures to standard error
pub fn print(output: Output) {
    match output {
        Output::Line(text) => println!("{}", text),
        Output::Error(text) => eprintln!("{}", text),
        Output::Prompt { .. } => {}
    }
}
