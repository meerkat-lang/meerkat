//! A node for tests: a `Manager` reached only through `with` and the
//! operations below, never by reference, so tests already have the shape
//! #213's PR 4c needs when it moves the `Manager` behind a handle owned by a
//! persistent runtime. Then this module drives that runtime while an
//! operation is awaited, keeps tasks an operation leaves suspended alive
//! across calls, tears them down when the node is dropped, and still lets a
//! test inject inbox events in a fixed order. Tests that poll and drop an
//! operation's future to check its cleanup test the pre-4c mechanism and stay
//! on a bare `Manager`: after 4c, dropping a result does not cancel the work.

use crate::ast::{ActionStmt, Decl, Expr, Value};
use crate::net::LockGroup;
use crate::net::{Address, NetworkActor, NetworkCommand, NetworkEvent, NetworkReply, NodeType};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::{eval, EvalContext, EvalError};
use crate::runtime::parser::parse_string;
use crate::runtime::txn::{ReadEntry, TxnId, VClock};
use crate::runtime::update::Transaction;
use crate::runtime::{Manager, Node};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;

pub struct TestNode {
    manager: Manager,
}

impl TestNode {
    /// A node running `source` on `network`, if any, after the static checks
    /// the CLI runs, and from the program they resolve, as the CLI starts
    pub async fn start(source: &str, network: Option<NetworkActor>) -> Result<Self, String> {
        let mut node = Node::new();
        node.unified_ast = parse_string(source, &mut node.interner).map_err(|e| e.to_string())?;
        node.static_checks().map_err(|e| e.to_string())?;
        let ast = node.resolved_local_program();
        let manager = node
            .on_manager_startup(true, network, HashMap::new(), &ast)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self::from_manager(manager))
    }

    /// A node for a `Manager` a test set up itself, such as from a prepared
    /// `Node`. The test gives it up: from here on it reaches it only through
    /// the node
    pub fn from_manager(manager: Manager) -> Self {
        Self { manager }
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
        f(&mut self.manager)
    }

    /// Hand network reception to a `Runtime`, as the CLI does. Only once,
    /// and after any [`inbox`](Self::inbox)
    #[cfg(test)]
    pub(crate) fn attach_runtime(&mut self) {
        assert!(self.manager.inbox.is_none(), "runtime already attached");
        self.manager =
            crate::runtime::driver::Runtime::new(std::mem::take(&mut self.manager)).manager;
    }

    /// Reach `service` at the node listening on `address`
    pub fn import(&mut self, service: &str, address: &Address) {
        let symbol = self.sym(service);
        let address = Address::new(format!("{}/{service}", address.0));
        self.manager.remote_services.insert(symbol, address);
    }

    /// A sender for events the node receives as if from the network. See
    /// [`inbox`]. In this crate's tests, call it before `attach_runtime`
    pub fn inbox(&mut self) -> mpsc::UnboundedSender<NetworkEvent> {
        inbox(&mut self.manager)
    }

    /// Serve peers' requests, never returning: for a node a test does not
    /// drive, raced against one it does. Dropping it while a handler awaits,
    /// such as on an RPC, drops that handler and its reply: drop it only once
    /// what it serves has been answered. PR 4c's version must not lose
    /// suspended work when dropped
    pub async fn serve(&mut self) {
        loop {
            self.manager.serve_network_events().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Serve, as [`serve`](Self::serve) does, until `ready` holds
    pub async fn wait_until(&mut self, mut ready: impl FnMut(&Manager) -> bool) {
        while !ready(&self.manager) {
            self.manager.serve_network_events().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The symbol for `name`
    pub fn sym(&mut self, name: &str) -> Symbol {
        self.manager.interner.insert(name)
    }

    /// The symbols for `names`
    pub fn syms<const N: usize>(&mut self, names: [&str; N]) -> [Symbol; N] {
        names.map(|name| self.manager.interner.insert(name))
    }

    /// The value stored for `service.member`, as propagation left it,
    /// without evaluating anything (unlike `lookup`)
    pub fn stored_value(&self, service: Symbol, member: Symbol) -> Value {
        self.manager.services[&service].vars[&member].value.clone()
    }

    pub async fn execute_action(
        &mut self,
        service: Symbol,
        stmts: &[ActionStmt],
    ) -> Result<(), EvalError> {
        self.manager.execute_action(service, stmts).await
    }

    pub async fn execute_test_block(
        &mut self,
        service: Symbol,
        stmts: &[ActionStmt],
    ) -> Result<(), EvalError> {
        self.manager.execute_test_block(service, stmts).await
    }

    pub async fn execute_statement(
        &mut self,
        service: Symbol,
        stmt: &ActionStmt,
        env: &mut Vec<(Symbol, Value)>,
        clock: &mut VClock,
    ) -> Result<Option<Value>, EvalError> {
        self.manager
            .execute_statement(service, stmt, env, clock)
            .await
    }

    pub async fn lookup(
        &mut self,
        member: Symbol,
        service: Symbol,
        tid: Option<&TxnId>,
    ) -> Result<Value, EvalError> {
        self.manager.lookup(member, service, tid).await
    }

    pub async fn create_service(
        &mut self,
        name: Symbol,
        decls: Vec<Decl>,
    ) -> Result<(), EvalError> {
        self.manager.create_service(name, decls).await
    }

    pub async fn execute_action_participant(
        &mut self,
        service: Symbol,
        stmts: &[ActionStmt],
        env: &[(Symbol, Value)],
        tid: TxnId,
    ) -> Result<(), EvalError> {
        self.manager
            .execute_action_participant(service, stmts, env, tid)
            .await
    }

    pub async fn remote_read_participant(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: TxnId,
    ) -> Result<ReadEntry, EvalError> {
        self.manager
            .remote_read_participant(service, member, tid)
            .await
    }

    pub async fn abort_participant(&mut self, tid: &TxnId) {
        self.manager.abort_participant(tid).await
    }

    pub async fn commit_participant(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
    ) -> Result<(), EvalError> {
        self.manager.commit_participant(tid, clock).await
    }

    pub async fn handle_lock_request(
        &mut self,
        txn_id: TxnId,
        services: HashMap<String, LockGroup>,
    ) -> Result<(), EvalError> {
        self.manager.handle_lock_request(txn_id, services).await
    }

    /// `update.poll`: apply a code update and wait for the first values of
    /// what it introduces
    pub async fn poll_update(&mut self, update: &mut Transaction) -> Result<(), EvalError> {
        update.poll(&mut self.manager).await
    }

    /// `update.apply`: apply a code update, returning what it introduces
    pub async fn apply_update(
        &mut self,
        update: &mut Transaction,
    ) -> Result<Vec<(Symbol, Symbol)>, EvalError> {
        update.apply(&mut self.manager).await
    }

    /// Evaluate `expr` in `service`, outside any transaction
    pub async fn eval(
        &mut self,
        service: Symbol,
        expr: &Expr,
        env: &[(Symbol, Value)],
    ) -> Result<Value, EvalError> {
        let mut ctx = EvalContext {
            manager: &mut self.manager,
            service_name: service,
            txn: None,
        };
        eval(expr, env, &mut ctx).await
    }
}

/// Put a channel the test writes to in front of `manager`'s network inbox,
/// still forwarding everything the network receives. Each network message
/// travels on its own stream, so two messages can arrive in either order; a
/// test that needs a delivery enqueued before a reply injects it here first
pub(crate) fn inbox(manager: &mut Manager) -> mpsc::UnboundedSender<NetworkEvent> {
    assert!(
        manager.inbox.is_none(),
        "inject before attaching a runtime: it takes the network's receiver"
    );
    let (sender, receiver) = mpsc::unbounded_channel();
    let net = manager.network.as_mut().unwrap();
    let mut received = std::mem::replace(&mut net.event_rx, receiver);
    let forward = sender.clone();
    tokio::spawn(async move {
        while let Some(event) = received.recv().await {
            if forward.send(event).is_err() {
                break;
            }
        }
    });
    sender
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

    /// With an `update` in the source, static checks leave `unified_ast`
    /// unresolved, so a node must start from the resolved program, as the
    /// CLI does: unresolved, `r.v` reads a service `r`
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
