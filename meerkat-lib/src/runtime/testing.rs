//! A node for tests: a persistent `Runtime`, whose `Manager` a test reaches
//! only through `with` and the operations below, never by reference. Each
//! operation runs as a task of the runtime's, which the node serves while
//! the test awaits it. Tasks an operation leaves suspended stay alive across
//! calls, until the node is dropped; dropping an operation's future, as a
//! timeout does, leaves its task running, as dropping a command's result
//! does.

use crate::ast::{ActionStmt, Decl, Expr, Stmt, Value};
use crate::net::LockGroup;
use crate::net::{Address, NetworkActor, NetworkCommand, NetworkEvent, NetworkReply, NodeType};
use crate::runtime::driver::{Runtime, RuntimeHandle};
use crate::runtime::exec::ManagerHandle;
use crate::runtime::graphs::free_var::free_var;
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::{eval, EvalContext, EvalError};
use crate::runtime::manager::local_service_names;
use crate::runtime::parser::parse_string;
use crate::runtime::txn::{ReadEntry, TxnId, VClock};
use crate::runtime::update::Transaction;
use crate::runtime::{Manager, Node};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

/// `source` parsed and resolved against what `manager` runs or reaches, as
/// REPL input is: for code a test hands the runtime directly
pub fn parse_resolved(manager: &mut Manager, source: &str) -> Result<Vec<Stmt>, String> {
    let mut stmts = parse_string(source, &mut manager.interner)?;
    manager.resolve(&mut stmts, &[])?;
    Ok(stmts)
}

/// The statements of `action { <body> }`, resolved in `service`, which runs
/// them. Their bare names are bound as locals, as an earlier part of the
/// same statements may bind one with `let`. With `service` declared here,
/// they are resolved as an action an update of it declares would be; without,
/// it runs on another node, and only their dotted names, services, resolve
/// against what `manager` runs or reaches
pub fn parse_action(
    manager: &mut Manager,
    service: &str,
    body: &str,
) -> Result<Vec<ActionStmt>, String> {
    let source = format!("update {service} {{ pub def a = action {{ {body} }}; }}");
    let mut update = parse_string(&source, &mut manager.interner)?;
    let action = |update: Vec<Stmt>| match update.into_iter().next() {
        Some(Stmt::Update { decls, .. }) => match decls.into_iter().next() {
            Some(Decl::DefDecl {
                val: Expr::Action(stmts),
                ..
            }) => stmts,
            _ => unreachable!("an action"),
        },
        _ => unreachable!("an update"),
    };
    let stmts = action(update.clone());
    let mut names = free_var(&Expr::Action(stmts.clone()), &HashSet::new());
    names.extend(stmts.iter().filter_map(|stmt| match stmt {
        ActionStmt::Assign { name, .. } => Some(*name),
        _ => None,
    }));
    let locals: Vec<_> = names
        .into_iter()
        .map(|name| (name, Value::Int { val: 0 }))
        .collect();
    if local_service_names(manager.unified_ast()).contains(&manager.interner.insert(service)) {
        manager.resolve(&mut update, &locals)?;
        return Ok(action(update));
    }
    let mut stmts: Vec<_> = stmts.into_iter().map(Stmt::ActionStmt).collect();
    manager.resolve(&mut stmts, &locals)?;
    Ok(stmts
        .into_iter()
        .map(|stmt| match stmt {
            Stmt::ActionStmt(stmt) => stmt,
            _ => unreachable!("resolution keeps statements"),
        })
        .collect())
}

pub struct TestNode {
    runtime: Runtime,
}

