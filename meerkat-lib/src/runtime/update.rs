//! Atomic update transaction state machine.
//!
//! This module provides the `Transaction` state machine that manages
//! hot-reloading updates on local and distributed services. It isolates
//! staged changes, validates AST and types against the declarations
//! installed when it commits, and applies updates atomically once fully
//! evaluated.

use crate::net::{Address, LockGroup, MeerkatMessage};
use crate::runtime::ast::{apply_updates_to_ast, Decl, Expr, Stmt, Value};
use crate::runtime::exec::ManagerHandle;
use crate::runtime::graphs::analysis::service_declarations;
use crate::runtime::interner::{Interner, Symbol};
use crate::runtime::interpreter::evaluator::{eval, EvalContext, EvalError};
use crate::runtime::manager::Manager;
use crate::runtime::nameres;
use crate::runtime::txn::{TxnExecution, TxnId, VClock};
use std::collections::{HashMap, HashSet};

/// Encapsulates the temporary isolated state during an atomic update
pub struct Transaction {
    updates: Vec<Stmt>,
    values: HashMap<(Symbol, Symbol), Value>,
    txn_id: Option<TxnId>,
    /// Its execution of `txn_id`, if registered when it was admitted
    entered: Option<TxnExecution>,
}

impl Transaction {
    /// Creates a new unstarted atomic update transaction
    ///
    /// Args:
    ///     `updates` (`Vec<Stmt>`): The service updates to apply. An update
    ///         may also be given as `service s { … }`, which adds to or
    ///         replaces the members of `s` as `update s { … }` does
    ///
    /// Returns:
    ///     `Self`: The initialized `Transaction` instance
    pub fn new(updates: Vec<Stmt>) -> Self {
        let updates = updates
            .into_iter()
            .map(|stmt| match stmt {
                Stmt::Service { name, decls } => Stmt::Update {
                    service_name: name,
                    decls,
                },
                stmt => stmt,
            })
            .collect();
        Self {
            updates,
            values: HashMap::new(),
            txn_id: None,
            entered: None,
        }
    }

    /// Creates a new unstarted atomic update transaction bound to an existing lock `TxnId`
    ///
    /// Args:
    ///     `txn_id` (`TxnId`): The transaction ID that acquired the locks
    ///     `updates` (`Vec<Stmt>`): The service updates to apply
    ///
    /// Returns:
    ///     `Self`: The initialized `Transaction` instance
    pub fn new_with_id(txn_id: TxnId, updates: Vec<Stmt>) -> Self {
        Self {
            txn_id: Some(txn_id),
            ..Self::new(updates)
        }
    }

    /// `new_with_id` for an update whose execution of `txn_id` was
    /// registered when it was admitted, so an abort arriving before it runs
    /// finds it
    pub(crate) fn entered(txn_id: TxnId, execution: TxnExecution, updates: Vec<Stmt>) -> Self {
        Self {
            entered: Some(execution),
            ..Self::new_with_id(txn_id, updates)
        }
    }

    /// Applies the update, then waits until every def it introduces has a
    /// first value (see `apply`)
    ///
    /// Args:
    ///     `handle` (`&mut ManagerHandle`): The task's access to the manager
    ///
    /// Returns:
    ///     `Result<(), EvalError>`: `Ok(())` on completion or `Err`
    ///
    /// Raises:
    ///     `EvalError`: If lock acquisition, validation, or eval fails, or a
    ///     committed new def gets no value
    pub async fn poll(&mut self, handle: &mut ManagerHandle) -> Result<(), EvalError> {
        let introduced = self.apply(handle).await?;
        handle.await_first_values(introduced).await
    }

    /// Takes the locks, validates and installs the update, forwards it to the
    /// remote owners it changes, and releases the locks
    ///
    /// Args:
    ///     `handle` (`&mut ManagerHandle`): The task's access to the manager
    ///
    /// Returns:
    ///     `Result<Vec<(Symbol, Symbol)>, EvalError>`: The defs the committed
    ///     update introduces. A def whose inputs only its own publication can
    ///     complete takes its first value after this returns, through ordinary
    ///     propagation (`Manager::first_values`)
    ///
    /// Raises:
    ///     `EvalError`: If lock acquisition, validation, or eval fails
    pub async fn apply(
        &mut self,
        handle: &mut ManagerHandle,
    ) -> Result<Vec<(Symbol, Symbol)>, EvalError> {
        let (given, entered) = (self.txn_id.take(), self.entered.take());
        let (mut tid, mut execution) = handle.with(|m| {
            let tid = given.unwrap_or_else(|| TxnId::new(m.node_id));
            let execution = entered.unwrap_or_else(|| m.enter_txn(&tid));
            let refused = m.check_txn_active(&tid).and_then(|()| {
                if execution.is_nested() {
                    // Only a peer reusing the ID of a transaction executing
                    // here sends this: updates are not action statements,
                    // and a forwarded update carries its own ID. Applying it
                    // would install values read from that transaction's
                    // uncommitted writes
                    return Err(EvalError::RunningTransaction(format!(
                        "cannot apply a code update inside executing transaction {tid:?}"
                    )));
                }
                Ok(())
            });
            match refused {
                Ok(()) => Ok((tid, execution)),
                Err(error) => {
                    m.leave_txn(&tid, execution);
                    Err(error)
                }
            }
        })?;
        let result = self.try_apply(handle, &mut tid, &mut execution).await;
        let result = handle.with(|m| m.finish_txn(&tid, result));
        // Before installation, every failure discards this attempt, including
        // remote locks acquired by initializers and cascading lock requests.
        // After installation, failures cannot roll back the local update.
        if result.is_err() && handle.with(|m| m.is_txn_pre_commit(&tid)) {
            handle.abort_participants(&tid).await;
        }
        handle.with(|m| {
            m.release_all_locks(&tid);
            m.leave_and_remove_txn(&tid, execution);
        });
        result
    }

