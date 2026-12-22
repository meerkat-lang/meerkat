use super::evaluator::{eval, EvalContext, EvalError};
use crate::ast::{ActionStmt, Expr, Value};
use crate::net::ServiceNetId;
use crate::runtime::exec::ManagerHandle;
use crate::runtime::graphs::free_var::free_var;
use crate::runtime::interner::Symbol;
use crate::runtime::txn::TxnId;
use crate::runtime::Manager;
use std::collections::HashSet;

/// The effect produced by executing a single statement using `ExecuteEffect`
pub enum ExecuteEffect {
    /// Statement completed with no binding or value
    None,
    /// A `let` binding: the name and value to add to `env`
    Binding(Symbol, Value),
    /// An expression statement was evaluated: the result value
    ExprValue(Value),
}

/// Execute a statement list in order, threading `let` bindings through `env`
///
/// Every caller that runs a sequence of `ActionStmt`s shares this shape: a
/// `let` extends the environment seen by the statements after it, any other
/// statement runs for its effect, and the first error ends the sequence.
///
/// Returns at the first error, leaving `env` holding the bindings made before
/// it. Callers that need that error as a value rather than as an early return
/// -- the transactional paths, which must still commit or abort before they
/// return it -- take it with `.await.err()`.
pub async fn execute_seq(
    stmts: &[ActionStmt],
    env: &mut Vec<(Symbol, Value)>,
    handle: &mut ManagerHandle,
    service_name: Symbol,
    tid: &TxnId,
) -> Result<(), EvalError> {
    for stmt in stmts {
        if let ExecuteEffect::Binding(name, val) =
            execute(stmt, env, handle, service_name, tid).await?
        {
            env.push((name, val));
        }
    }
    Ok(())
}

// async_recursion adds a bare #[must_use] to a fn that returns a boxed Future.
#[allow(clippy::double_must_use)]
#[async_recursion::async_recursion(?Send)]
pub async fn execute(
    stmt: &ActionStmt,
    env: &[(Symbol, Value)],
    handle: &mut ManagerHandle,
    service_name: Symbol,
    tid: &TxnId,
) -> Result<ExecuteEffect, EvalError> {
    let mut ctx = EvalContext {
        handle,
        service_name,
        txn: Some(tid),
    };
    match stmt {
        ActionStmt::Assign { name, expr } => {
            let value = eval(expr, env, &mut ctx).await?;
            let key = ctx
                .handle
                .locking(|m| m.begin_write(service_name, *name, tid))
                .await?;
            ctx.handle.with(|m| m.assign(key, value, tid));
            Ok(ExecuteEffect::None)
        }
        ActionStmt::Do(expr) | ActionStmt::DoAt { expr, .. } => {
            let val = match stmt {
                ActionStmt::DoAt { service, .. } => ctx
                    .handle
                    .with(|m| located_action(*service, expr, env, m))?,
                _ => eval(expr, env, &mut ctx).await?,
            };
            match val {
                Value::ActionClosure {
                    stmts,
                    env: closure_env,
                    service_net_id,
                } => {
                    // `action_home` tells us whether the action's
                    // service is local (`Some` => its in-scope name) or remote
                    // (`None`)
                    // For remote, we ship to the owning node using the address
                    // embedded in the `ServiceNetId`, so it runs even if not
                    // imported into this scope
                    match ctx.handle.with(|m| m.action_home(&service_net_id)) {
                        Some(svc_name) => {
                            let mut exec_env = closure_env;
                            execute_seq(&stmts, &mut exec_env, ctx.handle, svc_name, tid).await?;
                        }
                        None => {
                            // Ship to its owning node under the shared
                            // transaction; the remote node executes
                            // and holds until our `commit` or `abort`
                            ctx.handle
                                .remote_action(&service_net_id, stmts, closure_env, Some(tid))
                                .await?;
                        }
                    }
                    Ok(ExecuteEffect::None)
                }
                _ => Err(EvalError::TypeError("do expects an action".to_string())),
            }
        }
        ActionStmt::Assert(expr, text) => {
            let val = eval(expr, env, &mut ctx).await?;
            match val {
                Value::Bool { val: true } => Ok(ExecuteEffect::None),
                Value::Bool { val: false } => Err(EvalError::AssertionError(text.clone())),
                Value::Int { .. }
                | Value::String { .. }
                | Value::Html(..)
                | Value::Closure { .. }
                | Value::ActionClosure { .. }
                | Value::List { .. }
                | Value::Record { .. }
                | Value::Range { .. } => {
                    Err(EvalError::TypeError("assert expects a boolean".to_string()))
                }
            }
        }
        ActionStmt::Let { name, ty: _, expr } => {
            let val = eval(expr, env, &mut ctx).await?;
            Ok(ExecuteEffect::Binding(*name, val))
        }
        ActionStmt::Expr(expr) => {
            let val = eval(expr, env, &mut ctx).await?;
            Ok(ExecuteEffect::ExprValue(val))
        }
        ActionStmt::Insert { row, table_name } => {
            let row_val = eval(row, env, &mut ctx).await?;
            ctx.handle
                .locking(|m| m.begin_write(service_name, *table_name, tid))
                .await?;
            ctx.handle.with(|m| {
                let names = m
                    .table_field_names(service_name, *table_name)
                    .unwrap_or_default();
                let record = row_to_record(row_val, &names)?;
                m.append_table_row(
                    (service_name, *table_name),
                    Value::Record { fields: record },
                    tid,
                )
            })?;
            Ok(ExecuteEffect::None)
        }
        ActionStmt::For {
            var,
            iterable,
            body,
        } => {
            let iterable_val = eval(iterable, env, &mut ctx).await?;
            let elements: Box<dyn Iterator<Item = Value>> = match iterable_val {
                Value::List { vals } => Box::new(vals.into_iter()),
                Value::Range { start, end } => {
                    Box::new((start..end).map(|v| Value::Int { val: v }))
                }
                _ => {
                    return Err(EvalError::TypeError(
                        "for loop iterable must be a list or range".to_string(),
                    ))
                }
            };
            let mut loop_env = env.to_vec();
            let base_len = loop_env.len();
            for elem in elements {
                loop_env.truncate(base_len);
                loop_env.push((*var, elem));
                execute_seq(body, &mut loop_env, ctx.handle, service_name, tid).await?;
            }
            Ok(ExecuteEffect::None)
        }
    }
}

