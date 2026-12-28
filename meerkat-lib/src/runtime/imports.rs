//! This module implements the imports state machine for resolving
//! and fetching import dependencies from local disk or network peers.
//! This is designed to support any kind of event system with `tokio`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use crate::error::{Error, Result};
use crate::net::types::MeerkatMessage;
use crate::net::{codec, Address, MessageId, NetworkCommand};
use crate::runtime::ast::{apply_updates_to_ast, Stmt};
use crate::runtime::interner::{Interner, Symbol};
use crate::runtime::limits::{
    INDIVIDUAL_IMPORT_TIMEOUT_SECS, MAX_IMPORTED_SERVICES, MAX_IMPORT_RETRIES,
};
use crate::runtime::{parser, Manager};

/// Request tracking info for optimistic retries
#[derive(Debug)]
pub struct PendingRequest {
    /// Name of the service being requested
    pub service_name: String,
    /// Target network URL of the peer
    pub target_url: String,
    /// Instant when the request was sent
    pub start_time: Instant,
    /// Number of retry attempts made so far
    pub retry_count: u8,
}

/// Tuple representing a pending import command, target service name,
/// URL, and retry attempt count
pub type ImportCommand = (NetworkCommand, String, String, u8);

/// One imported file, kept whole so the resolved AST can be emitted in
/// dependency order rather than in the order replies happened to arrive.
struct ImportedModule {
    /// The name the module was requested under, used to name it when
    /// refusing an update that points the wrong way.
    name: Symbol,
    /// Services this file declares.
    declares: Vec<Symbol>,
    /// Services this file imports.
    imports: Vec<Symbol>,
    /// The file's parsed statements.
    stmts: Vec<Stmt>,
    /// Address of the peer this file was fetched from, if it came over the
    /// network. That peer runs the file as its own program, so it serves
    /// every service the file declares -- not only the one that was asked
    /// for. `None` for a file read from local disk, which this node serves
    /// and runs.
    remote_peer: Option<Address>,
}

/// State machine for resolving module import dependencies
pub struct Imports<'a> {
    interner: &'a mut Interner,
    visited_services: HashSet<Symbol>,
    pending_network: HashMap<MessageId, PendingRequest>,
    /// Current wire request ID per service. A retry replaces the previous
    /// ID, independently of the transport's message ID for send failures.
    pending_services: HashMap<String, u64>,
    remote_url_map: HashMap<String, String>,
    modules: Vec<ImportedModule>,
    /// Services declared by the root program or local disk modules. This node
    /// serves them, so a peer declaring the same name does not own them here.
    local_declares: HashSet<Symbol>,
    /// Services declared by the root program itself. Disk modules start before
    /// it, so a module may not update these.
    root_declares: HashSet<Symbol>,
    my_addr: String,
}

