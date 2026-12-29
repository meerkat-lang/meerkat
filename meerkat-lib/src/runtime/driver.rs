//! One owner for commands, frontend sessions and network dispatch (#28). The
//! loop handles each event without yielding, and runs each piece of work
//! that may wait as a task of its own (#213): local commands, and peers'
//! requests that run actions, reads, lock groups or updates, or forward
//! commits and aborts. A task reaches the `Manager` only between its awaits,
//! through its `ManagerHandle`, so the node stays responsive while it waits.
//! Native embedders run the loop on a current-thread Tokio runtime; the
//! `Runtime` owns the `LocalSet` its tasks run on. Frontends read blocking
//! input on a thread of their own. Browsers use their executor.

use super::ast::{ActionStmt, Decl, Expr, Stmt, Value};
use super::exec::{ManagerHandle, Work};
use super::interpreter::{eval_now, EvalError, Snapshot};
use super::limits::REPLY_TIMEOUT;
use super::manager::{sleep_until, TimerInstant, REMOTE_WATCH_UNSUPPORTED};
use super::parser::{parse_file, parse_repl, ReplParseResult};
use super::txn::{CodeVersions, VClock};
use super::update::format_expr;
use super::{Manager, Symbol};
use crate::net::NetworkEvent;
use futures::future::{AbortHandle, Abortable};
use futures::FutureExt;
use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use tokio::sync::{mpsc, oneshot, watch};

/// Commands for embedding and frontends, using this runtime's interner. No
/// command borrows the Manager. An `Action` runs as soon as it arrives, beside
/// any other; the others, sessionful, run one at a time per session, in the
/// order they arrive. Code a command carries has been through name resolution,
/// as the static checks leave a program (`Node::resolved_local_program`),
/// except where a variant says otherwise.
pub enum Command {
    /// Each statement commits separately, retaining this session's bindings and clock.
    Statements {
        service: Symbol,
        statements: Vec<ActionStmt>,
    },
    /// One transaction, with the lexical bindings of an action closure.
    Action {
        service: Symbol,
        statements: Vec<ActionStmt>,
        env: Vec<(Symbol, Value)>,
    },
    /// A service declaration or code update, including its first-value wait.
    /// An update or atomic block may be unresolved: its code update resolves
    /// it against the declarations installed when it runs.
    Declaration(Stmt),
    /// A program's bootstrap before its own declarations: install `ast`, the
    /// program with everything it imports, register its `-i` `remotes`, and
    /// instantiate the `imports` this node runs. The services `program`
    /// declares are left to its `Declaration`s.
    Imports {
        ast: Vec<Stmt>,
        imports: Vec<Stmt>,
        program: Vec<Stmt>,
        remotes: HashMap<String, String>,
    },
    /// Raw REPL input, parsed with the runtime's interner and resolved
    /// against the services the node runs or reaches. Each statement
    /// commits separately, as in `Statements`, but a failure does not stop
    /// the ones after it. Results go to the session's `Output`, then a
    /// `Prompt`; the reply carries no values.
    Input(String),
    /// Show `session` each change in the value of this expression, starting
    /// with its current value.
    Watch(Expr),
}

/// A command's expression results, published only after their statements commit.
pub type CommandResult = Result<Vec<Value>, EvalError>;
pub type CommandReply = oneshot::Receiver<CommandResult>;

/// What a session's frontend shows, in order. See `Runtime::attach`.
#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// A result
    Line(String),
    /// A failure
    Error(String),
    /// The input before it has been handled. When it is `incomplete`, nothing
    /// ran: resubmit it with the next line appended.
    Prompt { incomplete: bool },
}

pub(crate) struct Operation {
    session: u64,
    command: Command,
    reply: oneshot::Sender<CommandResult>,
}

pub(crate) enum Event {
    Network(NetworkEvent),
    NetworkClosed,
    Command(Operation),
    /// Not queued: due when `State::next` says so
    Maintenance,
    /// Not queued: a task changed the `Manager` (`ManagerHandle::changed`)
    Changed,
    Stop,
    /// A sessionful command's statement committed or failed
    Boundary(Boundary),
    Finished(Finished),
}

/// A sessionful command between two statements. The loop records the
/// session's bindings and clock, shows what the statement shows, and checks
/// the watches, then acknowledges, before the command starts its next
/// statement, so each statement's changes are observed
pub(crate) struct Boundary {
    session: u64,
    env: Vec<(Symbol, Value)>,
    clock: VClock,
    code_history: CodeVersions,
    shown: Shown,
    ack: oneshot::Sender<()>,
}

/// What a statement shows its session
enum Shown {
    Nothing,
    Output(Output),
    /// A watch it starts, with the line that says so
    Watch(Expr),
}

/// A task's end
pub(crate) enum Finished {
    /// Work for a peer
    Work,
    /// A local command, sessionful if from `session`, with its outcome for
    /// `reply`, and for input whether it was incomplete
    Command {
        session: Option<u64>,
        reply: oneshot::Sender<CommandResult>,
        result: CommandResult,
        prompt: Option<bool>,
    },
}

/// A cloneable input endpoint. Dropping a result receiver does not cancel an
/// executing command: the runtime runs it to its end. Stop is ordered with
/// commands; commands behind it are rejected.
#[derive(Clone)]
pub struct RuntimeHandle(mpsc::UnboundedSender<Event>);