    /// `apply` up to the release of its locks
    async fn try_apply(
        &mut self,
        handle: &mut ManagerHandle,
        tid: &mut TxnId,
        execution: &mut TxnExecution,
    ) -> Result<Vec<(Symbol, Symbol)>, EvalError> {
        let lock_groups = handle.with(|m| self.lock_groups(m))?;
        loop {
            let lock_res = handle.acquire_lock_group(tid, &lock_groups).await;
            if let Err(e) = handle.with(|m| m.finish_txn(tid, lock_res)) {
                if matches!(e, EvalError::WaitDieAbort(_))
                    && tid.iteration < crate::runtime::manager::MAX_WAIT_DIE_RETRIES
                {
                    handle.with(|m| m.release_all_locks(tid));
                    handle.abort_participants(tid).await;
                    // Abort callbacks during cleanup concern this discarded
                    // attempt, not the fresh transaction ID used by the retry.
                    let next = tid.retry();
                    handle.with(|m| {
                        let previous = std::mem::replace(execution, m.enter_txn(&next));
                        m.leave_and_remove_txn(tid, previous);
                    });
                    *tid = next;
                    continue;
                }
                return Err(e);
            }
            break;
        }

        // Checked against the declarations installed now, before evaluating
        // its initializers, and again when it commits. Each initializer runs
        // as name resolution rewrites it against those declarations
        handle.with(|m| {
            self.patched_ast(m)?;
            nameres::resolve_in(m.unified_ast(), [], &mut self.updates).map_err(|e| {
                EvalError::RuntimeError(format!(
                    "Static check failed on update: {}",
                    e.message(&m.interner)
                ))
            })
        })?;
        for (svc_name, decls) in declared(&self.updates) {
            for decl in decls {
                // `lock_groups` has refused tables
                let Decl::VarDecl { name, val, .. } = decl else {
                    continue;
                };
                let mut ctx = EvalContext {
                    handle,
                    service_name: *svc_name,
                    txn: Some(tid),
                };
                let value = eval(val, &[], &mut ctx).await?;
                self.values.insert((*svc_name, *name), value);
            }
        }

        // Patch the declarations installed when it commits, without yielding:
        // a code update or service creation that committed while the
        // initializers awaited must keep its own
        let (introduced, forwarded) = handle.with(|m| self.install(m, tid))?;

        // Locks are released through `release_locks` in `apply`, after the
        // forwarding, so the transactions waiting for them are granted them
        let mut remote_failure = None;
        for (svc_str, addr, msg) in forwarded {
            let MeerkatMessage::UpdateServiceRequest { request_id, .. } = msg else {
                unreachable!()
            };
            let timeout = format!(
                "Timeout waiting for service update response for '{}'",
                svc_str
            );
            match handle.rpc(addr, msg, request_id, timeout, None).await {
                // No answer, so no confirmed outcome either way
                Err(ref e) => {
                    eprintln!(
                        "Warning: remote service update to {} failed: {}",
                        svc_str, e
                    );
                    remote_failure.get_or_insert(EvalError::RuntimeError(format!(
                        "Remote service update to '{}' was not confirmed and may have \
                                 been applied: {}",
                        svc_str, e
                    )));
                }
                // The owner reports a failed or incomplete update
                Ok(MeerkatMessage::UpdateServiceResponse {
                    error: Some(error), ..
                }) => {
                    remote_failure.get_or_insert(EvalError::RuntimeError(format!(
                        "Remote service update to '{}' failed: {}",
                        svc_str, error
                    )));
                }
                Ok(_) => {}
            }
        }
        // Only releases the participants' locks: they buffered no
        // writes to stamp, and the vars this update changed were
        // stamped in `commit`
        let _ = handle.commit_participants(tid, &VClock::new()).await;

        remote_failure.map_or(Ok(introduced), Err)
    }

    /// The locks the update takes: each member it declares, written, and the
    /// whole of a service it adds a member to, or creates
    fn lock_groups(&self, manager: &Manager) -> Result<HashMap<String, LockGroup>, EvalError> {
        let mut lock_groups: HashMap<String, LockGroup> = HashMap::new();
        for (name, decls) in declared(&self.updates) {
            let svc_name_str = manager.interner.get(*name).to_string();
            let has_new_field = match manager.services.get(name) {
                Some(service) => decls.iter().any(|decl| match decl {
                    Decl::VarDecl { name: n, .. } | Decl::DefDecl { name: n, .. } => {
                        !service.vars.contains_key(n) && !service.defs.contains_key(n)
                    }
                    Decl::TableDecl { .. } => false,
                }),
                // If service doesn't exist yet, request service-level lock
                None => true,
            };
            let mut group = LockGroup {
                service_level_lock: has_new_field,
                reads: HashSet::new(),
                writes: HashSet::new(),
            };
            for decl in decls {
                match decl {
                    Decl::VarDecl { name: var_name, .. } | Decl::DefDecl { name: var_name, .. } => {
                        let var_str = manager.interner.get(*var_name).to_string();
                        group.writes.insert(var_str);
                    }
                    Decl::TableDecl { .. } => {
                        return Err(EvalError::NotImplemented);
                    }
                }
            }
            lock_groups.insert(svc_name_str, group);
        }
        Ok(lock_groups)
    }

    /// Check the update against the declarations installed now, install it,
    /// and enter `Committing`, without yielding. Returns the defs it
    /// introduces, and the requests forwarding it to the remote owners of
    /// the services it updates
    #[allow(clippy::type_complexity)]
    fn install(
        &mut self,
        manager: &mut Manager,
        tid: &TxnId,
    ) -> Result<
        (
            Vec<(Symbol, Symbol)>,
            Vec<(String, Address, MeerkatMessage)>,
        ),
        EvalError,
    > {
        let ast = self.patched_ast(manager)?;
        let introduced = self.unvalued_defs(manager);
        // The declarations passed the static checks; with the remote code
        // the running services hold, their graphs must stay complete and
        // acyclic as well. Those of the services declared may change, as may
        // those of every running service reading a member declared
        let running = manager.running_services();
        let mut services = manager.services_reading(
            declared(&self.updates)
                .flat_map(|(&name, decls)| decls.iter().map(move |decl| (name, decl.name()))),
        );
        services.extend(
            declared(&self.updates)
                .map(|(&name, _)| name)
                .filter(|name| running.contains(name)),
        );
        // The values the declarations evaluated to stand in for those the
        // vars hold
        let staged = self
            .values
            .iter()
            .map(|(&var, value)| (var, value))
            .collect();
        let graphs = manager.graphs_of(&ast, services, &staged);
        manager.check_graphs(&graphs)?;
        // The owner parses the forwarded source. Validate it before committing
        // any local declarations or values.
        let mut remote_updates = Vec::new();
        for (svc_name, decls) in declared(&self.updates) {
            if let Some(addr) = manager.remote_services.get(svc_name).cloned() {
                let source = checked_update_source(*svc_name, decls, &manager.interner)?;
                remote_updates.push((*svc_name, addr, source));
            }
        }
        // Whether it may commit is checked before anything is installed.
        // `commit` is synchronous and only errors before mutating local state,
        // so entering `Committing` afterwards lets `apply` abort participants
        // once on pre-commit failure without sending duplicate `Abort`s.
        manager.check_commit(tid)?;
        self.commit(manager, tid, ast)?;
        manager.begin_commit_txn(tid)?;

        // The staged values and declarations were installed without
        // yielding; their checked graphs are still the ones to install
        manager.install_graphs(graphs);
        manager.retry_deferred_deliveries();
        for (svc_name, decls) in declared(&self.updates) {
            if manager.services.contains_key(svc_name) {
                for decl in decls {
                    match decl {
                        Decl::VarDecl {
                            name: decl_name, ..
                        } => {
                            manager.propagate(*svc_name, *decl_name);
                        }
                        Decl::DefDecl {
                            name: decl_name, ..
                        } => {
                            if manager.recompute_def(*svc_name, *decl_name) {
                                manager.propagate(*svc_name, *decl_name);
                            }
                        }
                        Decl::TableDecl { .. } => {}
                    }
                }
            }
        }
        let forwarded = remote_updates
            .into_iter()
            .map(|(svc_name, addr, source)| {
                let svc_str = manager.interner.get(svc_name).to_string();
                let msg = MeerkatMessage::UpdateServiceRequest {
                    request_id: Manager::next_request_id(),
                    txn_id: Some(tid.clone()),
                    service_name: svc_str.clone(),
                    source,
                    reply_to: manager.local_reply_addr(),
                };
                (svc_str, addr, msg)
            })
            .collect();
        Ok((introduced, forwarded))
    }

