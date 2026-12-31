//! This module implements the Node struct which owns the global
//! service type definitions, performs static validation checks,
//! and transitions to the runtime Manager

//! TODO: The intent of this module right now is to slowly migrate
//! from `Manager` to `Node` over time, as documented on GitHub under
//! Issue 106 "Meerkat Node and Program Representations"

use std::collections::HashMap;
use std::path::Path;

use libp2p::identity::Keypair;

use crate::error::{Error, Result};
use crate::net::network_layer::NetworkLayer;
use crate::net::types::MeerkatMessage;
use crate::net::{
    codec, Address, MessageId, NetworkActor, NetworkCommand, NetworkEvent, NetworkReply, NodeType,
};
use crate::runtime::ast::{apply_updates_to_ast, Stmt};
use crate::runtime::driver::Runtime;
use crate::runtime::graphs::effects;
use crate::runtime::imports::Imports;
use crate::runtime::interner::Interner;
use crate::runtime::limits::{IMPORT_POLL_INTERVAL_MS, IMPORT_RETRY_DELAY_MS};
use crate::runtime::tt::types::ServiceType;
use crate::runtime::{nameres, tt, Env, Manager};

/// Run the static checks before a program starts or is installed.
/// Verify unique service names, resolve names, check types, and ensure the
/// dependency graph is complete and acyclic. Return the program's typing
/// environment.
pub(crate) fn check_program(
    ast: &mut [Stmt],
) -> std::result::Result<Env<'static, ServiceType>, StaticError> {
    tt::check::check_unique_services(ast).map_err(StaticError::Types)?;
    nameres::resolve(ast).map_err(StaticError::Names)?;
    let mut types = Env::new(None);
    tt::check(ast, &mut types).map_err(|err| {
        use tt::check::Error::{RecursiveMemberNeedsAnnotation, RecursiveTypeInference};
        // An initializer can call a lambda immediately, even through another
        // member. An annotation would not fix a cycle of immediate reads.
        StaticError::Types(match err {
            RecursiveMemberNeedsAnnotation {
                service,
                member,
                cycle,
            } if !effects::reads_are_acyclic(ast, &cycle) => {
                RecursiveTypeInference { service, member }
            }
            other => other,
        })
    })?;
    effects::check(ast).map_err(StaticError::Effects)?;
    Ok(types)
}

/// The failure of one of the static checks
pub(crate) enum StaticError {
    Names(nameres::Error),
    Types(tt::check::Error),
    Effects(effects::Error),
}

impl StaticError {
    /// The failure as the user sees it, with the interned names resolved
    pub(crate) fn message(&self, interner: &Interner) -> String {
        match self {
            StaticError::Names(e) => e.message(interner),
            StaticError::Types(tt::check::Error::RecursiveTypeInference { service, member }) => {
                format!(
                    "type check error: dependency cycle detected at service '{}', member '{}'.",
                    interner.get(*service),
                    interner.get(*member)
                )
            }
            StaticError::Types(tt::check::Error::RecursiveMemberNeedsAnnotation { service, member, .. }) => format!(
                "type check error: cannot infer the type of recursive member '{}' in service '{}'. Please add a type annotation.",
                interner.get(*member),
                interner.get(*service)
            ),
            StaticError::Types(tt::check::Error::UnboundVariable(s)) => {
                format!(
                    "type check error: unbound variable: '{}'.",
                    interner.get(*s)
                )
            }
            StaticError::Types(tt::check::Error::UnknownUpdateTarget(service)) => format!(
                "Target service '{}' for update not found",
                interner.get(*service)
            ),
            StaticError::Types(tt::check::Error::DuplicateService(service)) => format!(
                "type check error: service '{}' is declared more than once.",
                interner.get(*service)
            ),
            StaticError::Types(tt::check::Error::DuplicateMember { service, member }) => format!(
                "type check error: duplicate member '{}' in service '{}'.",
                interner.get(*member),
                interner.get(*service)
            ),
            StaticError::Types(tt::check::Error::TypeMismatch { expected, found }) => format!(
                "type check error: type mismatch: expected {}, found {}.",
                expected.display(interner),
                found.display(interner)
            ),
            StaticError::Types(tt::check::Error::CannotInferType) => {
                "type check error: cannot infer type.".to_string()
            }
            StaticError::Types(tt::check::Error::DepthLimitExceeded) => {
                "type check error: depth limit exceeded.".to_string()
            }
            StaticError::Types(tt::check::Error::InvalidTupleArity) => {
                "type check error: invalid tuple arity.".to_string()
            }
            StaticError::Types(tt::check::Error::InvalidInsertRow { table, reason }) => format!(
                "type check error: insert into table '{}': {}.",
                interner.get(*table),
                reason.render(&|s| interner.get(s).to_string())
            ),
            StaticError::Types(tt::check::Error::NotAFunction) => {
                "type check error: not a function.".to_string()
            }
            StaticError::Types(tt::check::Error::AssignToDef { service, member }) => format!(
                "type check error: cannot assign to def '{}' in service '{}'.",
                interner.get(*member),
                interner.get(*service)
            ),
            StaticError::Types(tt::check::Error::AssignToNonMember { service, name }) => format!(
                "type check error: cannot assign to '{}': it is not a var of service '{}'.",
                interner.get(*name),
                interner.get(*service)
            ),
            StaticError::Types(tt::check::Error::MixedNamedAndPositional) => {
                "type check error: a brace literal cannot mix named and positional values."
                    .to_string()
            }
            // Ends a sentence, as the type checker's cycle text does
            StaticError::Effects(e @ effects::Error::Cycle { .. }) => {
                format!("type check error: {}.", e.message(interner))
            }
            StaticError::Effects(e) => format!("type check error: {}", e.message(interner)),
        }
    }
}

/// Local program for a file that has `update` or `atomic` statements.
///
/// `services` holds the resolved service declarations from before any update.
/// Startup runs the updates itself, so the declarations it executes must not
/// already contain them. `checked` holds the resolved top-level statements
/// (tests, watches and actions); those that belong to the import prefix come
/// first, and `imported` skips them.
fn with_resolved_statements(
    local: &[Stmt],
    services: &[Stmt],
    checked: &[Stmt],
    imported: usize,
) -> Vec<Stmt> {
    let mut services_by_name = HashMap::new();
    for stmt in services {
        if let Stmt::Service { name, .. } = stmt {
            services_by_name.insert(*name, stmt.clone());
        }
    }
    let mut top_level = checked
        .iter()
        .filter(|stmt| is_top_level(stmt))
        .skip(imported);
    local
        .iter()
        .map(|stmt| match stmt {
            Stmt::Service { name, .. } => services_by_name
                .get(name)
                .expect("resolved service")
                .clone(),
            _ if is_top_level(stmt) => top_level.next().expect("resolved statement").clone(),
            _ => stmt.clone(),
        })
        .collect()
}

/// Whether `stmt` is a test, watch or action: what static checks resolve
/// against the program after its updates
fn is_top_level(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Test { .. } | Stmt::Watch { .. } | Stmt::ActionStmt(_)
    )
}