impl<'a> Imports<'a> {
    /// Create a new Imports state machine and process base AST
    ///
    /// Args:
    ///   `interner` (`&'a mut Interner`): Process interner reference
    ///   `remote_url_map` (`HashMap<String, String>`): Service URL map
    ///   `base_ast` (`&[Stmt]`): Root file parsed statements
    ///   `base_dir` (`&Path`): Directory containing local files
    ///   `my_addr` (`&str`): Canonical listening address of this node
    ///
    /// Returns:
    ///   `Result<(Self, Vec<ImportCommand>)>`: Initialized
    ///   state machine and initial network fetch commands
    ///
    /// Errors:
    ///   `Error`: If local import reading or parsing fails
    pub fn new(
        interner: &'a mut Interner,
        remote_url_map: HashMap<String, String>,
        base_ast: &[Stmt],
        base_dir: &Path,
        my_addr: &str,
    ) -> Result<(Self, Vec<ImportCommand>)> {
        let mut visited_services = HashSet::new();

        // Register local services in visited set to prevent loops
        for stmt in base_ast {
            if let Stmt::Service { name, .. } = stmt {
                visited_services.insert(*name);
            }
        }

        let mut imports = Imports {
            interner,
            local_declares: visited_services.clone(),
            root_declares: visited_services.clone(),
            visited_services,
            pending_network: HashMap::new(),
            pending_services: HashMap::new(),
            remote_url_map,
            modules: Vec::new(),
            my_addr: my_addr.to_string(),
        };

        let mut initial_cmds = Vec::new();
        let imports_in_base: Vec<Symbol> = base_ast
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Import { service_name, .. } => Some(*service_name),
                Stmt::Service { .. } => None,
                Stmt::ActionStmt(_) => None,
                Stmt::Atomic { .. } => None,
                Stmt::Update { .. } => None,
                Stmt::Connect { .. } => None,
                Stmt::Test { .. } => None,
                Stmt::Watch { .. } => None,
            })
            .collect();

        for sym in imports_in_base {
            let cmds = imports.resolve_import(sym, base_dir)?;
            initial_cmds.extend(cmds);
        }

        Ok((imports, initial_cmds))
    }

    /// Register a sent network command message ID for retry tracking
    ///
    /// Args:
    ///   `msg_id` (`MessageId`): Message ID returned by network actor
    ///   `service_name` (`String`): Service name requested
    ///   `target_url` (`String`): Peer target URL
    ///   `retry_count` (`u8`): Current retry attempt count
    pub fn register_sent_command(
        &mut self,
        msg_id: MessageId,
        service_name: String,
        target_url: String,
        retry_count: u8,
    ) {
        // Remove prior pending entries for the same service to prevent leaks
        self.pending_network
            .retain(|_, req| req.service_name != service_name);

        self.pending_network.insert(
            msg_id,
            PendingRequest {
                service_name,
                target_url,
                start_time: Instant::now(),
                retry_count,
            },
        );

        #[cfg(debug_assertions)]
        {
            debug_assert!(
                self.pending_network.contains_key(&msg_id),
                "pending_network must contain newly registered message ID"
            );
        }
    }

    fn request_service(
        &mut self,
        service_name: String,
        target_url: String,
        retry_count: u8,
    ) -> ImportCommand {
        let request_id = Manager::next_request_id();
        self.pending_services
            .insert(service_name.clone(), request_id);
        let cmd = NetworkCommand::SendMessage {
            addr: Address::new(target_url.as_str()),
            msg: MeerkatMessage::ServiceCodeRequest {
                request_id,
                path: format!("{service_name}.mkt"),
                reply_to: self.my_addr.clone(),
            },
        };
        (cmd, service_name, target_url, retry_count)
    }

    fn pending_service(&self, request_id: u64) -> Option<&str> {
        self.pending_services
            .iter()
            .find_map(|(name, &id)| (id == request_id).then_some(name.as_str()))
    }

    pub(crate) fn on_code_response(
        &mut self,
        request_id: u64,
        path: &str,
        source: &str,
        base_dir: &Path,
    ) -> Result<Vec<ImportCommand>> {
        // Drop late replies before decoding: even an invalid reply to a
        // superseded request must not interrupt the current attempt.
        let Some(expected) = self.pending_service(request_id) else {
            return Ok(Vec::new());
        };
        let service = codec::decode_source_response(path, source)?;
        if service != expected {
            log::warn!(
                "Ignoring import reply for '{service}': request {request_id} expected '{expected}'"
            );
            return Ok(Vec::new());
        }
        self.on_recv_source(source, &service, base_dir)
    }

    pub(crate) fn on_code_error(&self, request_id: u64, error: &str) -> Result<()> {
        if self.pending_service(request_id).is_some() {
            return Err(Error::Message(format!(
                "Remote peer returned service error: {error}"
            )));
        }
        Ok(())
    }

    /// Process source code arriving over the network for a service
    ///
    /// Clears the request tracking for `service_name` and then records the
    /// file. Only for network arrivals: local disk imports are read
    /// synchronously by `resolve_import`, which calls `record_source`
    /// directly because it has nothing pending to clear.
    ///
    /// Args:
    ///   `source` (`&str`): Raw source text received
    ///   `service_name` (`&str`): Name of the service received
    ///   `base_dir` (`&Path`): Directory for local imports
    ///
    /// Returns:
    ///   `Result<Vec<ImportCommand>>`: Fetch commands
    ///
    /// Errors:
    ///   `Error`: If source parsing or local disk reading fails
    pub fn on_recv_source(
        &mut self,
        source: &str,
        service_name: &str,
        base_dir: &Path,
    ) -> Result<Vec<ImportCommand>> {
        // The peer that served this file owns everything the file declares.
        // Only a service with a remote URL is ever fetched, so a file for any
        // other name has no owner to record it under: it would pass for one
        // read from local disk, which this node runs. Ignore it, before any
        // state changes, as nothing this resolution asked for.
        let Some(url) = self.remote_url_map.get(service_name) else {
            println!(
                "Ignoring response for service '{}', which is not imported from any peer",
                service_name
            );
            return Ok(Vec::new());
        };
        let remote_peer = Address::new(url.as_str()).node_address(service_name);

        if !self.pending_services.contains_key(service_name) {
            // Log unsolicited response rather than failing, which aids testing
            // and speculative pushes
            println!(
                "Received response for service '{}' not in pending set",
                service_name
            );
        }

        self.pending_services.remove(service_name);
        self.pending_network
            .retain(|_, req| req.service_name != service_name);

        let name = self.interner.insert(service_name);
        self.record_source(source, base_dir, Some(remote_peer), name)
    }

    /// Record a resolved import's source and resolve its own imports in turn
    ///
    /// The half of import resolution that is the same however the source was
    /// obtained. Says nothing about request tracking, so the local disk path
    /// can share it without having to claim a request was outstanding.
    ///
    /// The services it provides are taken from the source itself, so unlike
    /// `on_recv_source` this does not need to be told which one was asked for.
    ///
    /// Args:
    ///   `source` (`&str`): Raw source text of the imported file
    ///   `base_dir` (`&Path`): Directory for local imports
    ///   `remote_peer` (`Option<Address>`): Peer serving the file, if any
    ///   `name` (`Symbol`): The name the module was requested under
    ///
    /// Returns:
    ///   `Result<Vec<ImportCommand>>`: Fetch commands for its own imports
    ///
    /// Errors:
    ///   `Error`: If source parsing or local disk reading fails
    fn record_source(
        &mut self,
        source: &str,
        base_dir: &Path,
        remote_peer: Option<Address>,
        name: Symbol,
    ) -> Result<Vec<ImportCommand>> {
        if self.visited_services.len() >= MAX_IMPORTED_SERVICES {
            return Err(Error::LimitExceeded(format!(
                "imported service count exceeds maximum limit of {}",
                MAX_IMPORTED_SERVICES
            )));
        }

        let parsed_stmts = parser::parse_string(source, self.interner)
            .map_err(|e| Error::Message(e.to_string()))?;

        // Mark all services in received file as visited
        for stmt in &parsed_stmts {
            if let Stmt::Service { name, .. } = stmt {
                self.visited_services.insert(*name);
                if remote_peer.is_none() {
                    self.local_declares.insert(*name);
                }
            }
        }

        // Keep the file as a unit. It is appended in arrival order, which is
        // not a dependency order: a file's own imports are only resolved after
        // it is recorded, so a dependency always lands *after* its dependent.
        // `finalize` sorts this out.
        self.modules.push(ImportedModule {
            name,
            declares: parsed_stmts
                .iter()
                .filter_map(|s| match s {
                    Stmt::Service { name, .. } => Some(*name),
                    _ => None,
                })
                .collect(),
            imports: parsed_stmts
                .iter()
                .filter_map(|s| match s {
                    Stmt::Import { service_name, .. } => Some(*service_name),
                    _ => None,
                })
                .collect(),
            stmts: parsed_stmts.clone(),
            remote_peer,
        });

        let mut new_cmds = Vec::new();
        for stmt in &parsed_stmts {
            match stmt {
                Stmt::Import {
                    service_name: sym, ..
                } => {
                    let cmds = self.resolve_import(*sym, base_dir)?;
                    new_cmds.extend(cmds);
                }
                Stmt::Service { .. } => {}
                Stmt::ActionStmt(_) => {}
                Stmt::Atomic { .. } => {}
                Stmt::Update { .. } => {}
                Stmt::Connect { .. } => {}
                Stmt::Test { .. } => {}
                Stmt::Watch { .. } => {}
            }
        }

        Ok(new_cmds)
    }

    /// Handle network message send failure with optimistic retry logic
    ///
    /// Args:
    ///   `failed_msg_id` (`MessageId`): Message ID that failed
    ///   `cause` (`&str`): Why it failed, reported if retries run out
    ///
    /// Returns:
    ///   `Result<Option<ImportCommand>>`: Retry command
    ///
    /// Errors:
    ///   `Error`: If retry limit has been exceeded
    pub fn on_send_failure(
        &mut self,
        failed_msg_id: MessageId,
        cause: &str,
    ) -> Result<Option<ImportCommand>> {
        let pending = match self.pending_network.remove(&failed_msg_id) {
            Some(p) => p,
            None => return Ok(None),
        };

        // If service is no longer pending (already resolved), ignore retry
        if !self.pending_services.contains_key(&pending.service_name) {
            return Ok(None);
        }

        let new_retry_count = pending.retry_count + 1;
        if new_retry_count > MAX_IMPORT_RETRIES {
            return Err(Error::Message(format!(
                "Import fetch failed for service '{}' after {} retries: {}",
                pending.service_name, MAX_IMPORT_RETRIES, cause
            )));
        }

        Ok(Some(self.request_service(
            pending.service_name,
            pending.target_url,
            new_retry_count,
        )))
    }

    /// Poll for pending requests that have timed out and need retrying
    ///
    /// Returns:
    ///   `Result<Vec<ImportCommand>>`: Retry commands for timed out requests
    ///
    /// Errors:
    ///   `Error`: If retry limit has been exceeded for any request
    pub fn poll_timeouts(&mut self) -> Result<Vec<ImportCommand>> {
        self.poll_timeouts_at(Instant::now())
    }

    fn poll_timeouts_at(&mut self, now: Instant) -> Result<Vec<ImportCommand>> {
        let mut to_retry = Vec::new();

        for (msg_id, pending) in &self.pending_network {
            // A retry retires the previous request ID. Give slow peers a
            // longer window each time, or every reply could arrive too late.
            let timeout = INDIVIDUAL_IMPORT_TIMEOUT_SECS * (1 + u64::from(pending.retry_count));
            if now.duration_since(pending.start_time).as_secs() >= timeout {
                if pending.retry_count >= MAX_IMPORT_RETRIES {
                    return Err(Error::Message(format!(
                        "Import fetch failed for service '{}' after {} retries: no reply within {timeout}s",
                        pending.service_name, MAX_IMPORT_RETRIES
                    )));
                }
                to_retry.push(*msg_id);
            }
        }

        let mut retry_cmds = Vec::new();
        for msg_id in to_retry {
            if let Some(cmd) = self.on_send_failure(msg_id, "no reply")? {
                retry_cmds.push(cmd);
            }
        }

        Ok(retry_cmds)
    }

    /// Check if all pending import dependencies are resolved
    ///
    /// Returns:
    ///   `bool`: True if no pending services remain
    pub fn is_done(&self) -> bool {
        self.pending_services.is_empty()
    }

    pub fn get_pending_services(&self) -> Vec<String> {
        self.pending_services.keys().cloned().collect()
    }

    /// Consumes the Imports state machine and returns the resolved AST in
    /// dependency order: a module always precedes every module that imports it
    ///
    /// `tt::check` walks services in AST order against a single flat set of
    /// initialized members, so a service is only checkable once everything it
    /// reads has been declared. Modules are recorded as they arrive, which is
    /// the reverse of what the checker needs for a transitive chain
    /// (`main -> a -> b` records `[a, b]`, but `a` reads `b`), so emit them in
    /// post-order over the import graph instead.
    ///
    /// The statements of the modules read from local disk are also returned
    /// on their own, in the same order: they are the imports this node runs
    /// at startup. A module fetched from a peer is that peer's own program, so
    /// only the peer runs it: its startup updates are folded into the
    /// declarations they complete, which is how the peer serves them, and
    /// one updating a service the peer does not serve is refused
    ///
    /// Returns:
    ///   `(Vec<Stmt>, Vec<Stmt>)`: Dependency-ordered AST of all imported
    ///   services, and the statements of the local disk modules among them
    pub fn finalize(self) -> Result<(Vec<Stmt>, Vec<Stmt>)> {
        // Which module declares each service, so an import edge can be
        // followed to the module that satisfies it. First declaration wins.
        let mut owner: HashMap<Symbol, usize> = HashMap::new();
        for (idx, module) in self.modules.iter().enumerate() {
            for svc in &module.declares {
                if module.remote_peer.is_some() && self.local_declares.contains(svc) {
                    continue;
                }
                owner.entry(*svc).or_insert(idx);
            }
        }

        // Which modules each module imports, followed to the end of the chain.
        // A module's startup updates may target its own services and those of
        // anything it imports, directly or transitively: startup creates those
        // first. It may not target a service declared by the root program or
        // by a module that imports it -- an imported module starts before its
        // importer, so that service does not exist yet. Refuse that here, before
        // anything runs, and name the module and service so the error points at
        // the dependency that is the wrong way round.
        //
        // Only a disk module's updates need this: a peer module's updates are
        // folded into its declarations further down. Collect the targets first
        // so a program with none pays nothing for the walk below.
        let mut disk_targets: Vec<Vec<Symbol>> = Vec::with_capacity(self.modules.len());
        let mut any_updates = false;
        for module in &self.modules {
            let mut targets = Vec::new();
            if module.remote_peer.is_none() {
                collect_update_targets(&module.stmts, &mut targets);
            }
            any_updates |= !targets.is_empty();
            disk_targets.push(targets);
        }

        let mut reach: Vec<HashSet<usize>> = vec![HashSet::new(); self.modules.len()];
        if any_updates {
            for (idx, module) in self.modules.iter().enumerate() {
                let mut seen: HashSet<usize> = HashSet::new();
                let mut pending: Vec<Symbol> = module.imports.clone();
                while let Some(svc) = pending.pop() {
                    // The root program owns every name it declares, even when
                    // a disk module declares the same name and is recorded as
                    // its owner above. Nothing was loaded for it, so an import
                    // of that name must not reach the disk module.
                    if self.root_declares.contains(&svc) {
                        continue;
                    }
                    let Some(&dep) = owner.get(&svc) else {
                        continue;
                    };
                    if dep != idx && seen.insert(dep) {
                        pending.extend(self.modules[dep].imports.iter().copied());
                    }
                }
                reach[idx] = seen;
            }
        }

        for (idx, module) in self.modules.iter().enumerate() {
            if module.remote_peer.is_some() {
                continue;
            }
            // Only names `owner` attributes to this module: a module that
            // declares a service another module declared first does not own
            // that name, so its own declaration must not admit an update to it.
            let mut allowed: HashSet<Symbol> = module
                .declares
                .iter()
                .copied()
                .filter(|svc| owner.get(svc) == Some(&idx))
                .collect();
            for dep in &reach[idx] {
                // Only declarations `owner` attributes to this dependency count:
                // a peer module that re-declares a name the root program owns
                // does not make that name the dependency's to lend.
                for svc in &self.modules[*dep].declares {
                    if owner.get(svc) == Some(dep) {
                        allowed.insert(*svc);
                    }
                }
            }
            for target in &disk_targets[idx] {
                let target = *target;
                let module_name = self.interner.get(module.name);
                let service = self.interner.get(target);
                // The root program's declaration wins over any module's, so a
                // name it declares belongs to the root's service even when this
                // module declares the same name itself: that declaration must
                // not put the target in `allowed`.
                if self.root_declares.contains(&target) {
                    return Err(Error::Message(format!(
                        "module '{module_name}' updates service '{service}', which is declared by the importing program"
                    )));
                }
                if allowed.contains(&target) {
                    continue;
                }
                let Some(&declared_by) = owner.get(&target) else {
                    // Nobody here declares it: the static checks own that
                    // diagnostic, not import resolution.
                    continue;
                };
                let whose = if reach[declared_by].contains(&idx) {
                    "a module that imports it"
                } else {
                    "a module it does not import"
                };
                return Err(Error::Message(format!(
                    "module '{module_name}' updates service '{service}', which is declared by {whose}"
                )));
            }
        }

        // Split the modules apart so the walk can hand out each one's
        // statements without cloning them while still reading its import edges.
        // Only a local module's statements are copied, once, for startup.
        let count = self.modules.len();
        let mut imports: Vec<Vec<Symbol>> = Vec::with_capacity(count);
        let mut stmts: Vec<Option<Vec<Stmt>>> = Vec::with_capacity(count);
        let mut local: Vec<bool> = Vec::with_capacity(count);
        for module in self.modules {
            imports.push(module.imports);
            stmts.push(Some(module.stmts));
            local.push(module.remote_peer.is_none());
        }

        // Iterative DFS post-order -- import chains are user-controlled depth,
        // so this must not recurse. `done` marks emitted modules; `on_stack`
        // breaks import cycles, which the type checker reports properly once it
        // can see the services (a better diagnostic than looping here).
        let mut ordered: Vec<Stmt> = Vec::new();
        let mut local_ordered: Vec<Stmt> = Vec::new();
        let mut peer_updates: Vec<Stmt> = Vec::new();
        let mut done = vec![false; count];
        let mut on_stack = vec![false; count];

        for root in 0..count {
            if done[root] {
                continue;
            }
            // (module, whether its dependencies have been pushed already)
            let mut stack: Vec<(usize, bool)> = vec![(root, false)];
            while let Some((idx, expanded)) = stack.pop() {
                if done[idx] {
                    continue;
                }
                if expanded {
                    done[idx] = true;
                    on_stack[idx] = false;
                    if let Some(module_stmts) = stmts[idx].take() {
                        if local[idx] {
                            local_ordered.extend_from_slice(&module_stmts);
                            ordered.extend(module_stmts);
                        } else {
                            for stmt in module_stmts {
                                match stmt {
                                    Stmt::Update { .. } | Stmt::Atomic { .. } => {
                                        peer_updates.push(stmt)
                                    }
                                    Stmt::Service { name, .. }
                                        if self.local_declares.contains(&name) => {}
                                    _ => ordered.push(stmt),
                                }
                            }
                        }
                    }
                    continue;
                }
                on_stack[idx] = true;
                stack.push((idx, true));
                for dep_svc in &imports[idx] {
                    // An import naming a service declared by the root program
                    // has no module here; nothing to order against.
                    if let Some(&dep) = owner.get(dep_svc) {
                        if dep != idx && !done[dep] && !on_stack[dep] {
                            stack.push((dep, false));
                        }
                    }
                }
            }
        }

        let is_peer_service = |stmt: &Stmt| matches!(stmt, Stmt::Service { name, .. } if !self.local_declares.contains(name));
        let peer_services: Vec<Stmt> = ordered
            .iter()
            .filter(|stmt| is_peer_service(stmt))
            .cloned()
            .collect();
        let folded = apply_updates_to_ast(&peer_services, &peer_updates).map_err(|name| {
            Error::Message(format!(
                "a module fetched from a peer updates service '{}', which that peer does not serve",
                self.interner.get(name)
            ))
        })?;
        // Folding preserves the declarations' order, including repeated names.
        for (stmt, service) in ordered
            .iter_mut()
            .filter(|stmt| is_peer_service(stmt))
            .zip(folded)
        {
            *stmt = service;
        }
        Ok((ordered, local_ordered))
    }

    /// Services owned by a peer because a network-fetched module declares them
    ///
    /// A module fetched from a peer is that peer's own program, so it serves
    /// every service the module declares. Only the service actually named by
    /// an `-i` flag is registered from the command line; a sibling declared in
    /// the same file has no flag of its own and would otherwise be taken for a
    /// local service and instantiated here as a divergent copy.
    ///
    /// Keyed by service name, valued by the URL serving it, so the result
    /// merges directly into the `-i` map. Empty unless imports were fetched
    /// over the network: a module read from local disk is served by this node.
    ///
    /// A name declared by the root program or a disk module is never reported,
    /// even when a peer's module declares it too: this node serves its own
    /// declaration.
    ///
    /// Returns:
    ///   `HashMap<String, String>`: Service name to serving URL
    pub fn remote_service_owners(&self) -> HashMap<String, String> {
        let mut owners = HashMap::new();
        for module in &self.modules {
            if let Some(peer) = &module.remote_peer {
                for declared in &module.declares {
                    if self.local_declares.contains(declared) {
                        continue;
                    }
                    let name = self.interner.get(*declared).to_string();
                    let url = format!("{}/{}", peer.0, name);
                    owners.insert(name, url);
                }
            }
        }
        owners
    }

    /// Private helper to resolve a single import symbol
    fn resolve_import(
        &mut self,
        service_sym: Symbol,
        base_dir: &Path,
    ) -> Result<Vec<ImportCommand>> {
        if self.visited_services.contains(&service_sym) {
            return Ok(Vec::new());
        }

        self.visited_services.insert(service_sym);
        let service_name = self.interner.get(service_sym).to_string();

        if !self.my_addr.is_empty() {
            if let Some(target_url) = self.remote_url_map.get(&service_name).cloned() {
                return Ok(vec![self.request_service(service_name, target_url, 0)]);
            }
        }

        // Local disk resolution fallback
        let file_path = base_dir.join(format!("{}.mkt", service_name));
        let source = std::fs::read_to_string(&file_path).map_err(|e| {
            Error::Message(format!(
                "Failed to read local import file '{:?}': {}",
                file_path, e
            ))
        })?;

        // `record_source`, not `on_recv_source`: the file was just read from
        // disk, so there is no outstanding network request to clear. Going
        // through the network entry point would report it as an unsolicited
        // response on every startup that resolves a local import.
        self.record_source(&source, base_dir, None, service_sym)
    }
}