    /// The defs this update declares on local services that have no value
    ///
    /// Args:
    ///     `manager` (`&Manager`): The active runtime manager
    ///
    /// Returns:
    ///     `Vec<(Symbol, Symbol)>`: `(service, def)` pairs
    fn unvalued_defs(&self, manager: &Manager) -> Vec<(Symbol, Symbol)> {
        declared(&self.updates)
            .flat_map(|(&svc, decls)| {
                decls.iter().filter_map(move |decl| match decl {
                    Decl::DefDecl { name, .. } => Some((svc, *name)),
                    Decl::VarDecl { .. } | Decl::TableDecl { .. } => None,
                })
            })
            .filter(|(svc, def)| {
                manager
                    .services
                    .get(svc)
                    .is_some_and(|service| !service.vars.contains_key(def))
            })
            .collect()
    }

    /// The installed declarations with this update's applied, statically
    /// checked
    ///
    /// Args:
    ///     `manager` (`&Manager`): The active runtime manager
    ///
    /// Returns:
    ///     `Result<Vec<Stmt>, EvalError>`: The patched declarations
    ///
    /// Raises:
    ///     `EvalError`: If a service it updates is not declared, or the
    ///     static checks fail
    fn patched_ast(&self, manager: &Manager) -> Result<Vec<Stmt>, EvalError> {
        let mut ast =
            apply_updates_to_ast(manager.unified_ast(), &self.updates).map_err(|sym| {
                EvalError::RuntimeError(format!(
                    "Target service '{}' for update not found",
                    manager.interner.get(sym)
                ))
            })?;
        crate::runtime::node::check_program(&mut ast).map_err(|e| {
            EvalError::RuntimeError(format!(
                "Static check failed on update: {}",
                e.message(&manager.interner)
            ))
        })?;
        Ok(ast)
    }

    /// Install the evaluated values and `ast`, the patched declarations, in
    /// `manager`
    ///
    /// Args:
    ///     `manager` (`&mut Manager`): The active runtime manager
    ///     `tid` (`&TxnId`): The update's transaction
    ///     `ast` (`Vec<Stmt>`): The declarations to install
    fn commit(
        &mut self,
        manager: &mut Manager,
        tid: &TxnId,
        ast: Vec<Stmt>,
    ) -> Result<(), EvalError> {
        let write_set: HashSet<_> = self
            .values
            .keys()
            .filter(|(svc, _)| manager.services.contains_key(svc))
            .copied()
            .collect();
        // Include initializer reads and the prior clocks of overwritten vars,
        // and admit the complete stamp before installing values or declarations.
        let clock = if write_set.is_empty() {
            // Remote owners stamp their own writes; this node installs no clock.
            VClock::new()
        } else {
            let read_clock = manager.transaction_history(manager.txn(tid)).0;
            manager.write_clock(read_clock, &write_set)?
        };
        // Every declaration installed by this local commit belongs to the
        // same patch. Its values carry the patch's complete version selection,
        // so downstream joins cannot observe only half of a multi-member edit.
        // Only locally installed declarations allocate generations. Histories
        // also contain peer counters, which must not advance this node's clock:
        // an accepted remote counter at the wire limit would exhaust all later
        // local patches if it participated in this maximum.
        let generation = manager
            .services
            .values()
            .filter_map(|service| {
                service
                    .code_versions
                    .iter()
                    .filter_map(|(member, versions)| {
                        let name = service.code_identity(*member, &manager.interner);
                        versions.reads.get(&name).copied()
                    })
                    .max()
            })
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| EvalError::RuntimeError("code version exhausted".into()))?;
        let mut history: std::collections::BTreeMap<String, u64> = declared(&self.updates)
            .flat_map(|(svc, decls)| decls.iter().map(move |decl| (*svc, decl.name())))
            .filter_map(|(svc, member)| {
                manager
                    .services
                    .get(&svc)
                    .map(|service| (service.code_identity(member, &manager.interner), generation))
            })
            .collect();
        // A later patch includes the earlier patches whose declarations it
        // replaces, and the code histories observed by its initializers. Installed
        // declarations and cached values can differ after a failed recomputation.
        for versions in declared(&self.updates)
            .flat_map(|(svc, decls)| {
                decls.iter().flat_map(|decl| {
                    let service = manager.services.get(svc);
                    [
                        service.and_then(|s| s.code_versions.get(&decl.name())),
                        service.and_then(|s| {
                            s.vars.get(&decl.name()).map(|state| &state.code_versions)
                        }),
                    ]
                    .into_iter()
                    .flatten()
                })
            })
            .chain([&manager.txn(tid).code_history])
        {
            for (name, version) in &versions.history {
                let known = history.entry(name.clone()).or_default();
                *known = (*known).max(*version);
            }
        }
        // Reject an unrepresentable receipt before mutating installed code.
        crate::net::codec::validate_code_versions(&crate::runtime::txn::CodeVersions {
            reads: Default::default(),
            history: history.clone(),
        })
        .map_err(|e| EvalError::RuntimeError(e.to_string()))?;
        for (svc, decls) in declared(&self.updates) {
            if let Some(service) = manager.services.get_mut(svc) {
                for decl in decls {
                    let own = crate::runtime::txn::CodeVersions::installed(
                        service.code_identity(decl.name(), &manager.interner),
                        generation,
                        history.clone(),
                    );
                    service.code_versions.insert(decl.name(), own);
                }
            }
        }
        for ((svc_name, var_name), val) in std::mem::take(&mut self.values) {
            if let Some(service) = manager.services.get_mut(&svc_name) {
                if let Some(var_state) = service.vars.get_mut(&var_name) {
                    var_state.value = val;
                    var_state.vector_clock = clock.clone();
                    var_state.sources = Some(HashSet::from([(svc_name, var_name)]));
                    var_state.code_versions = service.code_versions[&var_name].clone();
                } else {
                    let mut state = crate::runtime::txn::VarState::new(val);
                    state.vector_clock = clock.clone();
                    state.sources = Some(HashSet::from([(svc_name, var_name)]));
                    state.code_versions = service.code_versions[&var_name].clone();
                    service.vars.insert(var_name, state);
                }
            }
        }

        // Only the services it declares change: another service may be
        // initializing, its defs still being installed one by one
        let declarations = service_declarations(&ast);
        for (name, _) in declared(&self.updates) {
            if let (Some(service), Some(Stmt::Service { decls, .. })) =
                (manager.services.get_mut(name), declarations.get(name))
            {
                service.defs = decls
                    .iter()
                    .filter_map(|decl| match decl {
                        Decl::DefDecl { name, val, .. } => Some((*name, val.clone())),
                        _ => None,
                    })
                    .collect();
            }
        }
        manager.install_unified_ast(ast);
        Ok(())
    }
}