impl TestNode {
    /// A node running `source` on `network`, if any, after the static checks
    /// the CLI runs, and from the program they resolve, as the CLI starts
    pub async fn start(source: &str, network: Option<NetworkActor>) -> Result<Self, String> {
        let mut node = Node::new();
        node.unified_ast = parse_string(source, &mut node.interner).map_err(|e| e.to_string())?;
        node.static_checks().map_err(|e| e.to_string())?;
        let ast = node.resolved_local_program();
        let runtime = node
            .on_runtime_startup(true, network, HashMap::new(), &ast)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self { runtime })
    }

    /// A node for a `Manager` a test set up itself. The test gives it up:
    /// from here on it reaches it only through the node
    pub fn from_manager(manager: Manager) -> Self {
        Self::from_runtime(Runtime::new(manager))
    }

    /// A node for a runtime a test started itself, such as from a prepared
    /// `Node`
    pub fn from_runtime(runtime: Runtime) -> Self {
        Self { runtime }
    }

    /// A node running `source`, with no network
    pub async fn new(source: &str) -> Self {
        Self::start(source, None).await.unwrap()
    }

    /// A node running `source`, listening on an ephemeral port, with the
    /// address peers dial to reach it
    pub async fn listening(source: &str) -> (Self, Address) {
        let (net, address) = listening().await;
        (Self::start(source, Some(net)).await.unwrap(), address)
    }

    /// Run `f` on the node's `Manager`. It cannot await, so no state it
    /// reads can change underneath it
    pub fn with<R>(&mut self, f: impl FnOnce(&mut Manager) -> R) -> R {
        self.runtime.with(f)
    }

    /// Reach `service` at the node listening on `address`
    pub fn import(&mut self, service: &str, address: &Address) {
        let symbol = self.sym(service);
        let address = Address::new(format!("{}/{service}", address.0));
        self.with(|m| m.remote_services.insert(symbol, address));
    }

    /// An endpoint for events the node receives as if from the network,
    /// queued in order with what the network delivers. Each network message
    /// travels on its own stream, so two messages can arrive in either
    /// order; a test that needs a delivery enqueued before a reply injects it
    /// here first
    pub fn inbox(&self) -> Inbox {
        Inbox(self.runtime.handle())
    }

    /// The node's command endpoint
    pub fn handle(&self) -> RuntimeHandle {
        self.runtime.handle()
    }

    /// Run `operation` as a task of the node's own, on a handle to its
    /// `Manager`, serving the node until it finishes. Dropped before then,
    /// it stops serving, and the task keeps its place
    pub async fn run<F, R>(&mut self, operation: impl FnOnce(ManagerHandle) -> F) -> R
    where
        F: Future<Output = R> + 'static,
        R: 'static,
    {
        let task = operation(self.runtime.fork());
        let (result, outcome) = tokio::sync::oneshot::channel();
        self.runtime.spawn(async move {
            let _ = result.send(task.await);
        });
        self.runtime
            .serve_until(outcome)
            .await
            .expect("the node's tasks live as long as it does")
    }

    /// Serve peers' requests, never returning: for a node a test does not
    /// drive, raced against one it does. Dropping it stops serving between
    /// events; suspended work keeps its place
    pub async fn serve(&mut self) {
        self.runtime.serve_until(std::future::pending::<()>()).await
    }

    /// Serve, as [`serve`](Self::serve) does, until `ready` holds
    pub async fn wait_until(&mut self, mut ready: impl FnMut(&Manager) -> bool) {
        while !self.with(|m| ready(m)) {
            self.runtime
                .serve_until(tokio::time::sleep(Duration::from_millis(1)))
                .await;
        }
    }

    /// The symbol for `name`
    pub fn sym(&mut self, name: &str) -> Symbol {
        self.with(|m| m.interner.insert(name))
    }

    /// The symbols for `names`
    pub fn syms<const N: usize>(&mut self, names: [&str; N]) -> [Symbol; N] {
        self.with(|m| names.map(|name| m.interner.insert(name)))
    }

    /// The value stored for `service.member`, as propagation left it,
    /// without evaluating anything (unlike `lookup`)
    pub fn stored_value(&mut self, service: Symbol, member: Symbol) -> Value {
        self.with(|m| m.services[&service].vars[&member].value.clone())
    }

    pub async fn execute_action(
        &mut self,
        service: Symbol,
        stmts: &[ActionStmt],
    ) -> Result<(), EvalError> {
        let stmts = stmts.to_vec();
        self.run(|mut h| async move { h.execute_action(service, &stmts).await })
            .await
    }

    pub async fn execute_test_block(
        &mut self,
        service: Symbol,
        stmts: &[ActionStmt],
    ) -> Result<(), EvalError> {
        let stmts = stmts.to_vec();
        self.run(|mut h| async move { h.execute_test_block(service, &stmts).await })
            .await
    }

    pub async fn execute_statement(
        &mut self,
        service: Symbol,
        stmt: &ActionStmt,
        env: &mut Vec<(Symbol, Value)>,
        clock: &mut VClock,
    ) -> Result<Option<Value>, EvalError> {
        let (stmt, mut state) = (stmt.clone(), (env.clone(), clock.clone()));
        let (result, (new_env, new_clock)) = self
            .run(|mut h| async move {
                let (env, clock) = &mut state;
                let result = h.execute_statement(service, &stmt, env, clock).await;
                (result, state)
            })
            .await;
        (*env, *clock) = (new_env, new_clock);
        result
    }

    pub async fn lookup(
        &mut self,
        member: Symbol,
        service: Symbol,
        tid: Option<&TxnId>,
    ) -> Result<Value, EvalError> {
        let tid = tid.cloned();
        self.run(|mut h| async move { h.lookup(member, service, tid.as_ref()).await })
            .await
    }

    pub async fn create_service(
        &mut self,
        name: Symbol,
        decls: Vec<Decl>,
    ) -> Result<(), EvalError> {
        self.run(|mut h| async move { h.create_service(name, decls).await })
            .await
    }

    pub async fn execute_action_participant(
        &mut self,
        service: Symbol,
        stmts: &[ActionStmt],
        env: &[(Symbol, Value)],
        tid: TxnId,
    ) -> Result<(), EvalError> {
        let (stmts, env) = (stmts.to_vec(), env.to_vec());
        self.run(|mut h| async move {
            h.execute_action_participant(service, &stmts, &env, tid)
                .await
        })
        .await
    }

    pub async fn remote_read_participant(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: TxnId,
    ) -> Result<ReadEntry, EvalError> {
        self.run(|mut h| async move { h.remote_read_participant(service, member, tid).await })
            .await
    }

    pub async fn abort_participant(&mut self, tid: &TxnId) {
        let tid = tid.clone();
        self.run(|mut h| async move { h.abort_participant(&tid).await })
            .await
    }

    pub async fn commit_participant(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
    ) -> Result<(), EvalError> {
        let (tid, clock) = (tid.clone(), clock.clone());
        self.run(|mut h| async move { h.commit_participant(&tid, &clock).await })
            .await
    }

    pub async fn handle_lock_request(
        &mut self,
        txn_id: TxnId,
        services: HashMap<String, LockGroup>,
    ) -> Result<(), EvalError> {
        self.run(|mut h| async move { h.handle_lock_request(txn_id, services).await })
            .await
    }

    /// `update.poll`: apply a code update and wait for the first values of
    /// what it introduces. It runs as a task of the node's, which takes it:
    /// a wait dropped leaves it to finish there
    pub async fn poll_update(&mut self, mut update: Transaction) -> Result<(), EvalError> {
        self.run(|mut h| async move { update.poll(&mut h).await })
            .await
    }

    /// `update.apply`: apply a code update, returning what it introduces
    pub async fn apply_update(
        &mut self,
        mut update: Transaction,
    ) -> Result<Vec<(Symbol, Symbol)>, EvalError> {
        self.run(|mut h| async move { update.apply(&mut h).await })
            .await
    }

    /// Evaluate `expr` in `service`, outside any transaction
    pub async fn eval(
        &mut self,
        service: Symbol,
        expr: &Expr,
        env: &[(Symbol, Value)],
    ) -> Result<Value, EvalError> {
        let (expr, env) = (expr.clone(), env.to_vec());
        self.run(|mut handle| async move {
            let mut ctx = EvalContext {
                handle: &mut handle,
                service_name: service,
                txn: None,
            };
            eval(&expr, &env, &mut ctx).await
        })
        .await
    }
}