impl RuntimeHandle {
    pub fn submit(&self, session: u64, command: Command) -> Result<CommandReply, EvalError> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(Event::Command(Operation {
                session,
                command,
                reply,
            }))
            .map_err(|_| stopped())?;
        Ok(result)
    }

    /// Enqueue shutdown. Commands running when it is handled finish; those
    /// still waiting for their session's earlier commands, and those behind
    /// it, are rejected. Success means queued, not that shutdown has begun.
    pub fn stop(&self) -> Result<(), EvalError> {
        self.0.send(Event::Stop).map_err(|_| stopped())
    }

    /// Enqueue `event` as if the network had received it
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn deliver(&self, event: NetworkEvent) -> Result<(), EvalError> {
        self.0.send(Event::Network(event)).map_err(|_| stopped())
    }
}

fn stopped() -> EvalError {
    EvalError::LocalDispatchFailed("Runtime stopped".into())
}

fn reject(operation: Operation) {
    let _ = operation.reply.send(Err(stopped()));
}

/// What an observer is sent: its expression's new value, or why it could
/// not be evaluated. See `Runtime::observe`
pub type Observed = Result<Value, String>;

/// What `Runtime::observe` sends. Only the newest value is kept: one that
/// arrives before the last is read replaces it, so a slow reader holds one
/// value, not a backlog, and reads the latest state
pub struct Observations(watch::Receiver<Observed>);

impl Observations {
    /// The newest value not yet read: first the value when observing began,
    /// then the latest change since the last call, waiting for one. `None`
    /// once the runtime has shut down and every value has been read
    pub async fn next(&mut self) -> Option<Observed> {
        self.0.changed().await.ok()?;
        Some(self.0.borrow_and_update().clone())
    }
}

/// An expression an embedder observes. Its channel holds what it was last
/// sent
struct Observer {
    expr: Expr,
    sink: watch::Sender<Observed>,
}

impl Observer {
    /// Send the expression's value if it changed, as watches do. Returns
    /// whether the receiver is still there; a dropped one is not evaluated
    fn check(&mut self, manager: &Manager) -> bool {
        if self.sink.is_closed() {
            return false;
        }
        let now = eval_now(&self.expr, &[], manager, Symbol::empty(), Snapshot::Local)
            .map_err(|e| e.to_string());
        self.sink.send_if_modified(|last| {
            let changed = *last != now;
            if changed {
                *last = now;
            }
            changed
        });
        true
    }
}

/// An expression a session watches, with the last value or error it was shown
struct Watch {
    label: String,
    expr: Expr,
    last: Option<Value>,
    error: Option<String>,
}

#[derive(Default)]
struct Session {
    /// The bindings and clock of the statements committed so far
    env: Vec<(Symbol, Value)>,
    clock: VClock,
    code_history: CodeVersions,
    watches: Vec<Watch>,
    output: Option<mpsc::UnboundedSender<Output>>,
    /// Sessionful commands not yet started, in order
    queue: VecDeque<Operation>,
    /// Whether one is running
    busy: bool,
}

impl Session {
    /// Start watching `expr`, returning the line that says so. A watch that
    /// reads a remote service, directly or through a function it calls, is
    /// refused: it would see no change until #317
    fn watch(&mut self, expr: Expr, manager: &Manager) -> Result<String, EvalError> {
        let last = match eval_now(&expr, &self.env, manager, Symbol::empty(), Snapshot::Local) {
            Ok(value) => Some(value),
            Err(EvalError::RuntimeError(msg)) if msg == REMOTE_WATCH_UNSUPPORTED => {
                return Err(EvalError::RuntimeError(msg));
            }
            Err(_) => None,
        };
        let label = format_expr(&expr, &manager.interner);
        let line = match &last {
            Some(value) => format!(
                "Watching: {} (current value: {})",
                label,
                value.display(&manager.interner)
            ),
            None => format!("Watching: {} (not yet available)", label),
        };
        self.watches.push(Watch {
            label,
            expr,
            last,
            error: None,
        });
        Ok(line)
    }

    /// Show each watch's new value or error. Watches read only stored local
    /// values without locks or RPCs
    fn check_watches(&mut self, manager: &Manager) {
        for watch in &mut self.watches {
            let result = eval_now(
                &watch.expr,
                &self.env,
                manager,
                Symbol::empty(),
                Snapshot::Local,
            );
            let output = match result {
                Ok(value) if watch.error.is_none() && watch.last.as_ref() == Some(&value) => {
                    continue
                }
                Ok(value) => {
                    let line = match &watch.last {
                        None => format!(
                            "[watch] {} = {}",
                            watch.label,
                            value.display(&manager.interner)
                        ),
                        Some(old) => {
                            format!(
                                "[watch] {}: {} => {}",
                                watch.label,
                                old.display(&manager.interner),
                                value.display(&manager.interner)
                            )
                        }
                    };
                    watch.last = Some(value);
                    watch.error = None;
                    Output::Line(line)
                }
                Err(error) => {
                    let error = error.to_string();
                    if watch.error.as_ref() == Some(&error) {
                        continue;
                    }
                    let line = format!("[watch] {}: error: {}", watch.label, error);
                    watch.error = Some(error);
                    Output::Error(line)
                }
            };
            if let Some(out) = &self.output {
                let _ = out.send(output);
            }
        }
    }
}