/// Format an `ActionStmt` into a valid Meerkat string, resolving symbols with the interner.
pub(crate) fn format_action_stmt(
    stmt: &crate::runtime::ast::ActionStmt,
    interner: &Interner,
) -> String {
    use crate::runtime::ast::ActionStmt;
    match stmt {
        ActionStmt::Let { name, ty, expr } => {
            let name_str = interner.get(*name);
            let expr_str = format_expr(expr, interner);
            if let Some(t) = ty {
                format!("let {}: {} = {}", name_str, t.display(interner), expr_str)
            } else {
                format!("let {} = {}", name_str, expr_str)
            }
        }
        ActionStmt::Expr(expr) => format_expr(expr, interner),
        ActionStmt::Do(expr) => format!("do {}", format_expr(expr, interner)),
        ActionStmt::DoAt { service, expr } => format!(
            "@{} do {}",
            interner.get(*service),
            format_expr(expr, interner)
        ),
        ActionStmt::Assert(expr, _) => format!("assert {}", format_expr(expr, interner)),
        ActionStmt::Assign { name, expr } => {
            format!("{} = {}", interner.get(*name), format_expr(expr, interner))
        }
        ActionStmt::Insert { row, table_name } => {
            format!(
                "insert {} into {}",
                format_expr(row, interner),
                interner.get(*table_name)
            )
        }
        ActionStmt::For {
            var,
            iterable,
            body,
        } => {
            let body_strs: Vec<String> = body
                .iter()
                .map(|s| format_action_stmt(s, interner))
                .collect();
            format!(
                "for {} in {} {{ {} }}",
                interner.get(*var),
                format_expr(iterable, interner),
                body_strs.join("; ")
            )
        }
    }
}

/// Format an action statement so it can be parsed again as part of an action.
///
/// `format_action_stmt` is also used by AST display code, so keep this source
/// serializer separate: the parser requires terminators on several statement
/// forms, while `for` and `insert` statements have none of their own.
fn format_action_stmt_source(
    stmt: &crate::runtime::ast::ActionStmt,
    interner: &Interner,
) -> String {
    use crate::runtime::ast::ActionStmt;

    match stmt {
        ActionStmt::Assert(expr, _) => format!("assert({});", format_expr(expr, interner)),
        ActionStmt::For {
            var,
            iterable,
            body,
        } => {
            let body = body
                .iter()
                .map(|stmt| format_action_stmt_source(stmt, interner))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "for {} in {} {{ {} }}",
                interner.get(*var),
                format_expr(iterable, interner),
                body
            )
        }
        ActionStmt::Insert { .. } => format_action_stmt(stmt, interner),
        _ => format!("{};", format_action_stmt(stmt, interner)),
    }
}

/// Format an `Expr` into a valid Meerkat source code string
///
/// Args:
///     `expr` (`&Expr`): The expression AST node
///     `interner` (`&Interner`): Symbol interner for resolving names
///
/// Returns:
///     `String`: Valid Meerkat expression source string
pub fn format_expr(expr: &Expr, interner: &Interner) -> String {
    match expr {
        Expr::Literal { val } => match val {
            Value::Int { val } => val.to_string(),
            Value::Bool { val } => val.to_string(),
            Value::String { val } => format!("\"{}\"", val),
            Value::Html(h) => h.to_string(),
            Value::Closure { .. }
            | Value::ActionClosure { .. }
            | Value::List { .. }
            | Value::Record { .. }
            | Value::Range { .. } => val.display(interner).to_string(),
        },
        Expr::Html(template) => {
            format!(
                "({})",
                template.format_with(|expr| format_expr(expr, interner))
            )
        }
        Expr::Tuple { val } => {
            let elems: Vec<String> = val.iter().map(|e| format_expr(e, interner)).collect();
            format!("{{{}}}", elems.join(", "))
        }
        Expr::KeyVal { name, value } => {
            format!(
                "{}: {}",
                interner.get(*name),
                format_field_value(value, interner)
            )
        }
        Expr::Variable { name } => interner.get(*name).to_string(),
        Expr::Unop { op, expr } => {
            format!("{}{}", op, format_operator_operand(expr, interner))
        }
        Expr::Binop { op, expr1, expr2 } => format!(
            "{} {} {}",
            format_operator_operand(expr1, interner),
            op,
            format_operator_operand(expr2, interner)
        ),
        Expr::If { cond, expr1, expr2 } => format!(
            "if {} then {} else {}",
            format_expr(cond, interner),
            format_if_branch(expr1, interner),
            format_if_branch(expr2, interner)
        ),
        Expr::Func {
            params,
            body,
            return_ty,
        } => {
            let params_str: Vec<String> = params
                .iter()
                .map(|param| param.format_with_interner(interner))
                .collect();
            if let Some(ref ty) = return_ty {
                format!(
                    "fn({}) -> {}[{}]",
                    params_str.join(", "),
                    ty.display(interner),
                    format_expr(body, interner)
                )
            } else {
                format!(
                    "fn({}) => {}",
                    params_str.join(", "),
                    format_expr(body, interner)
                )
            }
        }
        Expr::Call { func, args } => {
            let arg_strs: Vec<String> = args.iter().map(|a| format_expr(a, interner)).collect();
            format!(
                "{}({})",
                format_postfix_receiver(func, interner),
                arg_strs.join(", ")
            )
        }
        Expr::Action(stmts) => {
            let stmts_str: Vec<String> = stmts
                .iter()
                .map(|stmt| format_action_stmt_source(stmt, interner))
                .collect();
            format!("action {{ {} }}", stmts_str.join(" "))
        }
        Expr::MemberAccess {
            service_name,
            member_name,
        }
        | Expr::ServiceAccess {
            service: service_name,
            member: member_name,
        } => format!(
            "{}.{}",
            interner.get(*service_name),
            interner.get(*member_name)
        ),
        Expr::FieldAccess { record, field } => format!(
            "{}.{}",
            format_postfix_receiver(record, interner),
            interner.get(*field)
        ),
        Expr::Table { records, .. } => {
            let records_str: Vec<String> = records
                .iter()
                .map(|r| match r {
                    Expr::Tuple { .. } => format_expr(r, interner),
                    other => format!("{{{}}}", format_expr(other, interner)),
                })
                .collect();
            format!("[{}]", records_str.join(", "))
        }
        Expr::Fold {
            table_name,
            column_name,
            operation,
            identity,
        } => format!(
            "fold({}.{}, {}, {})",
            interner.get(*table_name),
            interner.get(*column_name),
            format_expr(operation, interner),
            format_expr(identity, interner)
        ),
        Expr::Map {
            var,
            table_name,
            where_clause,
            body,
        } => format!(
            "map ({} in {} where {}) ({})",
            interner.get(*var),
            interner.get(*table_name),
            format_expr(where_clause, interner),
            format_expr(body, interner)
        ),
        Expr::List(exprs) => {
            let elems: Vec<String> = exprs.iter().map(|e| format_expr(e, interner)).collect();
            format!("[{}]", elems.join(", "))
        }
        Expr::Range { start, end } => format!(
            "{}..{}",
            format_expr(start, interner),
            format_expr(end, interner)
        ),
    }
}

