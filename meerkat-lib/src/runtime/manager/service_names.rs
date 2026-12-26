//! How code names services once it has left its node
//!
//! A service is called by the name it has in its node's scope, and another
//! node may know another service by that name, or none. So the code that
//! `@service do` runs names each service by its identity: its node's address
//! plus its name, kept as the text of the service's symbol. An identity means
//! the same service on every node, so code keeps it wherever it goes: into a
//! var, to a third node, or back home in an action. A node recognizes a
//! service it hosts or imports when it uses the identity

use super::Manager;
use crate::net::ServiceNetId;
use crate::runtime::ast::{ActionStmt, Expr, Value};
use crate::runtime::interner::Symbol;
use crate::runtime::interpreter::EvalError;
use std::collections::HashSet;

/// The part of a node's address that identifies it, from its last peer id on: a
/// node can have several addresses
fn peer(address: &str) -> &str {
    &address[address.rfind("/p2p/").unwrap_or(0)..]
}

impl Manager {
    /// Whether `service` is an identity, not a name
    pub(crate) fn is_identity(&self, service: Symbol) -> bool {
        self.interner.get(service).contains('/')
    }

    /// Whether `address` is one of this node's
    pub(crate) fn is_here(&self, address: &str) -> bool {
        peer(address) == peer(&self.local_reply_addr())
    }

    /// The service hosted here that the identity `text` means
    fn hosted(&self, text: &str) -> Option<Symbol> {
        let (address, name) = text.rsplit_once('/')?;
        let mut services = self.services.keys().copied();
        services.find(|&service| self.interner.get(service) == name && self.is_here(address))
    }

    /// The name here of the service an identity means, if this node hosts or
    /// imports it. Any other symbol is itself
    pub(crate) fn scope_name(&self, service: Symbol) -> Symbol {
        let text = self.interner.get(service);
        let Some((address, name)) = text.rsplit_once('/') else {
            return service;
        };
        // Others may know an import by this node's address, as a page does that
        // registers every service at the server it was loaded from
        let imported = || {
            self.remote_services.iter().find_map(|(&import, url)| {
                let known = self.interner.get(import) == name
                    && (self.is_here(address) || peer(&url.node_address(name).0) == peer(address));
                known.then_some(import)
            })
        };
        self.hosted(text).or_else(imported).unwrap_or(service)
    }

    /// The symbol by which to read `service`, as code names it. A service hosted
    /// here goes by its name. Another node's keeps its identity, so that its
    /// owner names the services in a function it answers with (`lookup_reply`).
    /// Inside a def (`in_def`) it goes by its name if it is imported: a def
    /// follows the services in its node's scope
    pub(crate) fn read_target(
        &mut self,
        service: Symbol,
        in_def: bool,
    ) -> Result<Symbol, EvalError> {
        let mut target = self.scope_name(service);
        if target != service && !in_def && !self.services.contains_key(&target) {
            self.name_service(&mut target)?;
        }
        Ok(target)
    }

    /// The service here that is `home`, the home of an action
    pub(crate) fn action_home(&self, home: &ServiceNetId) -> Option<Symbol> {
        self.service_name_for_net_id(home)
            .or_else(|| self.hosted(&home.0))
    }

    /// Name every service in `expr` by its identity. `locals` are the locals in
    /// scope. `members` says whether a bare name that is no local is a member of
    /// the code's own service
    pub(crate) fn name_services(
        &mut self,
        expr: &mut Expr,
        locals: &HashSet<Symbol>,
        members: bool,
    ) -> Result<(), EvalError> {
        // No `_` arm: a new form that names a service must be handled here
        match expr {
            // Parsed code has only integers, booleans and strings here, and
            // name resolution leaves no `MemberAccess`
            Expr::Literal { .. } | Expr::MemberAccess { .. } => {}
            Expr::Variable { name } => self.check_bare(*name, locals, members)?,
            Expr::ServiceAccess { service, .. } => self.name_service(service)?,
            Expr::Html(template) => {
                for embedded in template.embedded_exprs_mut() {
                    self.name_services(embedded, locals, members)?;
                }
            }
            Expr::KeyVal { value: expr, .. }
            | Expr::Unop { expr, .. }
            | Expr::FieldAccess { record: expr, .. } => {
                self.name_services(expr, locals, members)?;
            }
            Expr::Binop { expr1, expr2, .. }
            | Expr::Range {
                start: expr1,
                end: expr2,
            } => {
                self.name_services(expr1, locals, members)?;
                self.name_services(expr2, locals, members)?;
            }
            Expr::Fold {
                table_name,
                operation,
                identity,
                ..
            } => {
                self.check_bare(*table_name, locals, members)?;
                self.name_services(operation, locals, members)?;
                self.name_services(identity, locals, members)?;
            }
            Expr::If { cond, expr1, expr2 } => {
                self.name_services(cond, locals, members)?;
                self.name_services(expr1, locals, members)?;
                self.name_services(expr2, locals, members)?;
            }
            Expr::Func { params, body, .. } => {
                let mut inner = locals.clone();
                inner.extend(params.iter().map(|param| param.name));
                self.name_services(body, &inner, members)?;
            }
            Expr::Map {
                var,
                table_name,
                where_clause,
                body,
            } => {
                self.check_bare(*table_name, locals, members)?;
                let mut inner = locals.clone();
                inner.insert(*var);
                self.name_services(where_clause, &inner, members)?;
                self.name_services(body, &inner, members)?;
            }
            Expr::Call { func, args } => {
                self.name_services(func, locals, members)?;
                for arg in args {
                    self.name_services(arg, locals, members)?;
                }
            }
            Expr::Tuple { val: exprs } | Expr::List(exprs) | Expr::Table { records: exprs, .. } => {
                for expr in exprs {
                    self.name_services(expr, locals, members)?;
                }
            }
            Expr::Action(stmts) => self.name_services_in_stmts(stmts, locals, members)?,
        }
        Ok(())
    }