pub struct Runtime {
    /// Where its tasks run, natively; a browser runs them on its executor
    #[cfg(not(target_arch = "wasm32"))]
    local_set: tokio::task::LocalSet,
    state: State,
}

/// A task's panic, kept for the loop to raise
type Panic = Rc<RefCell<Option<Box<dyn Any + Send>>>>;

/// The loop's own state, apart from where its tasks run
struct State {
    /// A task panicked, perhaps inside `with`, leaving the `Manager`
    /// half-mutated: the loop raises it at its next event, so the node stops
    /// rather than serve that state
    panicked: Panic,
    handle: ManagerHandle,
    inbox: Inbox,
    /// For tasks' events
    events: mpsc::UnboundedSender<Event>,
    sessions: HashMap<u64, Session>,
    observers: Vec<Observer>,
    import_urls: HashMap<String, String>,
    /// Tasks not yet finished: local commands and work for peers
    tasks: usize,
    /// Of those, local commands
    commands: usize,
    /// A stop has arrived: commands are refused from then on
    stop: bool,
}

impl Runtime {
    /// Transfer network reception, including bootstrap's returned events, to
    /// the runtime. The actor remains available for sending, with no competing
    /// receiver. No nested Tokio runtime is created.
    ///
    /// On native targets, call this inside a current-thread Tokio runtime
    /// with time enabled: construction immediately spawns the network
    /// ingress task, and the driver waits on maintenance deadlines.
    pub fn new(mut manager: Manager) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let ingress = manager.network.as_mut().map(|network| {
            let (queued, mut receiver) = network.take_events();
            for event in queued {
                tx.send(Event::Network(event)).expect("new inbox");
            }
            let sender = tx.clone();
            Task::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    if sender.send(Event::Network(event)).is_err() {
                        return;
                    }
                }
                let _ = sender.send(Event::NetworkClosed);
            })
        });
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            local_set: tokio::task::LocalSet::new(),
            state: State {
                panicked: Panic::default(),
                handle: ManagerHandle::new(manager),
                inbox: Inbox {
                    rx,
                    _ingress: ingress,
                },
                events: tx,
                sessions: HashMap::new(),
                observers: Vec::new(),
                import_urls: HashMap::new(),
                tasks: 0,
                commands: 0,
                stop: false,
            },
        }
    }

    /// Configure URLs for future imports without activating unused services.
    pub fn with_import_urls(mut self, urls: HashMap<String, String>) -> Self {
        self.state.import_urls = urls;
        self
    }

    pub fn handle(&self) -> RuntimeHandle {
        RuntimeHandle(self.state.events.clone())
    }

    /// Run `f` on the `Manager`, between the awaits of the runtime's tasks.
    /// The loop then looks at what `f` may have changed, as for a task's
    pub fn with<R>(&mut self, f: impl FnOnce(&mut Manager) -> R) -> R {
        let result = self.state.handle.with(f);
        self.state.handle.signal();
        result
    }

    /// A handle to the `Manager` for a task of the embedder's own, run
    /// through `serve_until` or `spawn`. Its operations are not safe to
    /// cancel midway: drive one to completion, or `spawn` it and drop only
    /// its result, as the runtime does with commands
    pub fn fork(&self) -> ManagerHandle {
        self.state.handle.fork()
    }

    /// Run `task` beside the runtime's own, as an embedder's: it runs while
    /// the runtime is driven. Natively it is dropped with the runtime; a
    /// browser's executor keeps it, and the runtime's own tasks, beyond the
    /// runtime, so drop a browser runtime only once they are done. Like
    /// theirs, a panic of it stops the runtime
    pub fn spawn(&mut self, task: impl Future<Output = ()> + 'static) {
        let task = self.state.supervised(task);
        #[cfg(not(target_arch = "wasm32"))]
        self.local_set.spawn_local(task);
        #[cfg(target_arch = "wasm32")]
        spawn_local(task);
    }

    /// Open `session`'s output: what its `Input` and `Watch` commands show,
    /// and each change to its watches as it happens, without further input.
    /// Shutdown closes it.
    pub fn attach(&mut self, session: u64) -> mpsc::UnboundedReceiver<Output> {
        let (output, outputs) = mpsc::unbounded_channel();
        self.state.sessions.entry(session).or_default().output = Some(output);
        outputs
    }

    /// Send each change in the value of `expr` to the returned receiver,
    /// starting with its current value: its value, or why it could not be
    /// evaluated, such as a def with no value yet. Like a session's watches,
    /// it reads only stored local values, without locks or RPCs, and is
    /// checked after each event the runtime handles, so a change arrives as
    /// soon as the commit or delivery that makes it, with no polling.
    ///
    /// What it is sent is the value as of each check, not every value in
    /// between: a frontend wants the latest state, not a history, and a
    /// value not yet read is replaced by a newer one (`Observations`). Changes
    /// that tasks commit before the loop next runs arrive as one, and a value
    /// that changes and changes back may send nothing. To see each
    /// statement's change, use a session's `Watch`, which its commands report
    /// at their statement boundaries.
    ///
    /// Consistency: reading a def gives its stored value, the last one its
    /// reactive evaluation committed, and that evaluation is glitch-free: it
    /// waits until its inputs' clocks agree. So observing one def shows only
    /// consistent values. Nothing more is promised for an expression that
    /// reads several members, or for several observers combined: like a
    /// watch, they read stored values as they are, and between a commit's
    /// local install and its propagation a var's new value can sit beside a
    /// def not yet recomputed from it (`s.x` already 2, `s.twice` still 2,
    /// not 4). For a view that must be consistent, such as a frontend's
    /// page, declare it as one def that reads everything it shows and
    /// observe that def. The guarantee comes from the def's evaluation, not
    /// from when observers are checked or how their values are delivered.
    ///
    /// An expression that reads a remote service is refused, as for a watch:
    /// observe a local def that reads it instead. Shutdown closes the
    /// receiver along with session outputs; dropping it stops the checks
    pub fn observe(&mut self, expr: Expr) -> Result<Observations, EvalError> {
        let first = self
            .state
            .handle
            .with(|m| eval_now(&expr, &[], m, Symbol::empty(), Snapshot::Local));
        let first = match first {
            Err(EvalError::RuntimeError(msg)) if msg == REMOTE_WATCH_UNSUPPORTED => {
                return Err(EvalError::RuntimeError(msg));
            }
            first => first.map_err(|e| e.to_string()),
        };
        let (sink, mut observed) = watch::channel(first);
        // The first value is news to the reader too
        observed.mark_changed();
        self.state.observers.push(Observer { expr, sink });
        Ok(Observations(observed))
    }

    /// Serve until a stop command, then shut down. The shutdown starts no
    /// command: each one still queued, or arriving, is rejected. Commands
    /// already running finish first, with the requests they need served, for
    /// up to `REPLY_TIMEOUT`: past it, their waits for replies and locks end
    /// with an error, as later ones do at once. Then session outputs and
    /// observers close, and work owed to peers drains for up to
    /// `REPLY_TIMEOUT`: their requests running, participant transactions
    /// awaiting their originators' decisions, requests waiting for their
    /// locks, and held code updates. A request that would start new work
    /// meanwhile is refused. At the deadline, every wait for a reply or a
    /// lock fails, so the tasks waiting finish, a committing one after
    /// propagating locally and releasing its locks; a held code update is
    /// answered as at its own deadline. A participant
    /// transaction still awaiting its originator's decision then is dropped
    /// unresolved: this node forwards no abort, so locks it took on other
    /// nodes stay held, and the originator's decision goes unanswered.
    /// Choosing a resolution belongs with #191. Last, the network finishes
    /// the sends already queued, dialing or writing, and closes, ending the
    /// tasks it and the runtime spawned. Streams still pending after another
    /// `REPLY_TIMEOUT` are dropped with the swarm before this returns.
    ///
    /// Drive this future to completion. To time out or abandon a command
    /// result, drop its `CommandReply`, not this driver: the runtime's tasks
    /// run only while it is driven.
    pub async fn run(mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Self { local_set, state } = &mut self;
            local_set.run_until(state.run()).await
        }
        #[cfg(target_arch = "wasm32")]
        self.state.run().await
    }

    /// Execute a bootstrap command before `run`, serving meanwhile. Owning
    /// the runtime prevents reuse of partially initialized state if this
    /// future is cancelled. Tasks it leaves, such as work for peers, stay
    /// with the runtime.
    ///
    /// ```compile_fail
    /// use meerkat_lib::runtime::{driver::{Runtime, Command}, Manager};
    /// async fn cancelled_bootstrap(command: Command) {
    ///     let runtime = Runtime::new(Manager::default());
    ///     drop(runtime.bootstrap(0, command));
    ///     runtime.run().await; // moved into bootstrap, even if never polled
    /// }
    /// ```
    pub async fn bootstrap(mut self, session: u64, command: Command) -> Result<Self, EvalError> {
        let reply = self.handle().submit(session, command)?;
        self.serve_until(reply)
            .await
            .unwrap_or_else(|_| Err(stopped()))?;
        Ok(self)
    }

    /// Serve while awaiting `until`, returning its output. A stop arriving
    /// meanwhile refuses later commands at once; its shutdown waits for
    /// `run`. Dropping this future stops serving
    /// between events; tasks keep their place, and continue when the
    /// runtime is next driven
    pub async fn serve_until<F: Future>(&mut self, until: F) -> F::Output {
        let Self { state, .. } = self;
        let serving = async {
            let output = {
                tokio::pin!(until);
                let serve = state.serve();
                tokio::pin!(serve);
                tokio::select! {
                    biased;
                    output = &mut until => output,
                    () = &mut serve => unreachable!("serving never ends"),
                }
            };
            // A task that finished `until` may have panicked as it did
            state.raise_panic();
            output
        };
        #[cfg(not(target_arch = "wasm32"))]
        return self.local_set.run_until(serving).await;
        #[cfg(target_arch = "wasm32")]
        serving.await
    }
}

