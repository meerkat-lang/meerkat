//! One owner for commands, frontend sessions and network dispatch. Commands
//! still run to completion here; #213 will spawn them as local tasks and
//! remove the nested RPC pump. Native embedders drive this on their existing
//! Tokio runtime. Frontends use a current-thread Tokio runtime with a
//! `LocalSet`, reading blocking input on a thread of their own; browsers use
//! their executor.

use super::ast::{ActionStmt, Decl, Expr, Stmt, Value};
use super::interpreter::{eval, EvalContext, EvalError};
use super::limits::REPLY_TIMEOUT;
use super::manager::{sleep_until, TimerInstant, REMOTE_WATCH_UNSUPPORTED};
use super::parser::{parse_file, parse_repl, ReplParseResult};
use super::txn::VClock;
use super::update::format_expr;
use super::{Manager, Symbol};
use crate::net::NetworkEvent;
use futures::future::{AbortHandle, Abortable};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use tokio::sync::{mpsc, oneshot};

/// Commands for embedding and frontends, using this runtime's interner. No
/// command borrows the Manager.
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
    /// Raw REPL input, parsed with the runtime's interner. Each statement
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
    Maintenance,
    Stop,
}

/// A cloneable input endpoint. Dropping a result receiver does not cancel an
/// executing transaction. Stop is ordered with commands and takes effect only
/// at a command boundary; it never drops an executing future.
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

    /// Enqueue shutdown. Commands ahead of this event finish; commands behind
    /// it are rejected. Success means queued, not that shutdown has begun.
    pub fn stop(&self) -> Result<(), EvalError> {
        self.0.send(Event::Stop).map_err(|_| stopped())
    }
}

fn stopped() -> EvalError {
    EvalError::LocalDispatchFailed("Runtime stopped".into())
}

fn reject(operation: Operation) {
    let _ = operation.reply.send(Err(stopped()));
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
    env: Vec<(Symbol, Value)>,
    clock: VClock,
    watches: Vec<Watch>,
    output: Option<mpsc::UnboundedSender<Output>>,
}

pub struct Runtime {
    pub(super) manager: Manager,
    sessions: HashMap<u64, Session>,
    handle: RuntimeHandle,
    import_urls: HashMap<String, String>,
}