fn format_operator_operand(expr: &Expr, interner: &Interner) -> String {
    let source = format_expr(expr, interner);
    // Preserve the tree when a lower-precedence expression is parsed again.
    if matches!(
        expr,
        Expr::Binop { .. } | Expr::If { .. } | Expr::Func { .. }
    ) {
        format!("({source})")
    } else {
        source
    }
}

fn format_if_branch(expr: &Expr, interner: &Interner) -> String {
    let source = format_expr(expr, interner);
    if matches!(expr, Expr::Func { .. }) {
        format!("({source})")
    } else {
        source
    }
}

fn format_field_value(expr: &Expr, interner: &Interner) -> String {
    // Keep grouping for updates forwarded to older parsers that give
    // `name: value` unary precedence and read `{xs: 0..n}` as `{(xs: 0)..n}`.
    if matches!(
        expr,
        Expr::Range { .. } | Expr::Map { .. } | Expr::Fold { .. }
    ) {
        format!("({})", format_expr(expr, interner))
    } else {
        format_operator_operand(expr, interner)
    }
}

fn format_postfix_receiver(expr: &Expr, interner: &Interner) -> String {
    // Calls and field access bind tighter than unary operators. Only these
    // receivers need extra grouping; ordinary arithmetic keeps its spelling.
    if matches!(expr, Expr::Unop { .. }) {
        format!("({})", format_expr(expr, interner))
    } else {
        format_operator_operand(expr, interner)
    }
}

/// Format a `Decl` into a valid Meerkat declaration source code string
///
/// Args:
///     `decl` (`&Decl`): The declaration AST node
///     `interner` (`&Interner`): Symbol interner for resolving names
///
/// Returns:
///     `String`: Valid Meerkat declaration source string
pub fn format_decl(decl: &Decl, interner: &Interner) -> String {
    match decl {
        Decl::VarDecl { name, ty, val } => {
            let name_str = interner.get(*name);
            let val_str = format_expr(val, interner);
            if let Some(t) = ty {
                format!("var {}: {} = {};", name_str, t.display(interner), val_str)
            } else {
                format!("var {} = {};", name_str, val_str)
            }
        }
        Decl::DefDecl {
            name,
            ty,
            val,
            is_pub,
        } => {
            let prefix = if *is_pub { "pub " } else { "" };
            let name_str = interner.get(*name);
            let val_str = format_expr(val, interner);
            if let Some(t) = ty {
                format!(
                    "{}def {}: {} = {};",
                    prefix,
                    name_str,
                    t.display(interner),
                    val_str
                )
            } else {
                format!("{}def {} = {};", prefix, name_str, val_str)
            }
        }
        Decl::TableDecl { name, .. } => {
            format!("table {};", interner.get(*name))
        }
    }
}

/// Format a service update block into valid Meerkat source code string
///
/// Args:
///     `service_name` (`Symbol`): Symbol for service name
///     `decls` (`&[Decl]`): Declarations in update block
///     `interner` (`&Interner`): Symbol interner for resolving names
///
/// Returns:
///     `String`: Valid Meerkat update statement source string
pub fn format_update_source(service_name: Symbol, decls: &[Decl], interner: &Interner) -> String {
    let svc_str = interner.get(service_name);
    let decl_strs: Vec<String> = decls.iter().map(|d| format_decl(d, interner)).collect();
    format!("update {} {{\n  {}\n}}", svc_str, decl_strs.join("\n  "))
}

fn checked_update_source(
    service_name: Symbol,
    decls: &[Decl],
    interner: &Interner,
) -> Result<String, EvalError> {
    let source = format_update_source(service_name, decls, interner);
    crate::runtime::parser::parse_string(&source, &mut interner.clone()).map_err(|error| {
        EvalError::RuntimeError(format!(
            "Cannot forward update for '{}': {error}",
            interner.get(service_name)
        ))
    })?;
    Ok(source)
}

