//! A node for tests: a `Manager` reached only through `with` and the
//! operations below, never by reference. #213's PR 4c moves the `Manager`
//! behind a handle owned by a persistent runtime; then only this module
//! changes, not the tests that use it.

use crate::ast::{ActionStmt, Decl, Value};
use crate::net::{Address, NetworkActor, NetworkCommand, NetworkReply, NodeType};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::EvalError;
use crate::runtime::parser::parse_string;
use crate::runtime::txn::{ReadEntry, TxnId, VClock};
use crate::runtime::{Manager, Node};
use std::collections::HashMap;

pub struct TestNode {
    manager: Manager,
}

impl TestNode {
    /// A node running `source` on `network`, if any, after the static checks
    /// the CLI runs
    pub async fn start(source: &str, network: Option<NetworkActor>) -> Result<Self, String> {
        let mut node = Node::new();
        node.unified_ast = parse_string(source, &mut node.interner).map_err(|e| e.to_string())?;
        node.static_checks().map_err(|e| e.to_string())?;
        let ast = node.unified_ast.clone();
        let manager = node
            .on_manager_startup(true, network, HashMap::new(), &ast)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self { manager })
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

    /// The symbol for `name`
    pub fn sym(&mut self, name: &str) -> Symbol {
        self.manager.interner.insert(name)
    }

    /// The symbols for `names`
    pub fn syms<const N: usize>(&mut self, names: [&str; N]) -> [Symbol; N] {
        names.map(|name| self.manager.interner.insert(name))
    }

    /// The value stored for `service.member`, as propagation left it
    pub fn value(&mut self, service: Symbol, member: Symbol) -> Value {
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
