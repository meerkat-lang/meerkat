//! Creating services, and a program's declarations and imports

use super::ManagerHandle;
use crate::runtime::ast::{Decl, Stmt};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::{eval, EvalContext, EvalError};
use crate::runtime::manager::{local_service_names, Creation};
use crate::runtime::txn::TxnId;
use crate::runtime::update;
use std::collections::HashMap;

impl ManagerHandle {
    /// Create service `name` from `decls` in one transaction, replacing any
    /// service of that name. Its initializers may read other services, here
    /// and remote, which stay locked until it commits. It is published only
    /// once its participants have committed, checked against the
    /// declarations installed then; a failure restores what it replaced
    pub async fn create_service(
        &mut self,
        name: Symbol,
        decls: Vec<Decl>,
    ) -> Result<(), EvalError> {
        debug_assert!(
            decls.iter().all(|decl| match decl {
                Decl::VarDecl { val, .. } | Decl::DefDecl { val, .. } => val.is_resolved(),
                Decl::TableDecl { .. } => true,
            }),
            "a service is created only from declarations name resolution rewrote"
        );
        let (tid, execution) = self.with(|m| {
            let tid = TxnId::new(m.node_id);
            let execution = m.enter_txn(&tid);
            (tid, execution)
        });
        let begun = self.locking(|m| m.begin_creation(name, &decls, &tid)).await;
        let mut creation = match begun {
            Ok(creation) => creation,
            Err(e) => {
                self.with(|m| {
                    m.release_all_locks(&tid);
                    m.leave_and_remove_txn(&tid, execution);
                });
                return Err(e);
            }
        };
        let result = self.initialize(&mut creation, decls).await;
        match self.with(|m| m.check_creation(&creation, result)) {
            Ok(graphs) => {
                self.with(|m| m.publish_creation(creation, graphs, execution));
                Ok(())
            }
            Err(e) => {
                // Initialization only reads participants: an abort releases
                // their locks, and once they have committed, discarding the
                // instance is as good as an abort
                if self.with(|m| m.is_txn_pre_commit(&tid)) {
                    self.abort_participants(&tid).await;
                }
                self.with(|m| m.discard_creation(creation, execution));
                Err(e)
            }
        }
    }

    /// Evaluate the members of the service `creation` builds, in order, then
    /// commit what initialization read
    async fn initialize(
        &mut self,
        creation: &mut Creation,
        decls: Vec<Decl>,
    ) -> Result<(), EvalError> {
        self.with(|m| m.install_creation(creation))?;
        let (service, tid) = (creation.name, creation.tid.clone());
        // Initializers read the members before them as members, through the
        // transaction: no member is a local, so no closure captures one
        for decl in decls {
            match decl {
                Decl::TableDecl { name, .. } => self.with(|m| m.add_table(creation, name)),
                Decl::VarDecl { name, val, .. } => {
                    let mut ctx = EvalContext {
                        handle: self,
                        service_name: service,
                        txn: Some(&tid),
                    };
                    let value = eval(&val, &[], &mut ctx).await?;
                    self.with(|m| m.add_var(creation, name, value))
                }
                // A def is evaluated as a read inside a transaction computes
                // it, recording its reads
                Decl::DefDecl { name, val, .. } => {
                    let (value, reads) = self
                        .evaluate_def((service, name), &val, &tid, &mut Vec::new())
                        .await?;
                    self.with(|m| m.add_def(creation, name, val, value, &reads))?
                }
            }
        }
        // Commit only after every initializer succeeds; participant failures
        // take the same rollback path as failed initialization
        self.with(|m| m.begin_commit_txn(&tid))?;
        self.commit_txn(&tid, None).await
    }