fn row_to_record(row: Value, names: &[Symbol]) -> Result<Vec<(Symbol, Value)>, EvalError> {
    match row {
        Value::Record { fields } => Ok(fields),
        Value::List { vals } => {
            if vals.len() != names.len() {
                return Err(EvalError::TypeError(
                    "insert row does not match table schema".to_string(),
                ));
            }
            Ok(names.iter().copied().zip(vals).collect())
        }
        other if names.len() == 1 => Ok(vec![(names[0], other)]),
        _ => Err(EvalError::TypeError(
            "insert row must be a record or a positional tuple".to_string(),
        )),
    }
}

/// The action `@service do expr` runs: `do expr` with home `service`, and the
/// locals `expr` names. Wherever `service` is, both name every service by its
/// identity, and a member is written with its service
fn located_action(
    service: Symbol,
    expr: &Expr,
    env: &[(Symbol, Value)],
    manager: &mut Manager,
) -> Result<Value, EvalError> {
    let free = free_var(expr, &HashSet::new());
    // The latest binding of each name: a value it hides stays here
    let mut captured: Vec<(Symbol, Value)> = Vec::new();
    for (name, value) in env.iter().rev() {
        if free.contains(name) && !captured.iter().any(|(other, _)| other == name) {
            captured.push((*name, value.clone()));
        }
    }
    let locals = captured.iter().map(|(name, _)| *name).collect();
    let mut expr = expr.clone();
    manager.name_services(&mut expr, &locals, false)?;
    let mut home = service;
    manager.name_service(&mut home)?;
    for (_, value) in &mut captured {
        manager.name_services_in_value(value, home)?;
    }
    Ok(Value::ActionClosure {
        stmts: vec![ActionStmt::Do(expr)],
        env: captured,
        service_net_id: ServiceNetId::new(manager.interner.get(home)),
    })
}

/// Unit tests for the executor
#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::interner::Interner;

    /// Verify that `EvalError::AssertionError` formats
    /// correctly and is returned upon assertion failure
    #[tokio::test]
    async fn test_assertion_error_execution_and_formatting() {
        let err = EvalError::AssertionError("x == 5".to_string());
        assert_eq!(err.to_string(), "Assertion failed: x == 5");

        let mut handle = ManagerHandle::new(crate::runtime::Manager::new(Interner::new()));
        let stmt = ActionStmt::Assert(
            Expr::Literal {
                val: Value::Bool { val: false },
            },
            "x == 5".to_string(),
        );

        let res = handle.execute_action(Symbol::empty(), &[stmt]).await;

        match res {
            Ok(_) => panic!("Expected assertion to fail"),
            Err(err) => match err {
                EvalError::AssertionError(text) => {
                    assert_eq!(text, "x == 5");
                }
                EvalError::TypeError(_)
                | EvalError::VarNotFound(_)
                | EvalError::ServiceNotFound(_)
                | EvalError::LocalDispatchFailed(_)
                | EvalError::RemoteDispatchFailed(_)
                | EvalError::NotImplemented
                | EvalError::RunningTransaction(_)
                | EvalError::WaitDieAbort(_)
                | EvalError::RuntimeError(_)
                | EvalError::InputNotReady(_) => {
                    panic!("Expected EvalError::AssertionError")
                }
            },
        }
    }
}