/// See [`TestNode::inbox`]
pub struct Inbox(RuntimeHandle);

impl Inbox {
    pub fn send(&self, event: NetworkEvent) -> Result<(), EvalError> {
        self.0.deliver(event)
    }
}

/// A network layer listening on an ephemeral port, with its dialable address
pub async fn listening() -> (NetworkActor, Address) {
    let mut net = NetworkActor::new(NodeType::Server).await.unwrap();
    let NetworkReply::ListenSuccess { addr } = net
        .handle_command(NetworkCommand::Listen {
            addr: Address::new("/ip4/127.0.0.1/tcp/0"),
        })
        .await
    else {
        panic!("listen failed")
    };
    let addr = Address::new(format!("{}/p2p/{}", addr.0, net.local_peer_id()));
    (net, addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record field in a service that also has an update is read from the
    /// record, and the update still runs. Unresolved, `r.v` reads a service `r`
    #[tokio::test]
    async fn start_runs_the_resolved_program() {
        let mut node = TestNode::new(
            "service s { var r = { v: 3 }; pub def x = r.v; } update s { var n = 4; }",
        )
        .await;
        let [s, x, n] = node.syms(["s", "x", "n"]);
        assert_eq!(node.stored_value(s, x), Value::Int { val: 3 });
        assert_eq!(node.stored_value(s, n), Value::Int { val: 4 });
    }
}