/// Copy the resolved pre-update services back into `unified_ast`.
///
/// Imported services are instantiated from `unified_ast`, not from the local
/// program. Name resolution rewrote `resolved`, a copy, so without this copy
/// an import is still the unresolved declaration. Update statements are left
/// where they are.
fn install_resolved_services(unified_ast: &mut [Stmt], resolved: &[Stmt]) {
    let resolved_services: HashMap<_, _> = resolved
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::Service { name, .. } => Some((*name, stmt)),
            _ => None,
        })
        .collect();
    for stmt in unified_ast {
        if let Stmt::Service { name, .. } = stmt {
            if let Some(resolved) = resolved_services.get(name) {
                *stmt = (*resolved).clone();
            }
        }
    }
}

/// Root manager for executing a Meerkat node
pub struct Node {
    /// Local services registered on this node
    pub local_services: Env<'static, ServiceType>,
    /// Imported services referenced by this node
    pub imported_services: Env<'static, ServiceType>,
    /// Unified program statements AST
    pub unified_ast: Vec<Stmt>,
    /// Leading import statements in `unified_ast`. The tail is the local program.
    imported_len: usize,
    /// Local program to run when the file has `update` or `atomic`.
    /// `None` means that program is the tail of `unified_ast`.
    resolved_local: Option<Vec<Stmt>>,
    /// Statements of the imports read from local disk, in dependency order.
    /// Startup runs them before the program's own; a network-fetched module
    /// is its peer's program, so it is left out. See `Imports::finalize`.
    pub local_imports: Vec<Stmt>,
    /// Services a peer serves because a network-fetched module declares them.
    /// Service name to serving URL, in the same shape as the `-i` map, which
    /// it is merged into at startup. See `Imports::remote_service_owners`.
    pub discovered_remote_services: HashMap<String, String>,
    /// Process string interner
    pub interner: Interner,
}

impl Node {
    /// Create a new empty Node representing the process context
    ///
    /// Returns:
    ///   `Self`: Initialized Node instance
    pub fn new() -> Self {
        Node {
            local_services: Env::new(None),
            imported_services: Env::new(None),
            unified_ast: Vec::new(),
            imported_len: 0,
            resolved_local: None,
            local_imports: Vec::new(),
            discovered_remote_services: HashMap::new(),
            interner: Interner::new(),
        }
    }

    /// Load parsed statements from a file path
    ///
    /// Args:
    ///   `path` (`&str`): The file path to parse
    ///
    /// Returns:
    ///   `Result<Vec<Stmt>>`: Parsed statements or an error
    ///
    /// Errors:
    ///   `Error`: If file parsing fails
    pub fn load_file(&mut self, path: &str) -> Result<Vec<Stmt>> {
        crate::runtime::parser::parse_file(path, &mut self.interner)
            .map_err(|e| Error::Message(e.to_string()))
    }

    /// Sends `msg` to `addr` over `net`, returning its message ID
    fn send_message(net: &NetworkActor, addr: Address, msg: MeerkatMessage) -> Result<MessageId> {
        net.send_message(addr, msg)
            .map_err(|e| Error::Message(format!("Send failed: {}", e)))
    }

    /// Sends `cmd` over `net` and registers resulting message ID with `imports`
    ///
    /// Args:
    ///   `net` (`&NetworkActor`): Active network actor
    ///   `imports` (`&mut Imports`): Import tracker instance
    ///   `cmd` (`NetworkCommand`): Command to send
    ///   `service_name` (`String`): Target service name
    ///   `target_url` (`String`): Target service multiaddress
    ///
    /// Returns:
    ///   `Result<()>`: Ok if message sent and registered, or error
    ///
    /// Errors:
    ///   `Error`: If sending fails or `cmd` is not a `SendMessage`
    fn send_and_register(
        net: &NetworkActor,
        imports: &mut Imports<'_>,
        cmd: NetworkCommand,
        service_name: String,
        target_url: String,
        retry_count: u8,
    ) -> Result<()> {
        match cmd {
            NetworkCommand::SendMessage { addr, msg } => {
                let msg_id = Self::send_message(net, addr, msg)?;
                imports.register_sent_command(msg_id, service_name, target_url, retry_count);
                Ok(())
            }
            _ => Err(Error::Message(
                "Unexpected non-SendMessage command for import registration".to_string(),
            )),
        }
    }

    /// Orchestrates the network boot sequence and resolves imports
    ///
    /// Args:
    ///   `file` (`&str`): Root program `.mkt` file path
    ///   `remote_url_map` (`HashMap<String, String>`): Remote URLs
    ///   `identity` (`Option<Keypair>`): Optional network identity
    ///
    /// Initialize a server network actor listening on IP loopback
    ///
    /// Args:
    ///   `identity` (`Option<Keypair>`): Keypair for stable Peer ID
    ///
    /// Returns:
    ///   `Result<(NetworkActor, String)>`: Active actor and multiaddress
    ///
    /// Errors:
    ///   `Error`: If network creation or listener command fails
    /// Initialize a server network actor listening on IP loopback
    ///
    /// Args:
    ///   `identity` (`Option<Keypair>`): Keypair for stable Peer ID
    ///
    /// Returns:
    ///   `Result<(NetworkActor, String)>`: Active actor and multiaddress
    ///
    /// Errors:
    ///   `Error`: If network creation or listener command fails
    async fn init_network(&mut self, identity: Option<Keypair>) -> Result<(NetworkActor, String)> {
        let mut net = NetworkActor::new_with_identity(NodeType::Server, identity)
            .await
            .map_err(|e| Error::Message(e.to_string()))?;

        let peer_id = net.local_peer_id();
        let listen_cmd = NetworkCommand::Listen {
            addr: Address::new("/ip4/127.0.0.1/tcp/0"),
        };
        let reply = net.handle_command(listen_cmd).await;
        let my_addr = match reply {
            NetworkReply::ListenSuccess { addr } => format!("{}/p2p/{}", addr.0, peer_id),
            NetworkReply::Failure(e) => {
                return Err(Error::Message(format!("Failed to listen: {}", e)));
            }
            NetworkReply::MessageSent { .. } | NetworkReply::LocalAddresses { .. } => {
                return Err(Error::Message(
                    "Unexpected reply from Listen command".to_string(),
                ));
            }
        };

        Ok((net, my_addr))
    }

    /// Resolve local disk service imports into AST statements
    ///
    /// Args:
    ///   `base_ast` (`&[Stmt]`): Root program statements
    ///   `base_dir` (`&Path`): Directory containing local files
    ///
    /// Returns:
    ///   `Result<Vec<Stmt>>`: Imported AST statements
    ///
    /// Errors:
    ///   `Error`: If local file reading or parsing fails
    fn resolve_local_imports(&mut self, base_ast: &[Stmt], base_dir: &Path) -> Result<Vec<Stmt>> {
        let (imports, _) =
            Imports::new(&mut self.interner, HashMap::new(), base_ast, base_dir, "")?;
        // Always empty here, since this node serves what it reads from its
        // own disk. Assigned anyway so that a `Node` reused for a second
        // program does not keep the first one's peers and register this
        // import at a stale one.
        self.discovered_remote_services = imports.remote_service_owners();
        let (stmts, local_imports) = imports.finalize()?;
        self.local_imports = local_imports;
        Ok(stmts)
    }