    fn name_services_in_stmts(
        &mut self,
        stmts: &mut [ActionStmt],
        locals: &HashSet<Symbol>,
        members: bool,
    ) -> Result<(), EvalError> {
        let mut locals = locals.clone();
        for stmt in stmts {
            match stmt {
                ActionStmt::Let { name, expr, .. } => {
                    self.name_services(expr, &locals, members)?;
                    locals.insert(*name);
                }
                ActionStmt::Expr(expr) | ActionStmt::Do(expr) | ActionStmt::Assert(expr, _) => {
                    self.name_services(expr, &locals, members)?;
                }
                ActionStmt::Assign { expr, .. } | ActionStmt::Insert { row: expr, .. } => {
                    // What is written is a member, also if a local has its name
                    if !members {
                        let error = Expr::LOCATED_WRITE_ERROR.to_string();
                        return Err(EvalError::TypeError(error));
                    }
                    self.name_services(expr, &locals, members)?;
                }
                ActionStmt::DoAt { service, expr } => {
                    self.name_service(service)?;
                    // The operand may name no member bare, whatever code holds it
                    self.name_services(expr, &locals, false)?;
                }
                ActionStmt::For {
                    var,
                    iterable,
                    body,
                } => {
                    self.name_services(iterable, &locals, members)?;
                    let mut inner = locals.clone();
                    inner.insert(*var);
                    self.name_services_in_stmts(body, &inner, members)?;
                }
            }
        }
        Ok(())
    }

    /// Name the services in the functions `value` holds: the service each
    /// belongs to and those its body names. An action stays as it is: its code
    /// is in the terms of its home, where it runs, and so is what it captured,
    /// unless a function of another node made it here (#376). A function typed
    /// at the REPL belongs to no service, so it gets `home`: it names no member
    /// bare, so any home does
    pub(crate) fn name_services_in_value(
        &mut self,
        value: &mut Value,
        home: Symbol,
    ) -> Result<(), EvalError> {
        match value {
            Value::Closure {
                params,
                body,
                env,
                service_name,
                ..
            } => {
                let mut locals: HashSet<Symbol> = params.iter().map(|param| param.name).collect();
                locals.extend(env.iter().map(|(name, _)| *name));
                let members = *service_name != Symbol::empty();
                self.name_services(body, &locals, members)?;
                for (_, captured) in env {
                    self.name_services_in_value(captured, home)?;
                }
                if members {
                    self.name_service(service_name)?;
                } else {
                    *service_name = home;
                }
            }
            Value::List { vals } => {
                for val in vals {
                    self.name_services_in_value(val, home)?;
                }
            }
            Value::Record { fields } => {
                for (_, field) in fields {
                    self.name_services_in_value(field, home)?;
                }
            }
            Value::Int { .. }
            | Value::Bool { .. }
            | Value::String { .. }
            | Value::Html(..)
            | Value::Range { .. }
            | Value::ActionClosure { .. } => {}
        }
        Ok(())
    }

    /// Name `service` by its identity
    pub(crate) fn name_service(&mut self, service: &mut Symbol) -> Result<(), EvalError> {
        if self.is_identity(*service) {
            return Ok(());
        }
        let address = if self.services.contains_key(service) {
            self.local_reply_addr()
        } else {
            self.remote_addr(*service)?.0
        };
        let identity = format!("{}/{}", address, self.interner.get(*service));
        *service = self.interner.insert_service(&identity);
        Ok(())
    }

    fn check_bare(
        &self,
        name: Symbol,
        locals: &HashSet<Symbol>,
        members: bool,
    ) -> Result<(), EvalError> {
        if members || locals.contains(&name) {
            return Ok(());
        }
        Err(EvalError::TypeError(format!(
            "'{}' is not a local variable: inside `@service do`, a member is written with its service, as `service.member`",
            self.interner.get(name)
        )))
    }
}