impl State {
    /// `Runtime::run`
    async fn run(&mut self) {
        while !self.stop {
            let event = self.next().await;
            self.handle(event);
        }
        self.shutdown().await;
    }

    /// Serve events forever
    async fn serve(&mut self) {
        loop {
            let event = self.next().await;
            self.handle(event);
        }
    }

    /// The next event, maintenance when its deadline comes first, or a
    /// change a task made to the `Manager` without sending an event, such as
    /// committing what a watch reads or adding a deadline. The
    /// deadline is computed afresh on each call, so a handler that adds one
    /// needs to schedule nothing. Each wait is safe to drop; events are
    /// handled after the select, never in it
    async fn next(&mut self) -> Event {
        let due = self.handle.with(|m| m.maintenance_due());
        tokio::select! {
            biased;
            () = async {
                match due {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => Event::Maintenance,
            event = self.inbox.rx.recv() => event.unwrap_or(Event::Stop),
            () = self.handle.changed() => Event::Changed,
        }
    }

    /// Handle `event` without yielding
    fn handle(&mut self, event: Event) {
        self.raise_panic();
        let mut after = Vec::new();
        self.take(event, &mut after);
        // Its commits, deliveries and updates can give held updates their
        // first values, and change what is watched
        self.handle.with(|m| m.complete_code_updates());
        self.check_watches();
        for after in after {
            self.after(after);
        }
    }

    /// The part of handling `event` before its effects settle, with what to
    /// do once they have
    fn take(&mut self, event: Event, after: &mut Vec<After>) {
        match event {
            Event::Network(event) => {
                if let Some(work) = self.handle.with(|m| m.dispatch(event)) {
                    self.spawn_work(work);
                }
            }
            Event::NetworkClosed => self.handle.with(|m| m.close_network()),
            Event::Maintenance => {
                // A held update past its deadline still takes a first value
                // already queued: one bounded pass over the events queued
                // now, so later arrivals cannot postpone it. It ends at a
                // stop, leaving what follows to the shutdown, as ever. One
                // cutoff decides both the pass and which updates time out:
                // one whose deadline passes meanwhile waits for the next
                let cutoff = TimerInstant::now();
                if self.handle.with(|m| m.holds_expired(cutoff)) {
                    for _ in 0..self.inbox.rx.len() {
                        let Ok(event) = self.inbox.rx.try_recv() else {
                            break;
                        };
                        let stop = matches!(event, Event::Stop);
                        self.take(event, after);
                        if stop {
                            break;
                        }
                    }
                }
                self.handle.with(|m| m.maintain(cutoff))
            }
            // What it changed is looked at once it settles, as after every
            // event
            Event::Changed => {}
            Event::Command(operation) => self.submit(operation),
            Event::Stop => self.stop(),
            Event::Boundary(boundary) => after.push(self.boundary(boundary)),
            Event::Finished(Finished::Work) => self.tasks -= 1,
            Event::Finished(Finished::Command {
                session,
                reply,
                result,
                prompt,
            }) => {
                self.tasks -= 1;
                self.commands -= 1;
                after.push(After::Reply {
                    session,
                    reply,
                    result,
                    prompt,
                });
            }
        }
    }

    fn after(&mut self, after: After) {
        match after {
            After::Ack(ack) => {
                let _ = ack.send(());
            }
            After::Reply {
                session,
                reply,
                result,
                prompt,
            } => {
                if let (Some(session), Some(incomplete)) = (session, prompt) {
                    self.show(session, Output::Prompt { incomplete });
                }
                let _ = reply.send(result);
                if let Some(session) = session {
                    if let Some(state) = self.sessions.get_mut(&session) {
                        state.busy = false;
                    }
                    self.start_next(session);
                }
            }
        }
    }

    /// Raise a task's panic: it may have left the `Manager` half-mutated, so
    /// the node stops
    fn raise_panic(&self) {
        if let Some(panic) = self.panicked.borrow_mut().take() {
            std::panic::resume_unwind(panic);
        }
    }

    /// A command arrives: an `Action` starts at once; a sessionful command
    /// waits for its session's earlier ones
    fn submit(&mut self, operation: Operation) {
        if self.stop {
            return reject(operation);
        }
        let Operation {
            session,
            command,
            reply,
        } = operation;
        match command {
            Command::Action {
                service,
                statements,
                env,
            } => {
                let mut handle = self.handle.fork();
                self.spawn_command(None, reply, async move {
                    let result = handle
                        .execute_action_with_env(service, &statements, &env)
                        .await;
                    (result.map(|()| Vec::new()), None)
                });
            }
            command => {
                let state = self.sessions.entry(session).or_default();
                state.queue.push_back(Operation {
                    session,
                    command,
                    reply,
                });
                self.start_next(session);
            }
        }
    }

    /// Start `session`'s next command, unless one is running
    fn start_next(&mut self, session: u64) {
        loop {
            let state = self.sessions.entry(session).or_default();
            if state.busy {
                return;
            }
            let Some(Operation { command, reply, .. }) = state.queue.pop_front() else {
                return;
            };
            // Without a statement to run, a watch finishes here
            if let Command::Watch(expr) = command {
                let result = self.watch(session, expr).map(|line| {
                    self.show(session, Output::Line(line));
                    Vec::new()
                });
                let _ = reply.send(result);
                continue;
            }
            if let Command::Imports { remotes, .. } = &command {
                self.import_urls = remotes.clone();
            }
            let state = self.sessions.entry(session).or_default();
            state.busy = true;
            let mut task = SessionTask {
                session,
                env: state.env.clone(),
                clock: state.clock.clone(),
                code_history: state.code_history.clone(),
                events: self.events.clone(),
                import_urls: self.import_urls.clone(),
            };
            let mut handle = self.handle.fork();
            self.spawn_command(Some(session), reply, async move {
                task.execute(&mut handle, command).await
            });
            return;
        }
    }

    /// Record a statement's bindings and clock, and show what it shows.
    /// Acknowledged after the watches are checked
    fn boundary(&mut self, boundary: Boundary) -> After {
        let Boundary {
            session,
            env,
            clock,
            code_history,
            shown,
            ack,
        } = boundary;
        let state = self.sessions.entry(session).or_default();
        state.env = env;
        state.clock = clock;
        state.code_history = code_history;
        match shown {
            Shown::Nothing => {}
            Shown::Output(output) => self.show(session, output),
            Shown::Watch(expr) => {
                let output = match self.watch(session, expr) {
                    Ok(line) => Output::Line(line),
                    Err(error) => Output::Error(format!("Error: {}", error)),
                };
                self.show(session, output);
            }
        }
        After::Ack(ack)
    }

    fn spawn_work(&mut self, work: Work) {
        let mut handle = self.handle.fork();
        self.spawn(async move {
            handle.serve(work).await;
            Finished::Work
        });
    }

    fn spawn_command(
        &mut self,
        session: Option<u64>,
        reply: oneshot::Sender<CommandResult>,
        command: impl Future<Output = (CommandResult, Option<bool>)> + 'static,
    ) {
        self.commands += 1;
        self.spawn(async move {
            let (result, prompt) = command.await;
            Finished::Command {
                session,
                reply,
                result,
                prompt,
            }
        });
    }

    /// Run `task` on its own, counting it until it reports its end
    fn spawn(&mut self, task: impl Future<Output = Finished> + 'static) {
        self.tasks += 1;
        let events = self.events.clone();
        spawn_local(self.supervised(async move {
            let finished = task.await;
            let _ = events.send(Event::Finished(finished));
        }));
    }

    /// `task`, keeping a panic of it for the loop to raise
    fn supervised(&self, task: impl Future<Output = ()> + 'static) -> impl Future<Output = ()> {
        let (panicked, events) = (self.panicked.clone(), self.events.clone());
        async move {
            if let Err(panic) = AssertUnwindSafe(task).catch_unwind().await {
                panicked.borrow_mut().get_or_insert(panic);
                let _ = events.send(Event::Changed);
            }
        }
    }

    fn watch(&mut self, session: u64, expr: Expr) -> Result<String, EvalError> {
        let state = self.sessions.entry(session).or_default();
        self.handle.with(|m| state.watch(expr, m))
    }

    /// Check the sessions' watches and the observers
    fn check_watches(&mut self) {
        let sessions = &mut self.sessions;
        let observers = &mut self.observers;
        self.handle.with(|m| {
            for state in sessions.values_mut() {
                state.check_watches(m);
            }
            observers.retain_mut(|observer| observer.check(m));
        });
    }

    fn show(&self, session: u64, output: Output) {
        if let Some(out) = self.sessions.get(&session).and_then(|s| s.output.as_ref()) {
            let _ = out.send(output);
        }
    }

    /// Refuse commands from now on: those arriving, and those waiting for
    /// their session's earlier ones. Commands running finish
    fn stop(&mut self) {
        self.stop = true;
        for state in self.sessions.values_mut() {
            state.queue.drain(..).for_each(reject);
        }
    }

    /// The shutdown `Runtime::run` describes
    async fn shutdown(&mut self) {
        self.stop();
        // A command still waiting at the deadline, perhaps for a lock a
        // participant holds whose originator never decides, has its waits
        // ended and any later ones refused, so it finishes with an error
        let deadline = TimerInstant::now() + REPLY_TIMEOUT;
        let mut waiting = true;
        while self.commands > 0 {
            let event = tokio::select! {
                biased;
                () = sleep_until(deadline), if waiting => {
                    waiting = false;
                    self.handle.with(|m| {
                        m.shutdown_deadline = Some(deadline);
                        m.stop_waiting();
                    });
                    continue;
                }
                event = self.next() => event,
            };
            self.handle(event);
        }
        self.sessions.clear();
        self.observers.clear();
        let deadline = TimerInstant::now() + REPLY_TIMEOUT;
        self.handle.with(|m| m.shutdown_deadline = Some(deadline));
        while self.tasks > 0 || self.handle.with(|m| m.owes_peers()) {
            let event = tokio::select! {
                biased;
                () = sleep_until(deadline) => break,
                event = self.next() => event,
            };
            self.handle(event);
        }
        self.handle.with(|m| {
            m.stop_waiting();
            m.finish_held_updates();
        });
        while self.tasks > 0 {
            let event = self.next().await;
            self.handle(event);
        }
        // An update those tasks applied is answered too
        self.handle.with(|m| m.finish_held_updates());

        // Dropping the actor lets the swarm finish its sends and close; its
        // forwarder then reports the network closed
        let (network, closed) = self.handle.with(|m| (m.network.take(), m.network_closed));
        if network.is_some() && !closed {
            drop(network);
            loop {
                let event = self.inbox.rx.recv().await;
                self.raise_panic();
                match event {
                    Some(Event::Command(operation)) => reject(operation),
                    Some(Event::NetworkClosed) | None => break,
                    // Nothing can be answered any more
                    Some(_) => {}
                }
            }
        }
        self.inbox.rx.close();
        while let Ok(event) = self.inbox.rx.try_recv() {
            if let Event::Command(operation) = event {
                reject(operation);
            }
        }
        // A task's panic the drain did not raise
        self.raise_panic();
    }
}

/// What the loop does once an event's effects have settled
enum After {
    Ack(oneshot::Sender<()>),
    Reply {
        session: Option<u64>,
        reply: oneshot::Sender<CommandResult>,
        result: CommandResult,
        prompt: Option<bool>,
    },
}

/// A sessionful command's task, with its session's bindings and clock
struct SessionTask {
    session: u64,
    env: Vec<(Symbol, Value)>,
    clock: VClock,
    code_history: CodeVersions,
    events: mpsc::UnboundedSender<Event>,
    import_urls: HashMap<String, String>,
}

impl SessionTask {
    /// Run `command`, returning its outcome and, for input, whether it was
    /// incomplete
    async fn execute(
        &mut self,
        handle: &mut ManagerHandle,
        command: Command,
    ) -> (CommandResult, Option<bool>) {
        let result = match command {
            Command::Statements {
                service,
                statements,
            } => {
                let mut values = Vec::new();
                for stmt in statements {
                    let outcome = handle
                        .execute_statement(
                            service,
                            &stmt,
                            &mut self.env,
                            &mut self.clock,
                            &mut self.code_history,
                        )
                        .await;
                    // Each statement commits separately: show each change it made
                    self.boundary(Shown::Nothing).await;
                    match outcome {
                        Ok(Some(value)) => values.push(value),
                        Ok(None) => {}
                        Err(error) => return (Err(error), None),
                    }
                }
                Ok(values)
            }
            Command::Declaration(
                stmt @ (Stmt::Service { .. } | Stmt::Update { .. } | Stmt::Atomic { .. }),
            ) => handle
                .run_declaration(&stmt)
                .await
                .map(|()| Vec::new())
                .map_err(EvalError::RuntimeError),
            Command::Declaration(_) => Err(EvalError::RuntimeError(
                "Expected a service declaration or code update".into(),
            )),
            Command::Imports {
                ast,
                imports,
                program,
                remotes,
            } => {
                // Activate only the -i services the program reaches, itself
                // or through its imports: the resolved AST names them all. The
                // rest stay configured for a later REPL `import`, so an unused
                // URL cannot claim a service name the session declares
                let active: HashMap<String, String> = handle.with(|m| {
                    let used: HashSet<&str> = ast
                        .iter()
                        .filter_map(|stmt| match stmt {
                            Stmt::Service { name, .. }
                            | Stmt::Import {
                                service_name: name, ..
                            } => Some(m.interner.get(*name)),
                            _ => None,
                        })
                        .collect();
                    remotes
                        .iter()
                        .filter(|(name, _)| used.contains(name.as_str()))
                        .map(|(name, url)| (name.clone(), url.clone()))
                        .collect()
                });
                handle.with(|m| m.install_unified_ast(ast));
                handle
                    .register_and_instantiate_imports(&imports, &program, &active)
                    .await
                    .map(|()| Vec::new())
            }
            Command::Input(text) => return (Ok(Vec::new()), Some(self.input(handle, &text).await)),
            Command::Action { .. } | Command::Watch(_) => unreachable!("started by the loop"),
        };
        (result, None)
    }

    /// Await the loop's acknowledgement of a statement boundary
    async fn boundary(&mut self, shown: Shown) {
        let (ack, acked) = oneshot::channel();
        let boundary = Boundary {
            session: self.session,
            env: self.env.clone(),
            clock: self.clock.clone(),
            code_history: self.code_history.clone(),
            shown,
            ack,
        };
        if self.events.send(Event::Boundary(boundary)).is_ok() {
            let _ = acked.await;
        }
    }

    /// Parse and run one REPL input. Returns whether it is an incomplete
    /// statement, in which case nothing ran.
    async fn input(&mut self, handle: &mut ManagerHandle, text: &str) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        match handle.with(|m| parse_repl(text, &mut m.interner)) {
            ReplParseResult::Incomplete => true,
            ReplParseResult::Error(message) => {
                let error = Output::Error(format!("Parse error: {}", message));
                self.boundary(Shown::Output(error)).await;
                false
            }
            ReplParseResult::Complete(stmts) => {
                for stmt in stmts {
                    let shown = match self.statement(handle, stmt).await {
                        Ok(shown) => shown,
                        Err(error) => Shown::Output(Output::Error(format!("Error: {}", error))),
                    };
                    // Each statement commits separately: show each change it made
                    self.boundary(shown).await;
                }
                false
            }
        }
    }

    /// Run one statement of REPL input, returning what it shows
    async fn statement(
        &mut self,
        handle: &mut ManagerHandle,
        mut stmt: Stmt,
    ) -> Result<Shown, String> {
        let line = |line: String| Ok(Shown::Output(Output::Line(line)));
        // Resolved in the scope it runs in: only a statement or watch runs
        // with the session's bindings; a service initializes, and a test
        // block runs, without them
        let locals = match &stmt {
            Stmt::ActionStmt(_) | Stmt::Watch { .. } => Some(&self.env[..]),
            Stmt::Service { .. } | Stmt::Test { .. } => Some(&[][..]),
            Stmt::Atomic { .. }
            | Stmt::Update { .. }
            | Stmt::Connect { .. }
            | Stmt::Import { .. } => None,
        };
        if let Some(locals) = locals {
            handle.with(|m| m.resolve(std::slice::from_mut(&mut stmt), locals))?;
        }
        match stmt {
            Stmt::Service { name, decls } => {
                let label = handle.name(name);
                declare_service(handle, name, decls)
                    .await
                    .map_err(|e| format!("Service '{}': {}", label, e))?;
                line(format!("Service '{}' loaded.", label))
            }
            Stmt::Test {
                service_name,
                stmts,
            } => {
                let name = handle.name(service_name);
                handle
                    .execute_test_block(service_name, &stmts)
                    .await
                    .map_err(|e| format!("@test({}): {}", name, e))?;
                line(format!("@test({}) passed.", name))
            }
            Stmt::Import { path, service_name } => {
                let name = handle.name(service_name);
                let registered = handle.with(|m| {
                    if m.services.contains_key(&service_name) {
                        return Err(format!("service '{}' already exists", name));
                    }
                    if let Some(url) = self.import_urls.get(&name) {
                        m.remote_services
                            .insert(service_name, crate::net::Address::new(url));
                    }
                    Ok(m.remote_services.get(&service_name).cloned())
                })?;
                if let Some(url) = registered {
                    return line(format!(
                        "Remote service '{}' registered at {}.",
                        name, url.0
                    ));
                }
                let stmts = handle
                    .with(|m| {
                        // Only its services are created, so only they, and the
                        // imports they may read, are resolved
                        let mut stmts = parse_file(&path, &mut m.interner)?;
                        stmts.retain(|s| matches!(s, Stmt::Import { .. } | Stmt::Service { .. }));
                        m.resolve(&mut stmts, &[])?;
                        Ok::<_, String>(stmts)
                    })
                    .map_err(|e| format!("Import '{}': {}", path, e))?;
                let mut loaded = Vec::new();
                for stmt in stmts {
                    if let Stmt::Service { name, decls } = stmt {
                        let label = handle.name(name);
                        declare_service(handle, name, decls)
                            .await
                            .map_err(|e| format!("Imported service '{}': {}", label, e))?;
                        loaded.push(label);
                    }
                }
                line(format!("Imported service(s): {}.", loaded.join(", ")))
            }
            Stmt::ActionStmt(stmt) => {
                let value = handle
                    .execute_statement(
                        Symbol::empty(),
                        &stmt,
                        &mut self.env,
                        &mut self.clock,
                        &mut self.code_history,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                match value {
                    Some(value) => line(handle.with(|m| value.display(&m.interner).to_string())),
                    None => Ok(Shown::Nothing),
                }
            }
            Stmt::Watch { expr } => Ok(Shown::Watch(expr)),
            Stmt::Atomic { .. } | Stmt::Update { .. } => {
                line("(not yet supported in REPL: Update)".to_string())
            }
            Stmt::Connect { .. } => line("(not yet supported in REPL: Connect)".to_string()),
        }
    }
}

// João Costa Seco's duplicate-declaration guard (#211, carried by #283).
// Keep it at the frontend boundary: Manager also supports transactional
// replacement, whose locking and rollback semantics are tested separately.
async fn declare_service(
    handle: &mut ManagerHandle,
    name: Symbol,
    decls: Vec<Decl>,
) -> Result<(), EvalError> {
    handle.with(|m| {
        if m.services.contains_key(&name) || m.remote_services.contains_key(&name) {
            return Err(EvalError::RuntimeError(format!(
                "service '{}' already exists",
                m.interner.get(name)
            )));
        }
        Ok(())
    })?;
    handle.create_service(name, decls).await
}

/// Run `task` beside the loop
#[cfg(not(target_arch = "wasm32"))]
fn spawn_local(task: impl Future<Output = ()> + 'static) {
    tokio::task::spawn_local(task);
}
#[cfg(target_arch = "wasm32")]
fn spawn_local(task: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(task);
}

/// Only ingress tasks are cancelled on drop, never transaction execution.
struct Task(AbortHandle);
impl Task {
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Self {
        let (abort, registration) = AbortHandle::new_pair();
        tokio::spawn(async move {
            let _ = Abortable::new(future, registration).await;
        });
        Self(abort)
    }
    #[cfg(target_arch = "wasm32")]
    fn spawn(future: impl Future<Output = ()> + 'static) -> Self {
        let (abort, registration) = AbortHandle::new_pair();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = Abortable::new(future, registration).await;
        });
        Self(abort)
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The runtime's one ordered input channel. Maintenance deadlines are not
/// queued here: `State::next` waits on the next one beside it.
struct Inbox {
    rx: mpsc::UnboundedReceiver<Event>,
    /// Forwards network events in; cancelled when the inbox is dropped
    _ingress: Option<Task>,
}

#[cfg(test)]
mod tests;
