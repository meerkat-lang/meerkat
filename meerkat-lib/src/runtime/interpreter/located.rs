//! `@service do expr`: build the action the statement runs
//!
//! The operand is evaluated at `service` while this node waits and answers
//! nothing, so it leaves with what it needs from here.
//!
//! Reading this node's members up front works around #213. Once execution is
//! suspendable, the target can read them from this node while it evaluates,
//! and the reads here, with the values put into the code, should go.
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
///   transaction, and its value takes the place of `a.x` in the code. This
///   holds for the part of the operand that is evaluated at once. Inside an
///   action literal or a function, `a.x` stays and is read when that code
///   runs, which can be after a write in the same transaction.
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
    record_receivers(expr, env, &mut names);
    names.sort();
    names.dedup();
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
    rewrite(&mut operand, env, true, manager, tid).await?;
    Ok(Value::ActionClosure {
        stmts: vec![ActionStmt::Do(operand)],
        env: closure_env,
        service_net_id: service_id(manager, service)?,
    })
}

/// Code that was not name-resolved, such as REPL input, writes a field of a
/// record as it writes a member of a service: `r.f`. Collect the receivers
/// that are locals, so that the records travel with the closure
fn record_receivers(expr: &Expr, env: &[(Symbol, Value)], names: &mut Vec<Symbol>) {
    if let Expr::MemberAccess { service_name, .. } = expr {
        if is_local(env, *service_name) {
            names.push(*service_name);
        }
    }
    for child in expr.children() {
        record_receivers(child, env, names);
    }
}

fn is_local(env: &[(Symbol, Value)], name: Symbol) -> bool {
    env.iter().any(|(bound, _)| *bound == name)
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

/// Name every service of another node by its identity and, where `inline`
/// holds, put the value of each member of a service of this node in place of
/// `a.x`. `inline` holds for the part of the operand that is evaluated at
/// once, and ends at an action literal or a function
#[async_recursion::async_recursion(?Send)]
async fn rewrite(
    expr: &mut Expr,
    env: &[(Symbol, Value)],
    inline: bool,
    manager: &mut Manager,
    tid: &TxnId,
) -> Result<(), EvalError> {
    if matches!(expr, Expr::MemberAccess { service_name, .. } if is_local(env, *service_name)) {
        // A field of a local record, which travels in the closure
        return Ok(());
    }
    if let Expr::ServiceAccess { service, member }
    | Expr::MemberAccess {
        service_name: service,
        member_name: member,
    } = expr
    {
        let local = manager.resolve_service_ref(*service);
        if inline && manager.services.contains_key(&local) {
            let val = manager.lookup(*member, local, Some(tid)).await?;
            *expr = Expr::Literal { val };
        } else if let Ok(id) = service_id(manager, *service) {
            // In code that was not name-resolved, a name that is not a service
            // is a record bound inside the operand. It is left alone
            *service = manager.interner.insert_service(&id.0);
        }
        return Ok(());
    }
    let inline = inline && !matches!(expr, Expr::Action(_) | Expr::Func { .. });
    if let Expr::Action(stmts) = expr {
        name_located(stmts, manager)?;
    }
    for child in expr.children_mut() {
        rewrite(child, env, inline, manager, tid).await?;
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
    /// The identity of `c`, a service of another node
    const C: &str =
        "/ip4/10.0.0.9/tcp/9000/p2p/12D3KooWDeszepPpSfcgYGbLos23ZML9bG9GWuxjQa83EPy9oXKj/c";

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
        let url = C;
        manager
            .remote_services
            .insert(c, crate::net::Address::new(url));
        manager
    }

    /// The operand that `@c do <source>` sends, printed, and the names the
    /// closure carries
    async fn operand(
        manager: &mut Manager,
        env: &[(Symbol, Value)],
        source: &str,
    ) -> (String, Vec<Symbol>) {
        let stmts =
            parse_string(&format!("@c do {source};"), &mut manager.interner).expect("parses");
        let Some(Stmt::ActionStmt(ActionStmt::DoAt { service, expr })) = stmts.first() else {
            panic!("expected a located do");
        };
        let tid = TxnId::new(manager.node_id);
        let txn = TxnEntry::new(Transaction::new(tid.clone()));
        manager.txns.insert(tid.clone(), txn);
        let action = located_action(*service, expr, env, manager, &tid)
            .await
            .expect("builds");
        let Value::ActionClosure {
            stmts,
            env,
            service_net_id,
        } = action
        else {
            panic!("expected an action");
        };
        assert_eq!(service_net_id.0, C);
        let [ActionStmt::Do(operand)] = &stmts[..] else {
            panic!("expected `do operand`");
        };
        (
            crate::runtime::update::format_expr(operand, &manager.interner),
            env.into_iter().map(|(name, _)| name).collect(),
        )
    }

    #[tokio::test]
    async fn a_member_of_this_node_is_sent_as_its_value() {
        let mut manager = node().await;
        let (operand, _) = operand(&mut manager, &[], "(if a.x == 7 then c.inc else c.dec)").await;
        assert_eq!(operand, format!("if 7 == 7 then {C}.inc else {C}.dec"));
    }

    #[tokio::test]
    async fn a_member_inside_an_action_literal_is_read_when_it_runs() {
        // The body can run after a write in the same transaction, so `a.x`
        // stays, under the identity of `a`
        let mut manager = node().await;
        let (operand, _) = operand(&mut manager, &[], "action { assert(a.x == 7); }").await;
        assert!(operand.contains(&format!("{NODE}/a.x == 7")), "{operand}");
    }

    #[tokio::test]
    async fn a_field_of_a_local_record_travels_with_the_closure() {
        // Code that was not name-resolved writes `r.f` as it writes a member
        // of a service
        let mut manager = node().await;
        let r = manager.interner.insert("r");
        let f = manager.interner.insert("f");
        let record = Value::Record {
            fields: vec![(f, Value::Int { val: 1 })],
        };
        let (operand, carried) = operand(
            &mut manager,
            &[(r, record)],
            "(if r.f == 1 then c.inc else c.dec)",
        )
        .await;
        assert_eq!(operand, format!("if r.f == 1 then {C}.inc else {C}.dec"));
        assert_eq!(carried, [r]);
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