/// The services `updates` declares, each with its declarations
fn declared(updates: &[Stmt]) -> impl Iterator<Item = (&Symbol, &Vec<Decl>)> {
    updates.iter().filter_map(|stmt| match stmt {
        Stmt::Update {
            service_name: name,
            decls,
        } => Some((name, decls)),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ast::Expr;
    use crate::runtime::interner::Interner;
    use crate::runtime::testing::TestNode;
    use crate::runtime::tt::{RecordType, Type};
    use crate::runtime::txn::VarLock;

    fn parse_formatted_expression(source: &str, interner: &mut Interner) -> Expr {
        let program = crate::runtime::parser::parse_string(
            &format!("service fixture {{ def result = {source}; }}"),
            interner,
        )
        .expect("expression must parse");
        let Stmt::Service { decls, .. } = program.into_iter().next().unwrap() else {
            panic!("expected a service");
        };
        let Decl::DefDecl { val, .. } = decls.into_iter().next().unwrap() else {
            panic!("expected an expression declaration");
        };
        val
    }

    #[test]
    fn format_decl_resolves_symbols_in_type_annotations() {
        let mut interner = Interner::new();
        let variable = interner.insert("value");
        let field = interner.insert("payload");
        let service = interner.insert("worker");
        let ty =
            Type::Record(RecordType::new(vec![(field, Type::UnresolvedService(service))]).unwrap());
        let value = Expr::Literal {
            val: Value::Int { val: 1 },
        };

        assert_eq!(
            format_decl(
                &Decl::VarDecl {
                    name: variable,
                    ty: Some(ty.clone()),
                    val: value.clone(),
                },
                &interner,
            ),
            "var value: {payload: unresolved_service(worker)} = 1;"
        );
        assert_eq!(
            format_decl(
                &Decl::DefDecl {
                    name: variable,
                    ty: Some(ty),
                    val: value,
                    is_pub: true,
                },
                &interner,
            ),
            "pub def value: {payload: unresolved_service(worker)} = 1;"
        );
    }

    #[test]
    fn nested_binary_operators_keep_their_tree_after_source_round_trip() {
        let mut interner = Interner::new();
        let operators = ["+", "-", "*", "/", "==", "<", ">", "&&", "||"];
        let mut mismatches = Vec::new();
        for outer in operators {
            for inner in operators {
                for source in [
                    format!("(a {inner} b) {outer} c"),
                    format!("a {outer} (b {inner} c)"),
                ] {
                    let expected = parse_formatted_expression(&source, &mut interner);
                    let rendered = format_expr(&expected, &interner);
                    let actual = parse_formatted_expression(&rendered, &mut interner);
                    if actual != expected {
                        mismatches.push((source, rendered));
                    }
                }
            }
        }
        assert!(mismatches.is_empty(), "grouping changed: {mismatches:?}");
    }

    #[test]
    fn unary_operator_operands_keep_their_tree_after_source_round_trip() {
        let mut interner = Interner::new();
        for source in [
            "!(a && b)",
            "-(a + b)",
            "!((a && b) || c)",
            "-((a + b) * (c - d))",
        ] {
            let expected = parse_formatted_expression(source, &mut interner);
            let rendered = format_expr(&expected, &interner);
            assert_eq!(
                parse_formatted_expression(&rendered, &mut interner),
                expected,
                "{source} -> {rendered}"
            );
        }
    }

    #[test]
    fn update_payload_keeps_operator_grouping_after_source_round_trip() {
        let mut interner = Interner::new();
        let original = crate::runtime::parser::parse_string(
            "update board { def y = (n + 1) * 2; var ready = !(a && b); def z = a - (b - c); }",
            &mut interner,
        )
        .unwrap();
        let Stmt::Update {
            service_name,
            decls,
        } = &original[0]
        else {
            panic!("expected an update");
        };
        let rendered = format_update_source(*service_name, decls, &interner);
        assert_eq!(
            crate::runtime::parser::parse_string(&rendered, &mut interner).unwrap(),
            original
        );
    }

    #[test]
    fn a_located_do_survives_a_source_round_trip() {
        let mut interner = Interner::new();
        let source = "action { @b do (if a.x == 7 then b.inc else b.dec); }";
        let expected = parse_formatted_expression(source, &mut interner);
        let Expr::Action(stmts) = &expected else {
            panic!("expected an action");
        };
        let rendered = format_action_stmt(&stmts[0], &interner);
        let actual =
            parse_formatted_expression(&format!("action {{ {rendered}; }}"), &mut interner);
        assert_eq!(actual, expected, "{rendered}");
    }

    #[test]
    fn flat_operator_source_keeps_its_spelling() {
        let mut interner = Interner::new();
        for source in ["a + b", "a - b", "a && b", "!a", "-a", "a + -b", "--a"] {
            let expression = parse_formatted_expression(source, &mut interner);
            assert_eq!(format_expr(&expression, &interner), source);
        }
    }

    #[test]
    fn function_source_round_trips_parameter_names_from_the_interner() {
        let mut interner = Interner::new();
        for source in [
            "fn(input: int) => input",
            "fn(input: int, fallback) => input",
            "fn(input) => input",
        ] {
            let expression = parse_formatted_expression(source, &mut interner);
            let formatted = format_expr(&expression, &interner);

            assert_eq!(formatted, source);
            assert_eq!(
                parse_formatted_expression(&formatted, &mut interner),
                expression,
                "{source} -> {formatted}"
            );
        }
    }

    #[test]
    fn action_expression_round_trips_every_statement_form() {
        let mut interner = Interner::new();
        let source = "action { let local: int = 1; do consume(local); assert(local > 0); local = local + 1; insert {value: local} into items for item in source { let nested = item; nested = nested + 1; do consume(nested); assert(nested > 0); insert nested into items for inner in source { do consume(inner); } } local; }";
        let expected = parse_formatted_expression(source, &mut interner);
        let rendered = format_expr(&expected, &interner);

        assert!(rendered.starts_with("action {"), "{rendered}");
        assert_eq!(
            parse_formatted_expression(&rendered, &mut interner),
            expected,
            "{source} -> {rendered}"
        );

        let html_source = "(<button>{action { do consume(); }}</button>)";
        let expected_html = parse_formatted_expression(html_source, &mut interner);
        let rendered_html = format_expr(&expected_html, &interner);
        assert_eq!(
            parse_formatted_expression(&rendered_html, &mut interner),
            expected_html,
            "{html_source} -> {rendered_html}"
        );
    }

    #[test]
    fn assertion_source_uses_the_expression_instead_of_diagnostic_text() {
        let mut interner = Interner::new();
        let expr = parse_formatted_expression("local > 0", &mut interner);
        for diagnostic in ["", "a diagnostic message", "local); do evil(); assert(true"] {
            let stmt =
                crate::runtime::ast::ActionStmt::Assert(expr.clone(), diagnostic.to_string());
            let rendered = format_action_stmt_source(&stmt, &interner);
            assert_eq!(rendered, "assert(local > 0);");
            let parsed =
                parse_formatted_expression(&format!("action {{ {rendered} }}"), &mut interner);
            let Expr::Action(stmts) = parsed else {
                panic!("expected an action");
            };
            let [crate::runtime::ast::ActionStmt::Assert(parsed_expr, text)] = stmts.as_slice()
            else {
                panic!("expected a single assertion");
            };
            assert_eq!(parsed_expr, &expr);
            assert_eq!(text, "local > 0");
        }
    }

    #[test]
    fn forwarded_source_is_checked_against_the_assertion_limit() {
        let mut interner = Interner::new();
        let service = interner.insert("worker");
        let name = interner.insert("run");
        let source = format!(
            "action {{ assert([{}] == []); }}",
            vec!["1+1"; 1200].join(",")
        );
        let value = parse_formatted_expression(&source, &mut interner);
        let decl = Decl::DefDecl {
            name,
            ty: None,
            val: value,
            is_pub: false,
        };
        let rendered = format_update_source(service, std::slice::from_ref(&decl), &interner);
        let error = crate::runtime::parser::parse_string(&rendered, &mut interner.clone())
            .expect_err("formatted assertion should exceed the parser limit");
        assert!(
            error.contains("Assertion text exceeds maximum length"),
            "{error}"
        );
        assert!(checked_update_source(service, &[decl], &interner).is_err());

        let value = parse_formatted_expression("action { assert(1 > 0); }", &mut interner);
        let decl = Decl::DefDecl {
            name,
            ty: None,
            val: value,
            is_pub: false,
        };
        assert!(checked_update_source(service, &[decl], &interner).is_ok());
    }

    #[test]
    fn function_operands_keep_their_tree_after_source_round_trip() {
        let mut interner = Interner::new();
        for source in [
            "(fn(x: int) => x)(5)",
            "(fn(x: int) => x) + 1",
            "!(fn(x: int) => x)",
        ] {
            let expected = parse_formatted_expression(source, &mut interner);
            let rendered = format_expr(&expected, &interner);
            assert_eq!(
                parse_formatted_expression(&rendered, &mut interner),
                expected,
                "{source} -> {rendered}"
            );
        }
    }

    #[test]
    fn function_if_branches_keep_their_tree_after_source_round_trip() {
        let mut interner = Interner::new();
        let source = "if true then (fn(x: int) => x) else (fn(y: int) => y)";
        let expected = parse_formatted_expression(source, &mut interner);
        let rendered = format_expr(&expected, &interner);

        assert_eq!(
            parse_formatted_expression(&rendered, &mut interner),
            expected,
            "{source} -> {rendered}"
        );
    }

    #[test]
    fn closure_literal_source_uses_parameter_names_from_the_interner() {
        let mut interner = Interner::new();
        let param_name = interner.insert("input");
        let service_name = interner.insert("fixture");
        let closure = Value::Closure {
            params: vec![crate::runtime::tt::Param {
                name: param_name,
                ty: Some(crate::runtime::tt::Type::Int),
            }],
            body: Box::new(Expr::Variable { name: param_name }),
            env: Vec::new(),
            service_name,
            return_ty: None,
        };

        assert!(
            format_expr(&Expr::Literal { val: closure }, &interner).starts_with("fn(input: int)")
        );
    }

    #[test]
    fn record_and_if_operands_keep_their_spelling() {
        let mut interner = Interner::new();
        for source in [
            "s.r.f",
            "f(1).g",
            "(if c then r else s).f",
            "(if c then a else b) + d",
        ] {
            let expression = parse_formatted_expression(source, &mut interner);
            assert_eq!(format_expr(&expression, &interner), source);
        }
    }

    #[test]
    fn records_and_field_receivers_keep_their_tree_after_source_round_trip() {
        let mut interner = Interner::new();
        for source in [
            "{}",
            "{1, 2}",
            "{f: 1}",
            "{f: 1, g: 2}",
            "{f: 1}.f",
            "{f: 1, g: 2}.f",
            "{f: (1 + 2)}.f",
            "{f: (if b then 1 else 2)}.f",
            "{xs: (0..n)}.xs",
            "{ys: (map (row in t where true) (row.a))}.ys",
            "{r: {f: 1}}.r.f",
            "(if true then {f: 1} else {f: 2}).f",
            "(-a).f",
            "(!a).f",
            "s.r.f",
            "f(1).g",
        ] {
            let expected = parse_formatted_expression(source, &mut interner);
            let rendered = format_expr(&expected, &interner);
            assert_eq!(
                parse_formatted_expression(&rendered, &mut interner),
                expected,
                "{source} -> {rendered}"
            );
        }
    }

    #[test]
    fn call_receivers_keep_their_tree_after_source_round_trip() {
        let mut interner = Interner::new();
        for source in [
            "(if b then f else g)(1)",
            "(-f)(1)",
            "(f + g)(1)",
            "f(1)(2)",
        ] {
            let expected = parse_formatted_expression(source, &mut interner);
            let rendered = format_expr(&expected, &interner);
            assert_eq!(
                parse_formatted_expression(&rendered, &mut interner),
                expected,
                "{source} -> {rendered}"
            );
        }
    }

    /// Test creating a new transaction and validating initial state
    #[test]
    fn test_transaction_new_initialization() {
        let mut interner = Interner::new();
        let svc_sym = interner.insert("s1");
        let var_sym = interner.insert("x");
        let update_stmt = Stmt::Service {
            name: svc_sym,
            decls: vec![Decl::VarDecl {
                name: var_sym,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 42 },
                },
            }],
        };

        let txn = Transaction::new(vec![update_stmt]);
        assert!(txn.txn_id.is_none());
    }

    /// Test lock release when `nameres` fails during update transaction
    ///
    /// Ensures that write locks acquired during transaction initialization
    /// are completely released if name resolution fails on the staged AST
    #[tokio::test]
    async fn test_transaction_poll_releases_locks_on_nameres_failure() {
        let mut node = TestNode::new("service s1 { var x = 10; }").await;

        let update_code = "update s1 { var x = unbound_variable; }";
        let update_ast = node
            .with(|m| crate::runtime::parser::parse_string(update_code, &mut m.interner).unwrap());

        let txn = Transaction::new(update_ast);
        let res = node.poll_update(txn).await;
        assert!(res.is_err());

        let [s1_sym, x_sym] = node.syms(["s1", "x"]);
        node.with(|m| {
            let service = m.services.get(&s1_sym).unwrap();
            let var_state = service.vars.get(&x_sym).unwrap();
            assert!(matches!(var_state.lock, VarLock::Unlocked));
        });
    }

    /// Test lock release when `tt::check` fails during update transaction
    ///
    /// Ensures that write locks acquired during transaction initialization
    /// are completely released if type checking fails on the staged AST
    #[tokio::test]
    async fn test_transaction_poll_releases_locks_on_tt_failure() {
        let mut node = TestNode::new("service s1 { var x = 10; }").await;

        let update_code = "update s1 { var x: string = 42; }";
        let update_ast = node
            .with(|m| crate::runtime::parser::parse_string(update_code, &mut m.interner).unwrap());

        let txn = Transaction::new(update_ast);
        let res = node.poll_update(txn).await;
        assert!(res.is_err());

        let [s1_sym, x_sym] = node.syms(["s1", "x"]);
        node.with(|m| {
            let service = m.services.get(&s1_sym).unwrap();
            let var_state = service.vars.get(&x_sym).unwrap();
            assert!(matches!(var_state.lock, VarLock::Unlocked));
        });
    }

    /// A code update waits for a lock a younger transaction holds, rather
    /// than failing, and applies once that transaction releases it
    #[tokio::test]
    async fn update_waits_for_a_lock_a_younger_transaction_holds() {
        use crate::runtime::txn::Want;
        let mut node = TestNode::new("service s { var x = 0; }").await;
        let [s, x] = node.syms(["s", "x"]);
        let update = node.with(|m| {
            crate::runtime::parser::parse_string("update s { var x = 5; }", &mut m.interner)
                .unwrap()
        });
        let younger = TxnId {
            timestamp: u128::MAX,
            node_id: 1,
            iteration: 0,
        };
        let _execution = node.with(|m| {
            let execution = m.enter_txn(&younger);
            m.lock(&younger, Want::Read(s, x)).unwrap();
            execution
        });
        let result = node
            .run(move |mut h| async move {
                let mut other = h.fork();
                let release = async move {
                    while !other.with(|m| m.txns.keys().any(|tid| m.waits_for_lock(tid))) {
                        tokio::task::yield_now().await;
                    }
                    other.with(|m| m.release_all_locks(&younger));
                };
                let mut update = Transaction::new(update);
                tokio::join!(update.apply(&mut h), release).0
            })
            .await;
        result.unwrap();
        node.with(|m| assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 5 }));
    }

    /// Formatting a `map` or `fold` must produce source that parses back
    /// to the same expression. Remote updates send this text through
    /// `format_update_source`.
    #[test]
    fn test_format_map_and_fold_round_trip() {
        use crate::runtime::ast::BinOp;

        let mut interner = Interner::new();
        let board = interner.insert("board");
        let open = interner.insert("open");
        let total = interner.insert("total");
        let m = interner.insert("m");
        let tasks = interner.insert("tasks");
        let minutes = interner.insert("minutes");
        let add = interner.insert("add");

        let map_expr = Expr::Map {
            var: m,
            table_name: tasks,
            where_clause: Box::new(Expr::Binop {
                op: BinOp::Gt,
                expr1: Box::new(Expr::MemberAccess {
                    service_name: m,
                    member_name: minutes,
                }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 10 },
                }),
            }),
            body: Box::new(Expr::Binop {
                op: BinOp::Add,
                expr1: Box::new(Expr::MemberAccess {
                    service_name: m,
                    member_name: minutes,
                }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            }),
        };
        let fold_expr = Expr::Fold {
            table_name: tasks,
            column_name: minutes,
            operation: Box::new(Expr::Variable { name: add }),
            identity: Box::new(Expr::Literal {
                val: Value::Int { val: 0 },
            }),
        };
        let decls = vec![
            Decl::DefDecl {
                name: open,
                ty: None,
                val: map_expr.clone(),
                is_pub: true,
            },
            Decl::DefDecl {
                name: total,
                ty: None,
                val: fold_expr.clone(),
                is_pub: false,
            },
        ];

        let src = format_update_source(board, &decls, &interner);
        let stmts = crate::runtime::parser::parse_string(&src, &mut interner)
            .unwrap_or_else(|e| panic!("reparse failed: {e}\nsource:\n{src}"));
        let Stmt::Update {
            service_name,
            decls: parsed,
        } = &stmts[0]
        else {
            panic!("expected update, got {stmts:?}");
        };
        assert_eq!(*service_name, board);
        assert_eq!(
            parsed,
            &vec![
                Decl::DefDecl {
                    name: open,
                    ty: None,
                    val: map_expr,
                    is_pub: true,
                },
                Decl::DefDecl {
                    name: total,
                    ty: None,
                    val: fold_expr,
                    is_pub: false,
                },
            ]
        );
    }

    /// An update whose transaction has another execution still running when
    /// it would install, such as a nested lock request, is refused before it
    /// changes anything: values and declarations stay as they were
    #[tokio::test]
    async fn update_refused_commit_installs_nothing() {
        let mut node = TestNode::new("service s { var x = 0; }").await;
        let [s, x] = node.syms(["s", "x"]);
        node.with(|m| {
            let before = m.unified_ast().to_vec();
            let updates =
                crate::runtime::parser::parse_string("update s { var x = 5; }", &mut m.interner)
                    .unwrap();
            let mut update = Transaction::new(updates);
            update.values.insert((s, x), Value::Int { val: 5 });
            let tid = TxnId::new(m.node_id);
            let owner = m.enter_txn(&tid);
            let group = LockGroup {
                service_level_lock: false,
                reads: HashSet::new(),
                writes: HashSet::from(["x".into()]),
            };
            m.lock_locally(&tid, &HashMap::from([("s".into(), group)]))
                .unwrap();
            let nested = m.enter_txn(&tid);
            let refused = update.install(m, &tid);
            assert!(
                matches!(refused, Err(EvalError::RunningTransaction(_))),
                "{:?}",
                refused.map(|_| ())
            );
            assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 0 });
            assert_eq!(m.unified_ast(), before);
            assert_eq!(m.txns[&tid].state, crate::runtime::txn::TxnState::Active);
            drop(nested);
            m.release_all_locks(&tid);
            m.leave_and_remove_txn(&tid, owner);
        });
    }

    /// A node running `program`, and the outcome of applying `updates` to it
    /// as one code update
    async fn updated(program: &str, updates: &str) -> (TestNode, Result<(), EvalError>) {
        let mut node = TestNode::new(program).await;
        let updates =
            node.with(|m| crate::runtime::parser::parse_string(updates, &mut m.interner).unwrap());
        let result = node.poll_update(Transaction::new(updates)).await;
        (node, result)
    }

    fn int(node: &mut TestNode, service: &str, member: &str) -> i32 {
        let [service, member] = node.syms([service, member]);
        match node.stored_value(service, member) {
            Value::Int { val } => val,
            other => panic!("expected an int, got {other:?}"),
        }
    }

    /// Run `body` as an action of `service`
    async fn run(node: &mut TestNode, service: &str, body: &str) -> Result<(), EvalError> {
        let stmts = node
            .with(|m| crate::runtime::testing::parse_action(m, service, &[], body))
            .unwrap();
        let service = node.sym(service);
        node.execute_action(service, &stmts).await
    }

    /// #280: an update's initializers run as name resolution rewrote them, so
    /// a record field is read from the record, not looked up as a service,
    /// in the initializer itself and in a function or action it builds
    #[tokio::test]
    async fn update_initializers_read_record_fields() {
        let (mut node, result) = updated(
            "service s { var r = {a: 1}; var total = 0; }",
            "update s {
                var y = r.a + 1;
                var f = fn () => r.a;
                var act = action { total = total + r.a; };
            }",
        )
        .await;
        result.unwrap();
        assert_eq!(int(&mut node, "s", "y"), 2);
        run(&mut node, "s", "assert(f() == 1); do act;")
            .await
            .unwrap();
        assert_eq!(int(&mut node, "s", "total"), 1);
    }

    /// An initializer still reads another service's member
    #[tokio::test]
    async fn update_initializer_reads_another_service() {
        let (mut node, result) = updated(
            "service t { var z = 3; } service s { var n = 0; }",
            "update s { var y = t.z; }",
        )
        .await;
        result.unwrap();
        assert_eq!(int(&mut node, "s", "y"), 3);
    }

    /// Every declaration of a code update is evaluated, in order, even one a
    /// later update of the same transaction overwrites: its failure fails the
    /// whole update, which installs nothing
    #[tokio::test]
    async fn overwritten_initializer_still_runs() {
        let (mut node, result) = updated(
            "service s { var x = 1; }",
            "update s { var x = 1 / 0; } update s { var x = 5; }",
        )
        .await;
        assert!(result.is_err());
        assert_eq!(int(&mut node, "s", "x"), 1);
    }

    /// A function or action body may read a member declared later in the
    /// same code update, in the same update or a later one, of its own
    /// service or another
    #[tokio::test]
    async fn deferred_bodies_read_members_the_transaction_declares_later() {
        let (mut node, result) = updated(
            "service s { var out = 0; }",
            "update s { pub def get = fn () => y; pub def act = action { out = y; }; var y = 2; }",
        )
        .await;
        result.unwrap();
        run(&mut node, "s", "assert(get() == 2); do act;")
            .await
            .unwrap();
        assert_eq!(int(&mut node, "s", "out"), 2);

        let (mut node, result) = updated(
            "service s { var x = 0; }",
            "update s { pub def get = fn () => y; } update s { var y = 2; }",
        )
        .await;
        result.unwrap();
        run(&mut node, "s", "assert(get() == 2);").await.unwrap();

        let (mut node, result) = updated(
            "service a { var n = 0; } service b { var n = 0; }",
            "update a { pub def f = fn () => b.z; } update b { var z = 3; }",
        )
        .await;
        result.unwrap();
        run(&mut node, "a", "assert(f() == 3);").await.unwrap();
    }

    /// A def runs at commit, after every var initializer, so it may read
    /// another service's member that a later update declares
    #[tokio::test]
    async fn defs_read_members_the_transaction_declares_later() {
        let (mut node, result) = updated(
            "service a { var n = 0; } service b { var n = 0; }",
            "update a { pub def f = b.z; } update b { var z = 3; }",
        )
        .await;
        result.unwrap();
        run(&mut node, "a", "assert(f == 3);").await.unwrap();
    }

    /// An eager initializer sees only the members declared before it: a later
    /// one is not yet there, and a member a later update declares does not
    /// shadow the service it names
    #[tokio::test]
    async fn eager_initializers_see_only_earlier_members() {
        let (_, result) = updated(
            "service s { var x = 0; }",
            "update s { var a = y; var y = 2; }",
        )
        .await;
        assert!(result.is_err());

        let (_, result) = updated(
            "service a { var n = 0; } service b { var n = 0; }",
            "update a { var q = b.z; } update b { var z = 3; }",
        )
        .await;
        assert!(result.is_err());

        let (mut node, result) = updated(
            "service r { var x = 5; } service s { var n = 0; }",
            "update s { var q = r.x; } update s { var r = {x: 1}; }",
        )
        .await;
        result.unwrap();
        assert_eq!(int(&mut node, "s", "q"), 5);
    }
}