    /// Drive P2P network import resolution loop over an active network actor
    ///
    /// Args:
    ///   `base_ast` (`&[Stmt]`): Root program statements
    ///   `base_dir` (`&Path`): Directory containing local files
    ///   `remote_url_map` (`HashMap<String, String>`): Service URL map
    ///   `my_addr` (`&str`): Canonical listening multiaddress
    ///   `net` (`&mut NetworkActor`): Active network actor
    ///
    /// Events it receives but does not handle stay queued on `net`, in order,
    /// for whoever receives from it next: the `Manager`, when `net` is handed
    /// to it, as on the server path. A throwaway actor created only to resolve
    /// imports (`resolve_imports_with_net` with no network) is dropped with its
    /// queue. Nothing for the runtime can arrive there: its address reaches
    /// only the import servers, and the runtime later listens on its own.
    ///
    /// Returns:
    ///   `Result<Vec<Stmt>>`: Imported statements
    ///
    /// Errors:
    ///   `Error`: If network fetching or parsing fails
    async fn fetch_network_imports(
        &mut self,
        base_ast: &[Stmt],
        base_dir: &Path,
        remote_url_map: HashMap<String, String>,
        my_addr: &str,
        net: &mut NetworkActor,
    ) -> Result<Vec<Stmt>> {
        let (mut imports, initial_cmds) = Imports::new(
            &mut self.interner,
            remote_url_map,
            base_ast,
            base_dir,
            my_addr,
        )?;

        let mut buffered_events = Vec::new();

        for (cmd, service_name, target_url, retry_count) in initial_cmds {
            Self::send_and_register(
                net,
                &mut imports,
                cmd,
                service_name,
                target_url,
                retry_count,
            )?;
        }

        while !imports.is_done() {
            if let Some(event) = net.try_recv_event() {
                match event {
                    NetworkEvent::MessageReceived { peer, msg } => match msg {
                        MeerkatMessage::ServiceCodeResponse {
                            request_id,
                            source,
                            path,
                        } => {
                            let new_cmds =
                                imports.on_code_response(request_id, &path, &source, base_dir)?;
                            for (cmd, s_name, t_url, retry) in new_cmds {
                                Self::send_and_register(
                                    net,
                                    &mut imports,
                                    cmd,
                                    s_name,
                                    t_url,
                                    retry,
                                )?;
                            }
                        }
                        MeerkatMessage::ServiceCodeRequest {
                            request_id,
                            path,
                            reply_to,
                        } => {
                            let response =
                                codec::serve_service_code(request_id, path, &reply_to, base_dir);
                            Self::send_message(net, Address::new(&reply_to), response)?;
                        }
                        MeerkatMessage::ServiceCodeError { request_id, error } => {
                            imports.on_code_error(request_id, &error)?;
                        }
                        _ => {
                            buffered_events.push(NetworkEvent::MessageReceived { peer, msg });
                        }
                    },
                    NetworkEvent::SendFailed { msg_id, error } => {
                        if let Some((cmd, s_name, t_url, retry)) =
                            imports.on_send_failure(msg_id, &format!("{:?}", error))?
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                IMPORT_RETRY_DELAY_MS,
                            ))
                            .await;
                            Self::send_and_register(net, &mut imports, cmd, s_name, t_url, retry)?;
                        }
                    }
                    NetworkEvent::PeerConnected { peer: _ } => {
                        buffered_events.push(event);
                    }
                    NetworkEvent::PeerDisconnected { peer: _ } => {
                        buffered_events.push(event);
                    }
                }
            } else {
                let retry_cmds = imports.poll_timeouts()?;
                for (cmd, s_name, t_url, retry) in retry_cmds {
                    Self::send_and_register(net, &mut imports, cmd, s_name, t_url, retry)?;
                }
                tokio::time::sleep(std::time::Duration::from_millis(IMPORT_POLL_INTERVAL_MS)).await;
            }
        }

        net.requeue(buffered_events);
        // Before `finalize`, which consumes the state machine.
        let owners = imports.remote_service_owners();
        let (stmts, local_imports) = imports.finalize()?;
        self.discovered_remote_services = owners;
        self.local_imports = local_imports;
        Ok(stmts)
    }

    /// Assemble `unified_ast` from a program and its resolved imports.
    ///
    /// Imported services come first. `tt::check` walks the unified AST in order
    /// and tracks initialized members in a single flat set, so a member is only
    /// usable once its declaration has been checked. A program depends on what
    /// it imports, never the reverse, so imports-first is the order the checker
    /// needs; `Imports::finalize` has already ordered the imports among
    /// themselves. Both entry points that build a unified AST go through here,
    /// so neither can drift back to appending imports last.
    fn set_unified_ast(&mut self, local_prog: &[Stmt], imported_ast: Vec<Stmt>) {
        self.imported_len = imported_ast.len();
        self.unified_ast = imported_ast;
        self.unified_ast.extend_from_slice(local_prog);
    }

    /// The local program a loaded file runs.
    ///
    /// This stays separate from `unified_ast`: it is what marks a service as
    /// locally declared. With no `update` or `atomic`, it is the tail of
    /// `unified_ast` after `static_checks`. With them, that tail no longer
    /// lines up. The services are the resolved declarations from before any
    /// update, because startup runs the updates itself. The tests, watches and
    /// actions are resolved against the program after the updates. The update
    /// statements keep their original positions, as parsed; the code update
    /// that runs each resolves it.
    pub fn resolved_local_program(&self) -> Vec<Stmt> {
        match &self.resolved_local {
            Some(prog) => prog.clone(),
            None => self.unified_ast[self.imported_len..].to_vec(),
        }
    }

    /// Orchestrates the network boot sequence and resolves imports
    ///
    /// Args:
    ///   `file` (`&str`): Root program `.mkt` file path
    ///   `remote_url_map` (`HashMap<String, String>`): Remote URLs
    ///   `identity` (`Option<Keypair>`): Optional network identity
    ///
    /// Returns:
    ///   `Result<(Option<NetworkActor>, Vec<Stmt>)>`: The network actor, with
    ///   any events received during import resolution still queued on it, and
    ///   the local program
    ///
    /// Errors:
    ///   `Error`: If dependency fetching or static checks fail
    pub async fn on_node_startup(
        &mut self,
        file: &str,
        remote_url_map: HashMap<String, String>,
        identity: Option<Keypair>,
    ) -> Result<(Option<NetworkActor>, Vec<Stmt>)> {
        let local_prog = self.load_file(file)?;
        let base_dir = Path::new(file).parent().unwrap_or_else(|| Path::new("."));

        let mut opt_net = None;

        let imported_ast = if (!remote_url_map.is_empty()) || (identity.is_some()) {
            let (mut net, my_addr) = self.init_network(identity).await?;
            let stmts = self
                .fetch_network_imports(&local_prog, base_dir, remote_url_map, &my_addr, &mut net)
                .await?;
            opt_net = Some(net);
            stmts
        } else {
            self.resolve_local_imports(&local_prog, base_dir)?
        };

        self.set_unified_ast(&local_prog, imported_ast);

        self.static_checks()?;

        Ok((opt_net, self.resolved_local_program()))
    }

    /// Resolve local disk and remote P2P dependencies into unified AST
    ///
    /// Args:
    ///   `file` (`&str`): Root program entrypoint path
    ///   `remote_url_map` (`HashMap<String, String>`): Service map
    ///
    /// Returns:
    ///   `Result<&mut Self>`: Reference to Self for method chaining
    ///
    /// Errors:
    ///   `Error`: If local reading or P2P import fetching fails
    pub async fn resolve_imports(
        &mut self,
        file: &str,
        remote_url_map: HashMap<String, String>,
    ) -> Result<&mut Self> {
        self.resolve_imports_with_net(file, remote_url_map, None, None)
            .await
    }

    /// Resolve local disk and remote P2P dependencies into unified AST with
    /// an optional pre-initialized network actor
    ///
    /// Args:
    ///   `file` (`&str`): Root program entrypoint path
    ///   `remote_url_map` (`HashMap<String, String>`): Service map
    ///   `provided_net` (`Option<&mut NetworkActor>`): Optional network actor
    ///   `provided_addr` (`Option<&str>`): Optional bound multiaddress
    ///
    /// Returns:
    ///   `Result<&mut Self>`: Reference to Self for method chaining
    ///
    /// Errors:
    ///   `Error`: If local reading or P2P import fetching fails
    pub async fn resolve_imports_with_net(
        &mut self,
        file: &str,
        remote_url_map: HashMap<String, String>,
        provided_net: Option<&mut NetworkActor>,
        provided_addr: Option<&str>,
    ) -> Result<&mut Self> {
        debug_assert!(!file.is_empty(), "file path must not be empty");
        let local_prog = self.load_file(file)?;
        let base_dir = Path::new(file).parent().unwrap_or_else(|| Path::new("."));

        let imported_ast = if remote_url_map.is_empty() {
            self.resolve_local_imports(&local_prog, base_dir)?
        } else if let (Some(net), Some(addr)) = (provided_net, provided_addr) {
            self.fetch_network_imports(&local_prog, base_dir, remote_url_map, addr, net)
                .await?
        } else {
            let (mut net, my_addr) = self.init_network(None).await?;
            self.fetch_network_imports(&local_prog, base_dir, remote_url_map, &my_addr, &mut net)
                .await?
        };

        self.set_unified_ast(&local_prog, imported_ast);
        Ok(self)
    }

    /// Add the peers discovered during import resolution to an `-i` map
    ///
    /// A module fetched from a peer is that peer's own program, so the peer
    /// serves every service the module declares -- including siblings that no
    /// `-i` flag named. Without this they look local and are instantiated here
    /// as divergent copies. See `Imports::remote_service_owners`.
    ///
    /// An explicit `-i` flag wins: it is what the user actually asked for.
    ///
    /// Args:
    ///   `remote_url_map` (`&mut HashMap<String, String>`): Map to extend
    pub fn merge_discovered_remote_services(&self, remote_url_map: &mut HashMap<String, String>) {
        for (svc, url) in &self.discovered_remote_services {
            remote_url_map
                .entry(svc.clone())
                .or_insert_with(|| url.clone());
        }
    }

    /// Consume the Node and start a runtime for it, its imports and
    /// declarations run
    ///
    /// Args:
    ///   `local` (`bool`): Whether running in local mode
    ///   `network` (`Option<NetworkActor>`): Network actor
    ///   `remote_url_map` (`HashMap<String, String>`): Service map
    ///   `local_ast` (`&[Stmt]`): Local program AST
    ///
    /// Returns:
    ///   `Result<Runtime>`: The runtime, not yet running
    ///
    /// Errors:
    ///   `Error`: If service instantiation fails
    pub async fn on_runtime_startup(
        self,
        local: bool,
        network: Option<NetworkActor>,
        remote_url_map: HashMap<String, String>,
        local_ast: &[Stmt],
    ) -> Result<Runtime> {
        let mut remote_url_map = remote_url_map;
        self.merge_discovered_remote_services(&mut remote_url_map);

        let mut manager = Manager::new(self.interner);
        manager.local = local;
        manager.network = network;
        // Service IDs created below must carry the same dialable address the
        // node uses for replies. The CLI records it before startup; do the
        // same here for network-backed runtimes such as TestNode.
        let local_address = manager.local_reply_addr();
        if !local_address.is_empty() {
            manager.set_local_address(local_address);
        }
        manager.install_unified_ast(self.unified_ast);
        let mut runtime = Runtime::new(manager);
        let mut handle = runtime.fork();
        let imports = self.local_imports;
        runtime
            .serve_until(async move {
                // Register the `-i` remotes and run every locally resolved
                // import, before the loop below creates this program's own
                // services: a service may read an import, and
                // `create_service` resolves that read immediately.
                //
                // `local_ast`, not `self.unified_ast`, is what marks a service
                // as locally declared. The unified AST also holds the resolved
                // bodies of imported services, so a local set taken from it
                // would treat every import as locally declared -- skipping its
                // `-i` flag, and leaving it to the loop below, which never
                // sees it.
                handle
                    .register_and_instantiate_imports(&imports, local_ast, &remote_url_map)
                    .await
                    .map_err(|e| Error::Message(format!("Import service error: {}", e)))?;
                for stmt in local_ast {
                    handle.run_declaration(stmt).await.map_err(Error::Message)?;
                }
                Ok::<_, Error>(())
            })
            .await?;
        Ok(runtime)
    }

    /// Perform static analysis checks across the unified AST
    ///
    /// Validates name resolution, types, and reactive dependencies. For
    /// programs containing sequential updates or atomic update blocks,
    /// verifies intermediate service states incrementally at each atomic
    /// transaction boundary and evaluates top-level statements against
    /// the final accumulated AST.
    ///
    /// Returns:
    ///   `Result<()>`: Ok if static checks pass, or error
    ///
    /// Errors:
    ///   `Error`: If name resolution or type checking fails
    pub fn static_checks(&mut self) -> Result<()> {
        self.resolved_local = None;
        let mut service_ast: Vec<Stmt> = Vec::new();
        let mut top_level_stmts: Vec<Stmt> = Vec::new();
        let mut update_batches: Vec<Vec<Stmt>> = Vec::new();

        for stmt in &self.unified_ast {
            match stmt {
                Stmt::Service { .. } | Stmt::Import { .. } | Stmt::Connect { .. } => {
                    service_ast.push(stmt.clone());
                }
                Stmt::Watch { .. } | Stmt::ActionStmt(_) | Stmt::Test { .. } => {
                    top_level_stmts.push(stmt.clone());
                }
                Stmt::Update { .. } => {
                    update_batches.push(vec![stmt.clone()]);
                }
                Stmt::Atomic { updates } => {
                    if !updates.is_empty() {
                        update_batches.push(updates.clone());
                    }
                }
            }
        }

        if update_batches.is_empty() {
            self.local_services =
                check_program(&mut self.unified_ast).map_err(|e| self.format_static_error(e))?;
            return Ok(());
        }

        // Initial validation of base service declarations
        check_program(&mut service_ast).map_err(|e| self.format_static_error(e))?;
        // Startup runs each update at its original position, so both the root
        // and any imported service must be created from this resolved copy.
        // `service_ast` below is the post-update copy used only for checking.
        let base_services = service_ast.clone();
        install_resolved_services(&mut self.unified_ast, &base_services);

        let last_batch = update_batches.pop().unwrap();

        // Process (n - 1) intermediate atomic batches
        for batch in update_batches {
            service_ast = apply_updates_to_ast(&service_ast, &batch).map_err(|sym| {
                Error::Message(format!(
                    "Target service '{}' for update not found",
                    self.interner.get(sym)
                ))
            })?;

            check_program(&mut service_ast).map_err(|e| self.format_static_error(e))?;
        }

        // Process final atomic transaction batch
        service_ast = apply_updates_to_ast(&service_ast, &last_batch).map_err(|sym| {
            Error::Message(format!(
                "Target service '{}' for update not found",
                self.interner.get(sym)
            ))
        })?;

        let mut final_ast = service_ast;
        final_ast.extend(top_level_stmts);

        self.local_services =
            check_program(&mut final_ast).map_err(|e| self.format_static_error(e))?;
        // Validate future updates without installing their declarations.
        // The runtime transaction installs each update only after evaluation.
        // Services come from the pre-update copy; tests, watches and actions
        // come from `final_ast`, which is resolved against the program after
        // the updates. The update statements stay where they are.
        let imported = self.unified_ast[..self.imported_len]
            .iter()
            .filter(|stmt| is_top_level(stmt))
            .count();
        self.resolved_local = Some(with_resolved_statements(
            &self.unified_ast[self.imported_len..],
            &base_services,
            &final_ast,
            imported,
        ));

        Ok(())
    }

    /// Render a failed static check as the user sees it
    fn format_static_error(&self, err: StaticError) -> Error {
        Error::Message(err.message(&self.interner))
    }

    /// Perform static analysis checks on external program statements
    ///
    /// Args:
    ///   `program` (`&'a [Stmt]`): Statements slice
    ///
    /// Returns:
    ///   `Result<()>`: Ok if checks pass, or error
    ///
    /// Errors:
    ///   `Error`: If name resolution or type checking fails
    /// Perform static analysis checks on a root program entrypoint,
    /// resolving local disk and remote P2P imports prior to checks
    ///
    /// Args:
    ///   `file` (`&str`): Root program entrypoint path
    ///   `remote_url_map` (`&HashMap<String, String>`): Service map
    ///
    /// Returns:
    ///   `Result<()>`: Ok if static checks pass, or error
    ///
    /// Errors:
    ///   `Error`: If parsing, import resolution, or static checks fail
    pub async fn run_static_checks_with_imports(
        &mut self,
        file: &str,
        remote_url_map: &HashMap<String, String>,
    ) -> Result<()> {
        let _ = self
            .on_node_startup(file, remote_url_map.clone(), None)
            .await?;
        Ok(())
    }

    pub fn run_static_checks(&mut self, program: &[Stmt]) -> Result<()> {
        self.unified_ast = program.to_vec();
        self.imported_len = 0;
        // `program` resolves no imports, so none from an earlier resolution
        // may run with it.
        self.local_imports.clear();
        self.static_checks()
    }

    /// Start the runtime manager consuming this Node
    ///
    /// Returns:
    ///   `Manager`: The running manager instance
    pub fn start(self) -> Manager {
        Manager::new(self.interner)
    }
}

