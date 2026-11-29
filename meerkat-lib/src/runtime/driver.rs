//! One owner for commands and network dispatch. Commands still run to completion
//! here; #213 will spawn them as local tasks and remove the nested RPC pump.
//! Embedders drive this on their existing executor. Native frontends use a
//! current-thread Tokio runtime with a `LocalSet`; browsers use their executor.

use super::ast::{ActionStmt, Stmt, Value};
use super::interpreter::EvalError;
use super::manager::{sleep_until, TimerInstant};
use super::txn::VClock;
use super::{Manager, Symbol};
use crate::net::NetworkEvent;
use futures::future::{AbortHandle, Abortable};
use std::collections::HashMap;
use std::future::Future;
use tokio::sync::{mpsc, oneshot, watch};

/// Parsed commands for embedding, using this runtime's interner. Slice E adds
/// raw frontend input and watch presentation; no command borrows the Manager.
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
}

/// A command's expression results, published only after their statements commit.
pub type CommandResult = Result<Vec<Value>, EvalError>;
pub type CommandReply = oneshot::Receiver<CommandResult>;

pub(crate) struct Operation {
    session: u64,
    command: Command,
    reply: oneshot::Sender<CommandResult>,
}

pub(crate) enum Event {
    Network(NetworkEvent),
    NetworkClosed,
    Command(Operation),
    Maintenance(TimerInstant),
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

    /// Stop command dispatch at the next boundary and reject unstarted commands.
    /// This is not protocol shutdown: use only once peers have finished their
    /// work. Pending participants are not resolved, and the detached swarm stays
    /// alive to send queued replies on the caller's executor. Returning from
    /// `run` does not mean those sends have finished. Slice E adds draining and
    /// network teardown.
    pub fn stop(&self) -> Result<(), EvalError> {
        self.0.send(Event::Stop).map_err(|_| stopped())
    }
}

fn stopped() -> EvalError {
    EvalError::LocalDispatchFailed("Runtime stopped".into())
}

#[derive(Default)]
struct Session {
    env: Vec<(Symbol, Value)>,
    clock: VClock,
}

pub struct Runtime {
    pub(super) manager: Manager,
    sessions: HashMap<u64, Session>,
    handle: RuntimeHandle,
}

impl Runtime {
    /// Transfer network reception, including bootstrap's returned events, to
    /// the runtime. The actor remains available for sending, with no competing
    /// receiver. No nested Tokio runtime is created.
    pub fn new(mut manager: Manager) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inbox = Inbox::new(rx, tx.clone());
        if let Some(network) = manager.network.as_mut() {
            let (queued, mut receiver) = network.take_events();
            for event in queued {
                tx.send(Event::Network(event)).expect("new inbox");
            }
            let sender = tx.clone();
            inbox.tasks.push(Task::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    if sender.send(Event::Network(event)).is_err() {
                        return;
                    }
                }
                let _ = sender.send(Event::NetworkClosed);
            }));
        }
        manager.inbox = Some(inbox);
        manager.schedule_maintenance();
        Self {
            manager,
            sessions: HashMap::new(),
            handle: RuntimeHandle(tx),
        }
    }

    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }

    /// Drive the same dispatcher as `run`, until this submitted command finishes.
    /// Useful for bootstrap and embedding without a background runtime task.
    pub async fn execute(&mut self, session: u64, command: Command) -> CommandResult {
        let mut result = self.handle.submit(session, command)?;
        loop {
            match result.try_recv() {
                Ok(result) => return result,
                Err(oneshot::error::TryRecvError::Closed) => return Err(stopped()),
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            if !self.step().await {
                return Err(stopped());
            }
        }
    }

    /// Serve until a stop command. Unstarted commands receive an error;
    /// running commands always finish first. See `RuntimeHandle::stop` for the
    /// protocol and network lifetime limits of this dispatch-only stop.
    pub async fn run(mut self) {
        while self.step().await {}
    }

    async fn step(&mut self) -> bool {
        if self.manager.inbox.is_none() {
            return false;
        }
        self.manager.wake_freed().await;
        let event = match self.manager.deferred_events.pop_front() {
            Some(event) => event,
            None => self.manager.receive_event().await,
        };
        match event {
            Event::Command(operation) => self.start_operation(operation).await,
            Event::Stop => {
                let mut inbox = self.manager.inbox.take().expect("attached runtime");
                inbox.rx.close();
                while let Some(event) = self
                    .manager
                    .deferred_events
                    .pop_front()
                    .or_else(|| inbox.rx.try_recv().ok())
                {
                    if let Event::Command(operation) = event {
                        let _ = operation.reply.send(Err(stopped()));
                    }
                }
                return false;
            }
            other => self.manager.dispatch_runtime_event(other, true).await,
        }
        self.manager.complete_code_updates().await;
        self.manager.schedule_maintenance();
        true
    }

    /// The one command entry point. #213 launches this as a local task, with
    /// transaction state reached through a handle instead of held across awaits.
    async fn start_operation(&mut self, operation: Operation) {
        let result = match operation.command {
            Command::Statements {
                service,
                statements,
            } => {
                let session = self.sessions.entry(operation.session).or_default();
                let mut values = Vec::new();
                let mut result = Ok(());
                for stmt in statements {
                    match self
                        .manager
                        .execute_statement(service, &stmt, &mut session.env, &mut session.clock)
                        .await
                    {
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
        };
        let _ = operation.reply.send(result);
    }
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

pub(crate) struct Inbox {
    pub rx: mpsc::UnboundedReceiver<Event>,
    deadline: watch::Sender<Option<TimerInstant>>,
    pub armed: Option<TimerInstant>,
    tasks: Vec<Task>,
}
impl Inbox {
    fn new(rx: mpsc::UnboundedReceiver<Event>, tx: mpsc::UnboundedSender<Event>) -> Self {
        let (deadline, mut changes) = watch::channel(None);
        let timer = Task::spawn(async move {
            loop {
                let at = *changes.borrow_and_update();
                if let Some(at) = at {
                    tokio::select! {
                        () = sleep_until(at) => {
                            if tx.send(Event::Maintenance(at)).is_err() { break; }
                        }
                        changed = changes.changed() => {
                            if changed.is_err() { break; }
                            continue;
                        }
                    }
                }
                // One event per deadline. The dispatcher rearms after handling
                // it; an idle runtime never builds a backlog of timer ticks.
                if changes.changed().await.is_err() {
                    break;
                }
            }
        });
        Self {
            rx,
            deadline,
            armed: None,
            tasks: vec![timer],
        }
    }

    pub fn arm(&mut self, at: TimerInstant) {
        if self.armed != Some(at) {
            self.armed = Some(at);
            self.deadline.send_replace(Some(at));
        }
    }
}

#[cfg(test)]
mod tests;
