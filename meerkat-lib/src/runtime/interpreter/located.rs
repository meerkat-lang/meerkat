//! `@service do expr`: build the action the statement runs
//!
//! The operand is evaluated at `service` while this node waits and answers
//! nothing, so it leaves with everything it needs from here.
use super::evaluator::EvalError;
use crate::ast::{ActionStmt, Expr, Value};
use crate::net::ServiceNetId;
use crate::runtime::graphs::free_var::free_var;
use crate::runtime::interner::Symbol;
use crate::runtime::txn::TxnId;
use crate::runtime::Manager;
use std::collections::HashSet;

/// Build the action that `@service do expr` runs: `do expr` with home `service`
///
/// - A local keeps its bare name and travels as a value in the closure.
/// - A member of a service of this node, written `a.x`, is read here, in this
///   transaction, and its value takes the place of `a.x` in the code.
/// - Any other service is named by its full identity, its node's address
///   plus its name.
pub(super) async fn located_action(
    service: Symbol,
    expr: &Expr,
    env: &[(Symbol, Value)],
    manager: &mut Manager,
    tid: &TxnId,
) -> Result<Value, EvalError> {
    let mut names: Vec<Symbol> = free_var(expr, &HashSet::new()).into_iter().collect();
    names.sort();
    let mut closure_env = Vec::new();
    for name in names {
        // The type checker reports this first, for code it has checked
        let Some((_, value)) = env.iter().rev().find(|(bound, _)| *bound == name) else {
            let name = manager.interner.get(name);
            return Err(EvalError::TypeError(format!(
                "'{name}' is not a local variable: inside `@service do`, write a \
                 member of a service with its service, as in `a.{name}`"
            )));
        };
        closure_env.push((name, value.clone()));
    }
    let mut operand = expr.clone();
    rewrite(&mut operand, manager, tid).await?;
    Ok(Value::ActionClosure {
        stmts: vec![ActionStmt::Do(operand)],
        env: closure_env,
        service_net_id: service_id(manager, service)?,
    })
}

/// The full identity of a service: its own for a service of this node, the
/// node's address plus the name for a remote one. A name that is already an
/// identity, in code that was sent here, stands for itself
fn service_id(manager: &mut Manager, service: Symbol) -> Result<ServiceNetId, EvalError> {
    let service = manager.resolve_service_ref(service);
    if let Some(local) = manager.services.get(&service) {
        return Ok(local.id.clone());
    }
    let name = manager.interner.get(service);
    if name.starts_with('/') {
        return Ok(ServiceNetId::new(name));
    }
    // A service URL is the node's address plus the service's name, and a bare
    // node address is accepted too, so build the identity from both
    let node = manager.remote_addr(service)?;
    Ok(ServiceNetId::new(format!("{}/{}", node.0, name)))
}

/// Put the value of each member of a service of this node in place of `a.x`,
/// and name every other service by its identity
#[async_recursion::async_recursion(?Send)]
async fn rewrite(expr: &mut Expr, manager: &mut Manager, tid: &TxnId) -> Result<(), EvalError> {
    if let Expr::ServiceAccess { service, member }
    | Expr::MemberAccess {
        service_name: service,
        member_name: member,
    } = expr
    {
        let local = manager.resolve_service_ref(*service);
        if manager.services.contains_key(&local) {
            let val = manager.lookup(*member, local, Some(tid)).await?;
            *expr = Expr::Literal { val };
        } else if let Ok(id) = service_id(manager, *service) {
            // Code that was not name-resolved writes a field of a record the
            // same way. A name that is not a service is left alone
            *service = manager.interner.insert_service(&id.0);
        }
        return Ok(());
    }
    if let Expr::Action(stmts) = expr {
        name_located(stmts, manager)?;
    }
    for child in expr.children_mut() {
        rewrite(child, manager, tid).await?;
    }
    Ok(())
}