impl Default for Node {
    /// Create a new empty Node representing the process context
    ///
    /// Returns:
    ///   `Self`: Default empty Node instance
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ActionStmt, BinOp, Decl, Expr, Value};
    use crate::runtime::parser::parse_string;
    use crate::runtime::testing::TestNode;
    use crate::runtime::tt::{RecordType, Type};

    /// Start `source` the way the CLI does: static checks, then the program
    /// those checks resolved.
    async fn started(source: &str) -> TestNode {
        TestNode::new(source).await
    }

    /// Start `main` with `helper` as a locally resolved import.
    async fn started_with_import(helper: &str, main: &str) -> (TestNode, Vec<Stmt>) {
        let mut node = Node::new();
        let helper_stmts = parse_string(helper, &mut node.interner).expect("helper parses");
        let main_stmts = parse_string(main, &mut node.interner).expect("main parses");
        node.local_imports = helper_stmts.clone();
        node.set_unified_ast(&main_stmts, helper_stmts);
        node.static_checks().expect("static checks");
        let local = node.resolved_local_program();
        let runtime = node
            .on_runtime_startup(true, None, HashMap::new(), &local)
            .await
            .expect("startup");
        (TestNode::from_runtime(runtime), local)
    }

    fn stored_int(node: &mut TestNode, service: &str, member: &str) -> i32 {
        let [service, member] = node.syms([service, member]);
        match node.stored_value(service, member) {
            Value::Int { val } => val,
            other => panic!("expected an int, got {other:?}"),
        }
    }

    /// The third registration path must refuse a colliding `-i` flag too.
    ///
    /// `run_server` and `run_client` both go through
    /// `Manager::register_remote_services`, but so does `on_runtime_startup`,
    /// which is the path the test harnesses use. A copy of the guard in the
    /// binary alone would leave this one registering a locally declared
    /// service as remote, where `lookup` prefers it over the local copy.
    #[tokio::test]
    async fn on_runtime_startup_skips_locally_declared_services() {
        let mut node = Node::new();
        let s2 = node.interner.insert("s2");
        let local_ast = vec![Stmt::Service {
            name: s2,
            decls: vec![Decl::VarDecl {
                name: node.interner.insert("x"),
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 0 },
                },
            }],
        }];
        node.unified_ast = local_ast.clone();

        let mut urls = HashMap::new();
        urls.insert("s2".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

        let mut runtime = node
            .on_runtime_startup(true, None, urls, &local_ast)
            .await
            .expect("startup succeeds");
        runtime.with(|manager| {
            assert!(
                !manager.remote_services.contains_key(&s2),
                "a locally declared service must never be registered as remote"
            );
            assert!(
                manager.services.contains_key(&s2),
                "and it must still be served locally"
            );
        });
    }

    /// A locally resolved import must be instantiated before the program's own
    /// services, on this path too.
    ///
    /// This is the shape `on_node_startup` produces: `unified_ast` holds the
    /// imported modules ahead of the root program, `local_imports` the modules
    /// read from disk, and the `local_ast` handed back names only the root
    /// program's own services. Creating `app` without having created the
    /// `dep` it reads fails with `ServiceNotFound`.
    #[tokio::test]
    async fn on_runtime_startup_instantiates_locally_resolved_imports() {
        let mut node = Node::new();
        let dep = node.interner.insert("dep");
        let app = node.interner.insert("app");
        let x = node.interner.insert("x");
        let y = node.interner.insert("y");

        let dep_stmt = Stmt::Service {
            name: dep,
            decls: vec![Decl::VarDecl {
                name: x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            }],
        };
        let app_stmt = Stmt::Service {
            name: app,
            decls: vec![Decl::DefDecl {
                name: y,
                ty: None,
                val: Expr::ServiceAccess {
                    service: dep,
                    member: x,
                },
                is_pub: false,
            }],
        };

        let local_ast = vec![app_stmt.clone()];
        node.local_imports = vec![dep_stmt.clone()];
        node.unified_ast = vec![dep_stmt, app_stmt];

        let mut runtime = node
            .on_runtime_startup(true, None, HashMap::new(), &local_ast)
            .await
            .expect("startup succeeds");
        runtime.with(|manager| {
            assert!(
                manager.services.contains_key(&dep),
                "the imported service must be instantiated"
            );
            assert!(manager.services.contains_key(&app));
        });
    }

    /// With an update in the file, watches and actions are still the resolved
    /// statements, each its own: the import's top-level statement comes first
    /// in the checked program and is skipped.
    #[tokio::test]
    async fn local_program_with_updates_runs_resolved_watches_and_actions() {
        let (mut node, local) = started_with_import(
            "service h { var r = {a: 1}; } let i = h.r.a;",
            "service s { var r = {a: 2}; }
             update s { var y = 3; }
             watch s.y;
             let k = s.r.a;",
        )
        .await;
        let [s, r, a, y] = node.syms(["s", "r", "a", "y"]);
        let read = |service, member| Expr::ServiceAccess { service, member };
        assert!(matches!(&local[..], [
            Stmt::Service { .. },
            Stmt::Update { .. },
            Stmt::Watch { expr },
            Stmt::ActionStmt(ActionStmt::Let { expr: Expr::FieldAccess { record, field }, .. }),
        ] if *expr == read(s, y) && **record == read(s, r) && *field == a));
    }

    /// An update initializer runs against the service as it stands at that
    /// update, not against the service with every later update already applied.
    #[tokio::test]
    async fn startup_runs_sequential_updates_on_the_original_service() {
        let mut manager = started(
            "service s { var x = 1; }
             update s { var y = x + 10; }
             update s { var x = 5; }",
        )
        .await;
        assert_eq!(stored_int(&mut manager, "s", "y"), 11);
        assert_eq!(stored_int(&mut manager, "s", "x"), 5);
    }

    /// An atomic block is one transaction at its original position. Its first
    /// update still sees the service from before the block.
    #[tokio::test]
    async fn startup_runs_an_atomic_block_on_the_original_service() {
        let mut manager = started(
            "service s { var x = 1; }
             atomic {
                 update s { var y = x + 10; }
                 update s { var x = 5; }
             }",
        )
        .await;
        assert_eq!(stored_int(&mut manager, "s", "y"), 11);
        assert_eq!(stored_int(&mut manager, "s", "x"), 5);
    }

    /// An imported service is created from its resolved declaration. An update
    /// in the importing file must not leave the import unresolved, and the
    /// import's own updates run once, in order.
    #[tokio::test]
    async fn startup_resolves_an_imported_service_and_runs_its_updates_once() {
        let helper = "service helper {
                var total = 0;
                var x = 1;
                var r = {a: 1};
                pub def act = action { total = total + r.a; };
             }
             update helper { var y = x + 10; }
             update helper { var x = 5; }";
        let main = "import helper
             service app { var n = 0; }
             update app { var n = 1; }
             @test(helper) { do act; assert(total == 1); }";
        let (mut manager, local) = started_with_import(helper, main).await;

        let (service, stmts) = local
            .iter()
            .find_map(|stmt| match stmt {
                Stmt::Test {
                    service_name,
                    stmts,
                } => Some((*service_name, stmts.clone())),
                _ => None,
            })
            .expect("resolved test");
        manager
            .execute_test_block(service, &stmts)
            .await
            .expect("imported action reads the record");

        assert_eq!(stored_int(&mut manager, "helper", "total"), 1);
        assert_eq!(stored_int(&mut manager, "helper", "y"), 11);
        assert_eq!(stored_int(&mut manager, "helper", "x"), 5);
        assert_eq!(stored_int(&mut manager, "app", "n"), 1);
    }

    /// An imported service is resolved before any update runs: here the
    /// importing service's initializer calls into the import, which reads a
    /// record, before the update in the importing file is applied.
    #[tokio::test]
    async fn startup_resolves_an_import_before_any_update_runs() {
        let helper = "service helper {
                var r = {a: 1};
                pub def read = fn () => r.a;
             }";
        let main = "import helper
             service app { var n = helper.read(); }
             update app { var marker = 0; }";
        let (mut manager, _) = started_with_import(helper, main).await;
        assert_eq!(stored_int(&mut manager, "app", "n"), 1);
    }

    /// An atomic block in an imported file is applied once, at its position,
    /// to the resolved pre-update service.
    #[tokio::test]
    async fn startup_runs_an_imported_atomic_block_once() {
        let helper = "service helper { var x = 1; }
             atomic {
                 update helper { var y = x + 10; }
                 update helper { var x = 5; }
             }";
        let main = "import helper
             service app { var n = 0; }
             update app { var n = 1; }";
        let (mut manager, _) = started_with_import(helper, main).await;
        assert_eq!(stored_int(&mut manager, "helper", "y"), 11);
        assert_eq!(stored_int(&mut manager, "helper", "x"), 5);
        assert_eq!(stored_int(&mut manager, "app", "n"), 1);
    }

    /// A service co-declared by a network-fetched module must not be built
    /// locally.
    ///
    /// `Imports::remote_service_owners` reports that the peer serving `a.mkt`
    /// also serves the `b` it declares (covered in `imports_test.rs`); this is
    /// the other half, that startup honours the report. Without it `b` is
    /// neither locally declared nor `-i`-registered, so it looks like an
    /// ordinary local import and startup instantiates a divergent copy of a
    /// service the peer already serves.
    #[tokio::test]
    async fn on_runtime_startup_does_not_localize_a_peers_co_declared_service() {
        let mut node = Node::new();
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");
        let app = node.interner.insert("app");

        let svc = |name: crate::runtime::interner::Symbol,
                   member: crate::runtime::interner::Symbol| Stmt::Service {
            name,
            decls: vec![Decl::VarDecl {
                name: member,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            }],
        };
        let x = node.interner.insert("x");
        let local_ast = vec![svc(app, x)];
        node.unified_ast = vec![svc(a, x), svc(b, x), svc(app, x)];

        // What resolving `import a` against `-i /ip4/.../peer_a/a` produces
        // when the returned `a.mkt` declares both `a` and `b`.
        node.discovered_remote_services.insert(
            "a".to_string(),
            "/ip4/127.0.0.1/tcp/9000/p2p/peer_a/a".to_string(),
        );
        node.discovered_remote_services.insert(
            "b".to_string(),
            "/ip4/127.0.0.1/tcp/9000/p2p/peer_a/b".to_string(),
        );

        let mut urls = HashMap::new();
        urls.insert(
            "a".to_string(),
            "/ip4/127.0.0.1/tcp/9000/p2p/peer_a/a".to_string(),
        );

        let mut runtime = node
            .on_runtime_startup(true, None, urls, &local_ast)
            .await
            .expect("startup succeeds");
        runtime.with(|manager| {
            assert!(
                !manager.services.contains_key(&b),
                "a service the peer serves must not be built as a local phantom"
            );
            assert!(
                manager.remote_services.contains_key(&b),
                "it must be reachable at the peer that declared it"
            );
            assert!(!manager.services.contains_key(&a), "nor may `a` be");
            assert!(
                manager.services.contains_key(&app),
                "the program's own services are still created"
            );
        });
    }

    /// Verify error mapping when apply_updates_to_ast encounters an unknown
    /// target service symbol
    #[test]
    fn test_update_missing_service_err() {
        let mut node = Node::new();
        let sym = node.interner.insert("unknown_s");

        let update_stmt = Stmt::Update {
            service_name: sym,
            decls: Vec::new(),
        };

        let res = apply_updates_to_ast(&node.unified_ast, &[update_stmt]).map_err(|s| {
            Error::Message(format!(
                "Target service '{}' for update not found",
                node.interner.get(s)
            ))
        });

        assert_eq!(
            res,
            Err(Error::Message(
                "Target service 'unknown_s' for update not found".to_string()
            ))
        );
    }

    /// Verify that an UnknownUpdateTarget error is formatted with its name
    #[test]
    fn test_format_tt_error_unknown_update_target() {
        let mut node = Node::new();
        let sym = node.interner.insert("unknown_s");

        let err = tt::check::Error::UnknownUpdateTarget(sym);
        let res = node.format_static_error(StaticError::Types(err));
        assert_eq!(
            res,
            Error::Message("Target service 'unknown_s' for update not found".to_string())
        );
    }

    #[test]
    fn format_static_type_mismatch_resolves_record_and_service_names() {
        let mut node = Node::new();
        let field = node.interner.insert("owner");
        let service = node.interner.insert("worker");
        let expected = Type::Record(RecordType::new(vec![(field, Type::Int)]).unwrap());
        let found = Type::UnresolvedService(service);

        let error = tt::check::Error::TypeMismatch {
            expected: Box::new(expected),
            found: Box::new(found),
        };

        assert_eq!(
            node.format_static_error(StaticError::Types(error)),
            Error::Message(
                "type check error: type mismatch: expected {owner: int}, found unresolved_service(worker)."
                    .to_string()
            )
        );
    }

    /// Verify that a valid service update block passes static checks
    #[test]
    fn test_update_block_type_checks() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let x = node.interner.insert("x");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };
        let update_stmt = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: x,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 42 },
                },
            }],
        };

        let program = vec![service_stmt, update_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that updating an unknown service returns target not found error
    #[test]
    fn test_update_block_unknown_service_errors() {
        let mut node = Node::new();
        let s = node.interner.insert("unknown_s");
        let x = node.interner.insert("x");

        let update_stmt = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: x,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 42 },
                },
            }],
        };

        let program = vec![update_stmt];
        let res = node.run_static_checks(&program);
        assert_eq!(
            res,
            Err(Error::Message(
                "Target service 'unknown_s' for update not found".to_string()
            ))
        );
    }

    /// Verify that an update block with type mismatch yields a static check error
    #[test]
    fn test_update_block_type_mismatch_errors() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let x = node.interner.insert("x");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };
        let update_stmt = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: x,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Bool { val: true },
                },
            }],
        };

        let program = vec![service_stmt, update_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_err());
    }

    /// Verify update block inherits service environment and sequential scoping
    #[test]
    fn test_update_block_inherits_service_env() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![Decl::VarDecl {
                name: a,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 10 },
                },
            }],
        };
        let update_stmt = Stmt::Update {
            service_name: s,
            decls: vec![Decl::DefDecl {
                name: b,
                ty: None,
                val: Expr::Variable { name: a },
                is_pub: false,
            }],
        };

        let program = vec![service_stmt, update_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that forward reference to a new member in update block fails static checks
    #[test]
    fn test_update_block_forward_ref_fails() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };

        let update_stmt = Stmt::Update {
            service_name: s,
            decls: vec![
                Decl::DefDecl {
                    name: b,
                    ty: None,
                    val: Expr::Variable { name: a },
                    is_pub: false,
                },
                Decl::VarDecl {
                    name: a,
                    ty: Some(Type::Int),
                    val: Expr::Literal {
                        val: Value::Int { val: 10 },
                    },
                },
            ],
        };

        let program = vec![service_stmt, update_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_err());
    }

    /// Verify update accumulates fields across sequential update blocks
    #[test]
    fn test_update_accumulates_across_blocks() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };
        let update1 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: a,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 5 },
                },
            }],
        };
        let update2 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::DefDecl {
                name: b,
                ty: None,
                val: Expr::Variable { name: a },
                is_pub: false,
            }],
        };

        let program = vec![service_stmt, update1, update2];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that atomic blocks containing update statements pass static checks
    #[test]
    fn test_atomic_block_type_checks() {
        let mut node = Node::new();
        let s1 = node.interner.insert("s1");
        let x = node.interner.insert("x");

        let service_stmt = Stmt::Service {
            name: s1,
            decls: vec![],
        };
        let atomic_stmt = Stmt::Atomic {
            updates: vec![Stmt::Update {
                service_name: s1,
                decls: vec![Decl::VarDecl {
                    name: x,
                    ty: Some(Type::Int),
                    val: Expr::Literal {
                        val: Value::Int { val: 100 },
                    },
                }],
            }],
        };

        let program = vec![service_stmt, atomic_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that sequential atomic blocks type check properly across boundaries
    #[test]
    fn test_sequential_atomic_blocks_type_check() {
        let mut node = Node::new();
        let s1 = node.interner.insert("s1");
        let x = node.interner.insert("x");
        let y = node.interner.insert("y");

        let service_stmt = Stmt::Service {
            name: s1,
            decls: vec![],
        };
        let atomic_stmt1 = Stmt::Atomic {
            updates: vec![Stmt::Update {
                service_name: s1,
                decls: vec![Decl::VarDecl {
                    name: x,
                    ty: Some(Type::Int),
                    val: Expr::Literal {
                        val: Value::Int { val: 100 },
                    },
                }],
            }],
        };
        let atomic_stmt2 = Stmt::Atomic {
            updates: vec![Stmt::Update {
                service_name: s1,
                decls: vec![Decl::DefDecl {
                    name: y,
                    ty: None,
                    val: Expr::Variable { name: x },
                    is_pub: false,
                }],
            }],
        };

        let program = vec![service_stmt, atomic_stmt1, atomic_stmt2];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that an invalid intermediate state in sequential standalone updates
    /// fails static checks, whereas the same updates succeed in an atomic block
    #[test]
    fn test_non_atomic_sequence_intermediate_type_error_fails() {
        let mut node1 = Node::new();
        let s = node1.interner.insert("s");
        let x = node1.interner.insert("x");
        let y = node1.interner.insert("y");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![
                Decl::VarDecl {
                    name: x,
                    ty: Some(Type::Int),
                    val: Expr::Literal {
                        val: Value::Int { val: 1 },
                    },
                },
                Decl::DefDecl {
                    name: y,
                    ty: Some(Type::Int),
                    val: Expr::Binop {
                        op: BinOp::Add,
                        expr1: Box::new(Expr::Variable { name: x }),
                        expr2: Box::new(Expr::Literal {
                            val: Value::Int { val: 1 },
                        }),
                    },
                    is_pub: false,
                },
            ],
        };

        let update1 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: x,
                ty: Some(Type::String),
                val: Expr::Literal {
                    val: Value::String {
                        val: "hello".to_string(),
                    },
                },
            }],
        };

        let update2 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::DefDecl {
                name: y,
                ty: Some(Type::String),
                val: Expr::Variable { name: x },
                is_pub: false,
            }],
        };

        let sequential_program = vec![service_stmt.clone(), update1.clone(), update2.clone()];
        let res_sequential = node1.run_static_checks(&sequential_program);
        assert!(res_sequential.is_err());

        let mut node2 = Node::new();
        let s_2 = node2.interner.insert("s");
        let x_2 = node2.interner.insert("x");
        let y_2 = node2.interner.insert("y");

        let service_stmt_2 = Stmt::Service {
            name: s_2,
            decls: vec![
                Decl::VarDecl {
                    name: x_2,
                    ty: Some(Type::Int),
                    val: Expr::Literal {
                        val: Value::Int { val: 1 },
                    },
                },
                Decl::DefDecl {
                    name: y_2,
                    ty: Some(Type::Int),
                    val: Expr::Binop {
                        op: BinOp::Add,
                        expr1: Box::new(Expr::Variable { name: x_2 }),
                        expr2: Box::new(Expr::Literal {
                            val: Value::Int { val: 1 },
                        }),
                    },
                    is_pub: false,
                },
            ],
        };

        let update1_2 = Stmt::Update {
            service_name: s_2,
            decls: vec![Decl::VarDecl {
                name: x_2,
                ty: Some(Type::String),
                val: Expr::Literal {
                    val: Value::String {
                        val: "hello".to_string(),
                    },
                },
            }],
        };

        let update2_2 = Stmt::Update {
            service_name: s_2,
            decls: vec![Decl::DefDecl {
                name: y_2,
                ty: Some(Type::String),
                val: Expr::Variable { name: x_2 },
                is_pub: false,
            }],
        };

        let atomic_program = vec![
            service_stmt_2,
            Stmt::Atomic {
                updates: vec![update1_2, update2_2],
            },
        ];
        let res_atomic = node2.run_static_checks(&atomic_program);
        assert!(res_atomic.is_ok());
    }

    /// Verify that a test block referencing a field introduced in a second sequential update
    /// passes static checks after all updates are applied
    #[test]
    fn test_sequential_updates_with_test_referencing_later_field() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");
        let x = node.interner.insert("x");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };

        let update1 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: a,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 10 },
                },
            }],
        };

        let update2 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: b,
                ty: Some(Type::String),
                val: Expr::Literal {
                    val: Value::String {
                        val: "hello".to_string(),
                    },
                },
            }],
        };

        let test_stmt = Stmt::Test {
            service_name: s,
            stmts: vec![ActionStmt::Let {
                name: x,
                ty: Some(Type::String),
                expr: Expr::Variable { name: b },
            }],
        };

        let program = vec![service_stmt, update1, update2, test_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that an empty atomic block does not suppress static type checking on tests
    #[test]
    fn test_empty_atomic_block_does_not_suppress_test_validation() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let x = node.interner.insert("x");
        let a = node.interner.insert("a");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![Decl::VarDecl {
                name: x,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 10 },
                },
            }],
        };

        let empty_atomic = Stmt::Atomic { updates: vec![] };

        let test_stmt = Stmt::Test {
            service_name: s,
            stmts: vec![ActionStmt::Let {
                name: a,
                ty: Some(Type::String),
                expr: Expr::Variable { name: x },
            }],
        };

        let program = vec![service_stmt, empty_atomic, test_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_err());
    }

    /// Verify that a watch statement referencing a field introduced in a second sequential update
    /// passes static checks after all updates are applied
    #[test]
    fn test_sequential_updates_with_watch_referencing_later_field() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };

        let update1 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: a,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 10 },
                },
            }],
        };

        let update2 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: b,
                ty: Some(Type::String),
                val: Expr::Literal {
                    val: Value::String {
                        val: "hello".to_string(),
                    },
                },
            }],
        };

        let watch_stmt = Stmt::Watch {
            expr: Expr::MemberAccess {
                service_name: s,
                member_name: b,
            },
        };

        let program = vec![service_stmt, update1, update2, watch_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    /// Verify that an action statement referencing a field introduced in a second sequential update
    /// passes static checks after all updates are applied
    #[test]
    fn test_sequential_updates_with_action_referencing_later_field() {
        let mut node = Node::new();
        let s = node.interner.insert("s");
        let a = node.interner.insert("a");
        let b = node.interner.insert("b");
        let x = node.interner.insert("x");

        let service_stmt = Stmt::Service {
            name: s,
            decls: vec![],
        };

        let update1 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: a,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 10 },
                },
            }],
        };

        let update2 = Stmt::Update {
            service_name: s,
            decls: vec![Decl::VarDecl {
                name: b,
                ty: Some(Type::String),
                val: Expr::Literal {
                    val: Value::String {
                        val: "hello".to_string(),
                    },
                },
            }],
        };

        let action_stmt = Stmt::ActionStmt(ActionStmt::Let {
            name: x,
            ty: Some(Type::String),
            expr: Expr::MemberAccess {
                service_name: s,
                member_name: b,
            },
        });

        let program = vec![service_stmt, update1, update2, action_stmt];
        let res = node.run_static_checks(&program);
        assert!(res.is_ok());
    }

    async fn run_loaded_file(src: &str) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "meerkat_file_load_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("prog.mkt");
        std::fs::write(&path, src).unwrap();

        let mut node = Node::new();
        let (_net, prog) = node
            .on_node_startup(path.to_str().unwrap(), HashMap::new(), None)
            .await
            .expect("loaded file");
        let tests: Vec<_> = prog
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Test {
                    service_name,
                    stmts,
                } => Some((*service_name, stmts.clone())),
                _ => None,
            })
            .collect();
        let mut runtime = node
            .on_runtime_startup(true, None, HashMap::new(), &prog)
            .await
            .expect("startup");
        let mut handle = runtime.fork();
        runtime
            .serve_until(async move {
                for (service, stmts) in tests {
                    handle
                        .execute_test_block(service, &stmts)
                        .await
                        .expect("test block");
                }
            })
            .await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row field read inside an action, loaded from a file.
    #[tokio::test]
    async fn loaded_file_reads_a_row_field_inside_an_action() {
        run_loaded_file(
            "service s {
                table tasks { id: int, minutes: int, };
                var total = 0;
                pub def acts = map (m in tasks where true) action { total = total + m.minutes; };
            }
            @test(s) {
                insert {1, 20} into tasks
                for a in acts { do a; }
                assert(total == 20);
            }",
        )
        .await;
    }

    /// A captured record field read inside an action, loaded from a file.
    #[tokio::test]
    async fn loaded_file_reads_a_captured_record_field() {
        run_loaded_file(
            "service s {
                var total = 0;
                var r = {a: 1, b: 2};
                pub def act = action { total = total + r.a; };
            }
            @test(s) { do act; assert(total == 1); }",
        )
        .await;
    }

    /// #86: a closure captures a parameter named like a member, rather than
    /// reading the member when applied, even after the member changes
    #[tokio::test]
    async fn closure_captures_a_parameter_that_shadows_a_member() {
        run_loaded_file(
            "service s {
                var m = 7;
                pub def f = fn (m: int) => fn (x: int) => m + x;
                pub def r = f(5)(0);
            }
            @test(s) {
                assert(r == 5);
                do action { m = 9; };
                assert(r == 5);
                assert(f(5)(0) == 5);
            }",
        )
        .await;
    }

    /// #86: a function and an action capture a `let` named like a member
    #[tokio::test]
    async fn closures_capture_a_let_that_shadows_a_member() {
        run_loaded_file(
            "service s {
                var m = 7;
                var from_fn = 0;
                var from_action = 0;
                pub def run = action {
                    let m = 5;
                    let f = fn () => m;
                    let inner = action { from_action = m; };
                    from_fn = f();
                    do inner;
                };
            }
            @test(s) {
                do action { m = 9; };
                do run;
                assert(from_fn == 5);
                assert(from_action == 5);
            }",
        )
        .await;
    }

    /// #86: a per-row action captures a `map` row variable named like a member
    #[tokio::test]
    async fn row_action_captures_a_row_variable_that_shadows_a_member() {
        run_loaded_file(
            "service s {
                table tasks { id: int, minutes: int, };
                var m = 100;
                var total = 0;
                pub def acts = map (m in tasks where true) action { total = total + m.minutes; };
            }
            @test(s) {
                insert {1, 20} into tasks
                for a in acts { do a; }
                assert(total == 20);
            }",
        )
        .await;
    }

    /// A function or action a var's initializer builds reads a member when
    /// applied: an earlier member is no local of the initializer, so it is
    /// not captured with its initial value
    #[tokio::test]
    async fn initializer_closures_read_a_member_live() {
        run_loaded_file(
            "service s {
                var m = 1;
                var out = 0;
                var f = fn (x: int) => m + x;
                var act = action { out = m; };
            }
            @test(s) {
                do action { m = 2; };
                assert(f(0) == 2);
                do act;
                assert(out == 2);
            }",
        )
        .await;
    }
}