    /// Register the parsed `-i <url>` mappings, then run every locally
    /// resolved import. Steps 1-3 of CLI startup; the caller then creates the
    /// services the program declares itself, in program order.
    ///
    /// Shared by every entry point that starts a node from a parsed program, so
    /// the ordering below is established once rather than re-derived per
    /// caller. `unified_ast` must already be set.
    ///
    /// `imports` holds the statements of the imported files this node runs, in
    /// dependency order (`Node::local_imports`). Their services are built and
    /// their updates applied; their other statements are not run here.
    ///
    /// `remote_url_map` maps a service slug to the address serving it. The CLI
    /// builds it from repeated `-i <url>` flags, taking the slug from each
    /// URL's final path segment (`meerkat/src/main.rs`).
    ///
    /// Errors:
    ///   `EvalError`: If instantiating an imported service or applying an
    ///   imported update fails
    pub async fn register_and_instantiate_imports(
        &mut self,
        imports: &[Stmt],
        prog: &[Stmt],
        remote_url_map: &HashMap<String, String>,
    ) -> Result<(), EvalError> {
        // Services declared by this program itself. An import must not
        // instantiate these: the caller creates them from `prog`.
        let local = local_service_names(prog);

        // Register every configured remote service up front, before any import
        // is processed. Doing it lazily as each root `Stmt::Import` is reached
        // makes instantiation order-dependent: an earlier local import walks
        // the whole unified AST, and a remote service it finds there would be
        // built locally as a phantom copy. A remote service reached only
        // transitively has no root `Stmt::Import` at all, so it would never be
        // registered and every read and action would silently target that local
        // copy instead of the owning node.
        //
        // Then collect every locally resolved import, to create before any of
        // this program's own services, in dependency order. The grammar allows
        // `import` to appear after the service that uses it, and static checks
        // accept that because the unified AST is reordered, so creating imports
        // only when their `Stmt::Import` is reached would build `app` before
        // the `dep` it reads and fail with `ServiceNotFound`.
        let mut imported = self.with(|m| {
            m.register_remote_services(remote_url_map, &local);
            let mut imported = HashMap::new();
            for stmt in m.unified_ast() {
                let Stmt::Service { name, decls } = stmt else {
                    continue;
                };
                if local.contains(name) || m.remote_services.contains_key(name) {
                    continue;
                }
                let previous = imported.insert(*name, decls.clone());
                debug_assert!(
                    previous.is_none(),
                    "static checks reject duplicate services"
                );
            }
            imported
        });

        // Run each import's statements in file order, as on a node of its own:
        // a service is built from the declaration collected above, and updates
        // take effect before later services read their members.
        for stmt in imports {
            match stmt {
                Stmt::Service { name, .. } => {
                    let Some(decls) = imported.remove(name) else {
                        continue;
                    };
                    // Created already, unless still initializing elsewhere,
                    // when it may yet fail
                    let created = self.with(|m| {
                        m.services
                            .contains_key(name)
                            .then(|| m.ensure_service_visible(*name, None))
                            .transpose()
                    })?;
                    if created.is_some() {
                        continue;
                    }
                    self.create_service(*name, decls).await?;
                    println!("Imported service '{}'", self.name(*name));
                }
                Stmt::Update { .. } | Stmt::Atomic { .. } => self.run_update(stmt).await?,
                Stmt::Import { .. }
                | Stmt::Connect { .. }
                | Stmt::Test { .. }
                | Stmt::ActionStmt(_)
                | Stmt::Watch { .. } => {}
            }
        }
        Ok(())
    }

    /// Run one top-level declaration of a program as its node starts: a
    /// service is created, an update or an atomic block of updates applied.
    /// Other statements are not declarations and do nothing here. The error
    /// names what failed, as the CLI reports it
    pub async fn run_declaration(&mut self, stmt: &Stmt) -> Result<(), String> {
        match stmt {
            Stmt::Service { name, decls } => {
                self.create_service(*name, decls.clone())
                    .await
                    .map_err(|e| format!("Service error: {}", e))?;
                println!("Service '{}' loaded", self.name(*name));
            }
            Stmt::Update { service_name, .. } => {
                self.run_update(stmt)
                    .await
                    .map_err(|e| format!("Update error: {}", e))?;
                println!("Service '{}' updated", self.name(*service_name));
            }
            Stmt::Atomic { updates } => {
                self.run_update(stmt)
                    .await
                    .map_err(|e| format!("Atomic update error: {}", e))?;
                if !updates.is_empty() {
                    println!(
                        "Atomic update transaction completed ({} updates)",
                        updates.len()
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Run `stmt`, an `update` or `atomic` statement, as a code update that
    /// waits for the first values of the defs it introduces
    pub(crate) async fn run_update(&mut self, stmt: &Stmt) -> Result<(), EvalError> {
        let updates = match stmt {
            Stmt::Update { .. } => vec![stmt.clone()],
            Stmt::Atomic { updates } => updates.clone(),
            _ => return Ok(()),
        };
        if updates.is_empty() {
            return Ok(());
        }
        update::Transaction::new(updates).poll(self).await
    }

    /// Wait until each of `defs`, introduced by a committed code update, has
    /// a first value, or the first-value deadline passes. The `Manager` is
    /// released meanwhile; the runtime completes the wait as values arrive
    pub(crate) async fn await_first_values(
        &mut self,
        defs: Vec<(Symbol, Symbol)>,
    ) -> Result<(), EvalError> {
        self.with(|m| m.hold_for_first_values(defs))
            .await
            .unwrap_or_else(|_| {
                Err(EvalError::LocalDispatchFailed(
                    "The runtime stopped".to_string(),
                ))
            })
    }

    /// The name `symbol` stands for
    pub(crate) fn name(&mut self, symbol: Symbol) -> String {
        self.with(|m| m.interner.get(symbol).to_string())
    }
}