impl Runtime {
    /// Transfer network reception, including bootstrap's returned events, to
    /// the runtime. The actor remains available for sending, with no competing
    /// receiver. No nested Tokio runtime is created.
    ///
    /// On native targets, call this inside a Tokio runtime with time enabled:
    /// construction immediately spawns the network ingress task, and the
    /// driver waits on maintenance deadlines.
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
        manager.inbox = Some(Inbox {
            rx,
            _ingress: ingress,
        });
        Self {
            manager,
            sessions: HashMap::new(),
            handle: RuntimeHandle(tx),
            import_urls: HashMap::new(),
        }
    }

    /// Configure URLs for future imports without activating unused services.
    pub fn with_import_urls(mut self, urls: HashMap<String, String>) -> Self {
        self.import_urls = urls;
        self
    }

    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }

    pub fn manager(&self) -> &Manager {
        &self.manager
    }

    /// Open `session`'s output: what its `Input` and `Watch` commands show,
    /// and each change to its watches as it happens, without further input.
    /// Shutdown closes it.
    pub fn attach(&mut self, session: u64) -> mpsc::UnboundedReceiver<Output> {
        let (output, outputs) = mpsc::unbounded_channel();
        self.sessions.entry(session).or_default().output = Some(output);
        outputs
    }

    /// Serve until a stop command, then shut down. Running commands always
    /// finish first. The shutdown starts no command: each one still queued,
    /// or arriving, is rejected, and session outputs close. Work owed to
    /// peers drains for up to `REPLY_TIMEOUT`: participant transactions
    /// awaiting their originators' decisions, requests parked behind them or
    /// deferred by an RPC, and held code updates. A request that would start
    /// new work meanwhile is refused. At the deadline, a held code update is
    /// answered as at its own deadline, and a request still parked is
    /// refused. A participant transaction still awaiting its originator's
    /// decision then is dropped unresolved: this node forwards no abort, so
    /// locks it took on other nodes stay held, and the originator's decision
    /// goes unanswered. Choosing a resolution belongs with #191. Last, the
    /// network finishes the sends already queued,
    /// dialing or writing, and closes, ending the tasks it and the runtime
    /// spawned. Streams still pending after another `REPLY_TIMEOUT` are
    /// dropped with the swarm before this returns.
    ///
    /// Drive this future to completion. To time out or abandon a command result,
    /// drop its `CommandReply`, not this driver: cancelling the driver interrupts
    /// transaction execution and its cleanup.
    pub async fn run(mut self) {
        while self.step().await {}
    }

    async fn step(&mut self) -> bool {
        if self.manager.inbox.is_none() {
            return false;
        }
        self.manager.wake_freed().await;
        // Due maintenance goes first, as in `receive_event`: a long deferred
        // backlog must not hold off keepalives for parked requests.
        let event = if self.manager.maintenance_is_due() {
            Event::Maintenance
        } else {
            match self.manager.deferred_events.pop_front() {
                Some(event) => event,
                None => self.manager.receive_event().await,
            }
        };
        match event {
            Event::Command(operation) => {
                let result = self.execute(operation.session, operation.command).await;
                let _ = operation.reply.send(result);
            }
            Event::Stop => {
                self.shutdown().await;
                return false;
            }
            Event::Network(event) => {
                let message = matches!(event, NetworkEvent::MessageReceived { .. });
                self.manager
                    .dispatch_runtime_event(Event::Network(event), true)
                    .await;
                // Deliveries and remote commits can change what is watched
                if message {
                    self.check_watches().await;
                }
            }
            other => self.manager.dispatch_runtime_event(other, true).await,
        }
        true
    }

    /// Execute a bootstrap command before `run`. Owning the runtime prevents
    /// reuse of partially initialized state if this future is cancelled.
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
        self.execute(session, command).await?;
        Ok(self)
    }

    /// The one command entry point, used by `run` and, before it, by
    /// bootstrap. #213 launches this as a local task, with transaction state
    /// reached through a handle instead of held across awaits.
    async fn execute(&mut self, session: u64, command: Command) -> CommandResult {
        let mut prompt = None;
        let result = match command {
            Command::Statements {
                service,
                statements,
            } => {
                let mut values = Vec::new();
                let mut result = Ok(());
                for stmt in statements {
                    let state = self.sessions.entry(session).or_default();
                    let outcome = self
                        .manager
                        .execute_statement(service, &stmt, &mut state.env, &mut state.clock)
                        .await;
                    // Each statement commits separately: show each change it made
                    self.check_watches().await;
                    match outcome {
                        Ok(Some(value)) => values.push(value),
                        Ok(None) => {}
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                }
                result.map(|()| values)
            }
            Command::Action {
                service,
                statements,
                env,
            } => self
                .manager
                .execute_action_with_env(service, &statements, &env)
                .await
                .map(|()| Vec::new()),
            Command::Declaration(
                stmt @ (Stmt::Service { .. } | Stmt::Update { .. } | Stmt::Atomic { .. }),
            ) => self
                .manager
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
                let used: HashSet<&str> = ast
                    .iter()
                    .filter_map(|stmt| match stmt {
                        Stmt::Service { name, .. }
                        | Stmt::Import {
                            service_name: name, ..
                        } => Some(self.manager.interner.get(*name)),
                        _ => None,
                    })
                    .collect();
                let active: HashMap<String, String> = remotes
                    .iter()
                    .filter(|(name, _)| used.contains(name.as_str()))
                    .map(|(name, url)| (name.clone(), url.clone()))
                    .collect();
                self.import_urls = remotes;
                self.manager.install_unified_ast(ast);
                self.manager
                    .register_and_instantiate_imports(&imports, &program, &active)
                    .await
                    .map(|()| Vec::new())
            }
            Command::Input(text) => {
                prompt = Some(self.input(session, &text).await);
                Ok(Vec::new())
            }
            Command::Watch(expr) => {
                let line = self.watch(session, expr).await?;
                self.show(session, Output::Line(line));
                Ok(Vec::new())
            }
        };
        // Its commits can give held updates their first values, and change
        // what is watched
        self.manager.complete_code_updates().await;
        self.check_watches().await;
        if let Some(incomplete) = prompt {
            self.show(session, Output::Prompt { incomplete });
        }
        result
    }

    /// Parse and run one REPL input. Returns whether it is an incomplete
    /// statement, in which case nothing ran.
    async fn input(&mut self, session: u64, text: &str) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        match parse_repl(text, &mut self.manager.interner) {
            ReplParseResult::Incomplete => true,
            ReplParseResult::Error(message) => {
                self.show(session, Output::Error(format!("Parse error: {}", message)));
                false
            }
            ReplParseResult::Complete(stmts) => {
                for stmt in stmts {
                    match self.statement(session, stmt).await {
                        Ok(Some(line)) => self.show(session, Output::Line(line)),
                        Ok(None) => {}
                        Err(error) => {
                            self.show(session, Output::Error(format!("Error: {}", error)))
                        }
                    }
                    // Each statement commits separately: show each change it made
                    self.check_watches().await;
                }
                false
            }
        }
    }

    // João Costa Seco's duplicate-declaration guard (#211, carried by #283).
    // Keep it at the frontend boundary: Manager also supports transactional
    // replacement, whose locking and rollback semantics are tested separately.
    async fn declare_service(&mut self, name: Symbol, decls: Vec<Decl>) -> Result<(), EvalError> {
        if self.manager.services.contains_key(&name)
            || self.manager.remote_services.contains_key(&name)
        {
            return Err(EvalError::RuntimeError(format!(
                "service '{}' already exists",
                self.manager.interner.get(name)
            )));
        }
        self.manager.create_service(name, decls).await
    }

    /// Run one statement of REPL input, returning the line it shows
    async fn statement(&mut self, session: u64, stmt: Stmt) -> Result<Option<String>, String> {
        match stmt {
            Stmt::Service { name, decls } => {
                let label = self.manager.interner.get(name).to_string();
                self.declare_service(name, decls)
                    .await
                    .map_err(|e| format!("Service '{}': {}", label, e))?;
                Ok(Some(format!("Service '{}' loaded.", label)))
            }
            Stmt::Test {
                service_name,
                stmts,
            } => {
                let name = self.manager.interner.get(service_name).to_string();
                self.manager
                    .execute_test_block(service_name, &stmts)
                    .await
                    .map_err(|e| format!("@test({}): {}", name, e))?;
                Ok(Some(format!("@test({}) passed.", name)))
            }
            Stmt::Import { path, service_name } => {
                let name = self.manager.interner.get(service_name);
                if self.manager.services.contains_key(&service_name) {
                    return Err(format!("service '{}' already exists", name));
                }
                if let Some(url) = self.import_urls.get(name) {
                    self.manager
                        .remote_services
                        .insert(service_name, crate::net::Address::new(url));
                }
                if let Some(url) = self.manager.remote_services.get(&service_name) {
                    return Ok(Some(format!(
                        "Remote service '{}' registered at {}.",
                        self.manager.interner.get(service_name),
                        url.0
                    )));
                }
                let stmts = parse_file(&path, &mut self.manager.interner)
                    .map_err(|e| format!("Import '{}': {}", path, e))?;
                let mut loaded = Vec::new();
                for stmt in stmts {
                    if let Stmt::Service { name, decls } = stmt {
                        let label = self.manager.interner.get(name).to_string();
                        self.declare_service(name, decls)
                            .await
                            .map_err(|e| format!("Imported service '{}': {}", label, e))?;
                        loaded.push(label);
                    }
                }
                Ok(Some(format!("Imported service(s): {}.", loaded.join(", "))))
            }
            Stmt::ActionStmt(stmt) => {
                let state = self.sessions.entry(session).or_default();
                let value = self
                    .manager
                    .execute_statement(Symbol::empty(), &stmt, &mut state.env, &mut state.clock)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(value.map(|value| value.display(&self.manager.interner).to_string()))
            }
            Stmt::Watch { expr } => self
                .watch(session, expr)
                .await
                .map(Some)
                .map_err(|e| e.to_string()),
            Stmt::Atomic { .. } | Stmt::Update { .. } => {
                Ok(Some("(not yet supported in REPL: Update)".to_string()))
            }
            Stmt::Connect { .. } => Ok(Some("(not yet supported in REPL: Connect)".to_string())),
        }
    }

    /// Start watching `expr` for `session`, returning the line that says so.
    /// A watch that reads a remote service, directly or through a function
    /// it calls, is refused: it would see no change until #317
    async fn watch(&mut self, session: u64, expr: Expr) -> Result<String, EvalError> {
        let state = self.sessions.entry(session).or_default();
        let (last, read_remote) = evaluate_watch(&mut self.manager, &state.env, &expr).await;
        if read_remote {
            return Err(EvalError::RuntimeError(REMOTE_WATCH_UNSUPPORTED.into()));
        }
        let label = format_expr(&expr, &self.manager.interner);
        let last = last.ok();
        let line = match &last {
            Some(value) => format!(
                "Watching: {} (current value: {})",
                label,
                value.display(&self.manager.interner)
            ),
            None => format!("Watching: {} (not yet available)", label),
        };
        state.watches.push(Watch {
            label,
            expr,
            last,
            error: None,
        });
        Ok(line)
    }

    /// Show each watch's new value or error. Watches read no remote service,
    /// so checking them waits on no RPC and handles no other event meanwhile
    async fn check_watches(&mut self) {
        for state in self.sessions.values_mut() {
            for watch in &mut state.watches {
                let (result, _) = evaluate_watch(&mut self.manager, &state.env, &watch.expr).await;
                let output = match result {
                    Ok(value) if watch.error.is_none() && watch.last.as_ref() == Some(&value) => {
                        continue
                    }
                    Ok(value) => {
                        let line = match &watch.last {
                            None => format!(
                                "[watch] {} = {}",
                                watch.label,
                                value.display(&self.manager.interner)
                            ),
                            Some(old) => {
                                format!(
                                    "[watch] {}: {} => {}",
                                    watch.label,
                                    old.display(&self.manager.interner),
                                    value.display(&self.manager.interner)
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
                if let Some(out) = &state.output {
                    let _ = out.send(output);
                }
            }
        }
    }

    fn show(&self, session: u64, output: Output) {
        if let Some(out) = self.sessions.get(&session).and_then(|s| s.output.as_ref()) {
            let _ = out.send(output);
        }
    }

    /// The shutdown `run` describes
    async fn shutdown(&mut self) {
        self.sessions.clear();
        let deadline = TimerInstant::now() + REPLY_TIMEOUT;
        self.manager.shutdown_deadline = Some(deadline);
        while TimerInstant::now() < deadline {
            self.manager.wake_freed().await;
            if TimerInstant::now() >= deadline || !self.manager.owes_peers() {
                break;
            }
            let event = match self.manager.deferred_events.pop_front() {
                Some(event) => event,
                None => tokio::select! {
                    biased;
                    () = sleep_until(deadline) => break,
                    event = self.manager.receive_event() => event,
                },
            };
            match event {
                Event::Command(operation) => reject(operation),
                Event::Stop => {}
                other => self.manager.dispatch_runtime_event(other, true).await,
            }
        }
        self.manager.finish_held_updates().await;
        self.manager.refuse_parked().await;

        // Dropping the actor lets the swarm finish its sends and close; its
        // forwarder then reports the network closed
        let mut inbox = self.manager.inbox.take().expect("attached runtime");
        let network = self.manager.network.take();
        if network.is_some() && !self.manager.network_closed {
            drop(network);
            loop {
                let event = inbox.rx.recv().await;
                match event {
                    Some(Event::Command(operation)) => reject(operation),
                    Some(Event::NetworkClosed) | None => break,
                    // Nothing can be answered any more
                    Some(_) => {}
                }
            }
        }
        inbox.rx.close();
        while let Some(event) = self
            .manager
            .deferred_events
            .pop_front()
            .or_else(|| inbox.rx.try_recv().ok())
        {
            if let Event::Command(operation) = event {
                reject(operation);
            }
        }
    }
}

/// Evaluate a watch outside any transaction, leaving its session's clock
/// alone. A remote read fails at once (#317); the flag says whether one was
/// tried.
async fn evaluate_watch(
    manager: &mut Manager,
    env: &[(Symbol, Value)],
    expr: &Expr,
) -> (Result<Value, EvalError>, bool) {
    manager.watching = Some(false);
    let result = eval(
        expr,
        env,
        &mut EvalContext {
            manager: &mut *manager,
            service_name: Symbol::empty(),
            txn: None,
        },
    )
    .await;
    let read_remote = manager.watching.take() == Some(true);
    (result, read_remote)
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
/// queued here: `Manager::receive_event` waits on the next one beside it.
pub(crate) struct Inbox {
    pub rx: mpsc::UnboundedReceiver<Event>,
    /// Forwards network events in; cancelled when the inbox is dropped
    _ingress: Option<Task>,
}

#[cfg(test)]
mod tests;