/// Collect the services `stmts` update, including the ones inside `atomic`
/// blocks: an atomic block commits as one transaction but each `update` in it
/// names a service just the same.
fn collect_update_targets(stmts: &[Stmt], targets: &mut Vec<Symbol>) {
    for stmt in stmts {
        match stmt {
            Stmt::Update { service_name, .. } => targets.push(*service_name),
            Stmt::Atomic { updates } => collect_update_targets(updates, targets),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_id(cmd: &ImportCommand) -> u64 {
        let NetworkCommand::SendMessage {
            msg: MeerkatMessage::ServiceCodeRequest { request_id, .. },
            ..
        } = &cmd.0
        else {
            panic!("expected an import request")
        };
        *request_id
    }

    fn one_pending_import(interner: &mut Interner, retries: u8) -> (Imports<'_>, u64, MessageId) {
        let ast = parser::parse_string("import A\n", interner).unwrap();
        let peer = "/ip4/127.0.0.1/tcp/9000";
        let urls = HashMap::from([("A".into(), peer.into())]);
        let (mut imports, cmds) = Imports::new(
            interner,
            urls,
            &ast,
            Path::new(""),
            "/ip4/127.0.0.1/tcp/8000",
        )
        .unwrap();
        let sent = MessageId(7);
        imports.register_sent_command(sent, "A".into(), peer.into(), retries);
        (imports, request_id(&cmds[0]), sent)
    }

    #[test]
    fn slow_peer_can_answer_a_retry_after_the_first_attempt_timed_out() {
        use std::time::Duration;

        let mut interner = Interner::new();
        let (mut imports, first, sent) = one_pending_import(&mut interner, 0);
        let start = imports.pending_network[&sent].start_time;
        let timeout = Duration::from_secs(INDIVIDUAL_IMPORT_TIMEOUT_SECS);
        let retry = imports
            .poll_timeouts_at(start + timeout)
            .unwrap()
            .pop()
            .unwrap();
        let current = request_id(&retry);
        let (_, service, url, count) = retry;
        let sent = MessageId(8);
        imports.register_sent_command(sent, service, url, count);

        // Simulate a round trip just longer than the initial deadline.
        let start = imports.pending_network[&sent].start_time;
        let arrival = start + timeout + Duration::from_millis(500);
        assert!(imports.poll_timeouts_at(arrival).unwrap().is_empty());
        imports.on_code_error(first, "late").unwrap();
        imports
            .on_code_response(current, "A.mkt", "service A {}", Path::new(""))
            .unwrap();
        assert!(imports.is_done());
    }

    #[test]
    fn final_import_timeout_reports_the_last_response_window() {
        use std::time::Duration;

        let mut interner = Interner::new();
        let (mut imports, _, sent) = one_pending_import(&mut interner, MAX_IMPORT_RETRIES);
        let seconds = INDIVIDUAL_IMPORT_TIMEOUT_SECS * (1 + u64::from(MAX_IMPORT_RETRIES));
        let deadline = imports.pending_network[&sent].start_time + Duration::from_secs(seconds);
        assert!(imports
            .poll_timeouts_at(deadline - Duration::from_millis(1))
            .unwrap()
            .is_empty());
        let err = imports.poll_timeouts_at(deadline).unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("no reply within {seconds}s")));
    }

    #[test]
    fn only_the_current_import_attempt_can_fail_or_resolve_a_service() {
        let mut interner = Interner::new();
        let ast = parser::parse_string("import A\nimport B\n", &mut interner).unwrap();
        let peer = "/ip4/127.0.0.1/tcp/9000";
        let urls = HashMap::from([("A".into(), peer.into()), ("B".into(), peer.into())]);
        let dir = Path::new("");
        let (mut imports, cmds) =
            Imports::new(&mut interner, urls, &ast, dir, "/ip4/127.0.0.1/tcp/8000").unwrap();
        let a = request_id(&cmds[0]);
        let b = request_id(&cmds[1]);
        let sent = MessageId(7);
        imports.register_sent_command(sent, "A".into(), peer.into(), 0);
        let retry = request_id(&imports.on_send_failure(sent, "timeout").unwrap().unwrap());
        assert_ne!(a, retry);

        imports.on_code_error(a, "late").unwrap();
        imports
            .on_code_response(a, "A.mkt", "service A {}", dir)
            .unwrap();
        // A current request for B cannot supply A either.
        imports
            .on_code_response(b, "A.mkt", "service A {}", dir)
            .unwrap();
        assert_eq!(imports.get_pending_services().len(), 2);

        imports
            .on_code_response(retry, "A.mkt", "service A {}", dir)
            .unwrap();
        assert_eq!(imports.get_pending_services(), ["B"]);
        imports.on_code_error(retry, "already complete").unwrap();
        let err = imports.on_code_error(b, "no B").unwrap_err();
        assert!(err.to_string().contains("no B"));
    }
}