/// A located `do` nested in the operand names its service by identity too.
/// A service this node does not know is an error here, as it is for the
/// statement itself: sent by name, it could mean another service at the target
fn name_located(stmts: &mut [ActionStmt], manager: &mut Manager) -> Result<(), EvalError> {
    for stmt in stmts {
        match stmt {
            ActionStmt::DoAt { service, .. } => {
                let id = service_id(manager, *service)?;
                *service = manager.interner.insert_service(&id.0);
            }
            ActionStmt::For { body, .. } => name_located(body, manager)?,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::parser::parse_string;
    use crate::runtime::txn::{Transaction, TxnEntry};
    use crate::runtime::{ast::Stmt, Interner};

    const NODE: &str =
        "/ip4/10.0.0.5/tcp/9000/p2p/12D3KooWL3TdAQKRe3dq8jor2mXphoAVjcUUEUurvTf3sZv5qhJw";

    /// A node with a network address, hosting `a` and `b`, that imported `c`
    async fn node() -> Manager {
        let mut interner = Interner::new();
        let ast = parse_string(
            "service a { var x = 7; } service b { pub def inc = action {}; }",
            &mut interner,
        )
        .expect("valid syntax");
        let mut manager = Manager::new(interner);
        manager.set_local_address(NODE.to_string());
        for stmt in ast {
            if let Stmt::Service { name, decls } = stmt {
                manager.create_service(name, decls).await.expect("starts");
            }
        }
        let c = manager.interner.insert("c");
        let url =
            "/ip4/10.0.0.9/tcp/9000/p2p/12D3KooWDeszepPpSfcgYGbLos23ZML9bG9GWuxjQa83EPy9oXKj/c";
        manager
            .remote_services
            .insert(c, crate::net::Address::new(url));
        manager
    }

    /// The operand that `@c do <source>` sends, printed
    async fn operand(manager: &mut Manager, source: &str) -> String {
        let stmts =
            parse_string(&format!("@c do {source};"), &mut manager.interner).expect("parses");
        let Some(Stmt::ActionStmt(ActionStmt::DoAt { service, expr })) = stmts.first() else {
            panic!("expected a located do");
        };
        let tid = TxnId::new(manager.node_id);
        let txn = TxnEntry::new(Transaction::new(tid.clone()));
        manager.txns.insert(tid.clone(), txn);
        let action = located_action(*service, expr, &[], manager, &tid)
            .await
            .expect("builds");
        let Value::ActionClosure {
            stmts,
            service_net_id,
            ..
        } = action
        else {
            panic!("expected an action");
        };
        assert!(service_net_id
            .0
            .ends_with("/p2p/12D3KooWDeszepPpSfcgYGbLos23ZML9bG9GWuxjQa83EPy9oXKj/c"));
        let [ActionStmt::Do(operand)] = &stmts[..] else {
            panic!("expected `do operand`");
        };
        crate::runtime::update::format_expr(operand, &manager.interner)
    }

    #[tokio::test]
    async fn a_member_of_this_node_is_sent_as_its_value() {
        let mut manager = node().await;
        assert_eq!(
            operand(&mut manager, "(if a.x == 7 then c.inc else c.dec)").await,
            format!(
                "if 7 == 7 then {0}.inc else {0}.dec",
                "/ip4/10.0.0.9/tcp/9000/p2p/12D3KooWDeszepPpSfcgYGbLos23ZML9bG9GWuxjQa83EPy9oXKj/c"
            )
        );
    }

    #[tokio::test]
    async fn this_node_knows_its_service_under_another_address() {
        let mut manager = node().await;
        // The same peer id, reached over WebSocket on another port
        let other =
            "/ip4/127.0.0.1/tcp/9001/ws/p2p/12D3KooWL3TdAQKRe3dq8jor2mXphoAVjcUUEUurvTf3sZv5qhJw/a";
        let other = manager.interner.insert_service(other);
        let resolved = manager.resolve_service_ref(other);
        assert_eq!(manager.interner.get(resolved), "a");
        // Another node's service of the same name stays remote
        let far =
            "/ip4/10.0.0.9/tcp/9000/p2p/12D3KooWDeszepPpSfcgYGbLos23ZML9bG9GWuxjQa83EPy9oXKj/a";
        let far = manager.interner.insert_service(far);
        assert_eq!(manager.resolve_service_ref(far), far);
    }
}
