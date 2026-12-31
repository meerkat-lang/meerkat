use crate::ast::{BinOp, Expr, UnOp, Value};
use crate::runtime::exec::ManagerHandle;
use crate::runtime::graphs::free_var::free_var;
use crate::runtime::interner::Symbol;
use crate::runtime::txn::{Computing, TxnId};
use crate::runtime::Manager;
use futures::FutureExt;
use std::collections::{HashMap, HashSet};

#[derive(Debug)]
pub enum EvalError {
    TypeError(String),
    VarNotFound(String),
    ServiceNotFound(String),
    LocalDispatchFailed(String),
    RemoteDispatchFailed(String),
    NotImplemented,
    WaitDieAbort(String),
    RunningTransaction(String),
    AssertionError(String),
    RuntimeError(String),
    InputNotReady(String),
}

/// Prefix preserved when forwarding refusals and abort errors of transactions.
pub const RUNNING_TRANSACTION_PREFIX: &str = "Running transaction: ";

/// The text `EvalError::WaitDieAbort` displays itself with.
///
/// Errors cross the wire as `Display` text, so this prefix is the only thing
/// that tells the originator a remote failure was a lock conflict rather than a
/// terminal error (see `Manager::remote_error`). Kept next to the `Display`
/// impl so the two cannot drift apart.
pub const WAIT_DIE_DISPLAY_PREFIX: &str = "Wait-die abort: ";

/// Implement the `Display` trait for the `EvalError` type
///
/// This prints user-facing descriptions of evaluator errors
impl std::fmt::Display for EvalError {
    /// Format the evaluation error for display
    ///
    /// Args:
    ///     `f` (`&mut std::fmt::Formatter<'_>`): The formatter target
    ///
    /// Returns:
    ///     `std::fmt::Result`: The result of the formatting operation
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvalError::TypeError(s) => write!(f, "Type error: {}", s),
            EvalError::VarNotFound(s) => write!(f, "Variable not found: {}", s),
            EvalError::ServiceNotFound(s) => write!(f, "Service not found: {}", s),
            EvalError::LocalDispatchFailed(s) => write!(f, "Local dispatch failed: {}", s),
            EvalError::RemoteDispatchFailed(s) => write!(f, "Remote dispatch failed: {}", s),
            EvalError::NotImplemented => write!(f, "Not implemented"),
            EvalError::RunningTransaction(s) => write!(f, "{}{}", RUNNING_TRANSACTION_PREFIX, s),
            EvalError::WaitDieAbort(s) => write!(f, "{}{}", WAIT_DIE_DISPLAY_PREFIX, s),
            EvalError::AssertionError(s) => write!(f, "Assertion failed: {}", s),
            EvalError::RuntimeError(s) => write!(f, "Runtime error: {}", s),
            EvalError::InputNotReady(s) => write!(f, "Reactive input '{}' is not ready", s),
        }
    }
}

impl std::error::Error for EvalError {}

/// Evaluation context represented by `EvalContext`
///
/// Holds the stable execution state that does not change per call
/// frame. The `env` parameter is kept separate since it changes at each
/// function call boundary
pub struct EvalContext<'a> {
    pub handle: &'a mut ManagerHandle,
    pub service_name: Symbol,
    /// Active transaction ID if evaluation is happening inside one
    pub txn: Option<&'a TxnId>,
}

/// How synchronous evaluation (`eval_now`) resolves service-member reads.
#[derive(Clone, Copy)]
pub(crate) enum Snapshot<'a> {
    /// Propagation reads only its selected paired inputs; any other member is
    /// `EvalError::InputNotReady`.
    Inputs(&'a HashMap<(Symbol, Symbol), Value>),
    /// Watch evaluation reads currently stored local values without locks and
    /// rejects remote services immediately (#317).
    Local,
}

enum EvalSource<'a> {
    /// An execution, reaching the `Manager` only between awaits. `frames`
    /// are the defs it is computing on read, innermost last, owned by this
    /// execution rather than its transaction
    Txn {
        handle: &'a mut ManagerHandle,
        tid: Option<&'a TxnId>,
        frames: &'a mut Vec<Computing>,
    },
    Snapshot {
        manager: &'a Manager,
        policy: Snapshot<'a>,
    },
}

struct EvalState<'a> {
    source: EvalSource<'a>,
    service_name: Symbol,
}

impl EvalState<'_> {
    /// Run `f` on the `Manager` without awaiting
    fn inspect<R>(&mut self, f: impl FnOnce(&Manager) -> R) -> R {
        match &mut self.source {
            EvalSource::Txn { handle, .. } => handle.with(|manager| f(manager)),
            EvalSource::Snapshot { manager, .. } => f(manager),
        }
    }

    async fn lookup(&mut self, input: (Symbol, Symbol)) -> Result<Value, EvalError> {
        match &mut self.source {
            // A def's inputs go by the names their services have here
            EvalSource::Snapshot {
                manager,
                policy: Snapshot::Inputs(inputs),
            } => {
                let input = (manager.scope_name(input.0), input.1);
                inputs.get(&input).cloned().ok_or_else(|| {
                    EvalError::InputNotReady(format!(
                        "{}.{}",
                        manager.interner.get(input.0),
                        manager.interner.get(input.1)
                    ))
                })
            }
            EvalSource::Snapshot {
                manager,
                policy: Snapshot::Local,
            } => manager.lookup_stored(manager.scope_name(input.0), input.1),
            EvalSource::Txn {
                handle,
                tid,
                frames,
            } => handle
                .read(input.1, input.0, *tid, frames)
                .await
                .map(|(value, _, _, _)| value),
        }
    }
}

pub async fn eval(
    expr: &Expr,
    env: &[(Symbol, Value)],
    ctx: &mut EvalContext<'_>,
) -> Result<Value, EvalError> {
    eval_in(
        expr,
        env,
        ctx.handle,
        ctx.service_name,
        ctx.txn,
        &mut Vec::new(),
    )
    .await
}

/// `eval`, inside the defs an execution is computing on read
pub(crate) async fn eval_in(
    expr: &Expr,
    env: &[(Symbol, Value)],
    handle: &mut ManagerHandle,
    service_name: Symbol,
    tid: Option<&TxnId>,
    frames: &mut Vec<Computing>,
) -> Result<Value, EvalError> {
    let mut state = EvalState {
        source: EvalSource::Txn {
            handle,
            tid,
            frames,
        },
        service_name,
    };
    eval_inner(expr, env, &mut state).await
}

/// Evaluate `expr` synchronously under `snapshot`.
///
/// Polls the shared evaluator future once via `now_or_never`: `Snapshot`
/// reads never await, so `Pending` is an invariant violation.
pub(crate) fn eval_now(
    expr: &Expr,
    env: &[(Symbol, Value)],
    manager: &Manager,
    service_name: Symbol,
    snapshot: Snapshot<'_>,
) -> Result<Value, EvalError> {
    let mut state = EvalState {
        source: EvalSource::Snapshot {
            manager,
            policy: snapshot,
        },
        service_name,
    };
    eval_inner(expr, env, &mut state)
        .now_or_never()
        .expect("snapshot evaluation must not suspend")
}

/// The bindings of `env` a closure over `free_vars` captures: every local it
/// names, lexically, including one named like a member of its service (#86).
/// Only the latest binding of a name is visible: a value it hides stays here.
/// A free name with no local binding is a member, read when the closure runs
pub(crate) fn capture_env<T: Clone>(
    env: &[(Symbol, T)],
    free_vars: &HashSet<Symbol>,
) -> Vec<(Symbol, T)> {
    let mut retained = HashSet::new();
    let mut captured: Vec<_> = env
        .iter()
        .rev()
        .filter(|(name, _)| free_vars.contains(name) && retained.insert(*name))
        .cloned()
        .collect();
    captured.reverse();
    captured
}

// async_recursion adds a bare #[must_use] to a fn that returns a boxed Future.
#[allow(clippy::double_must_use)]
#[async_recursion::async_recursion(?Send)]
async fn eval_inner(
    expr: &Expr,
    env: &[(Symbol, Value)],
    state: &mut EvalState<'_>,
) -> Result<Value, EvalError> {
    match expr {
        Expr::Literal { val } => Ok(val.clone()),

        Expr::Html(template) => {
            // #39: the evaluator owns evaluation (it has the async context) and
            // the html module owns assembling the value, keeping the template
            // and markup representation encapsulated. Evaluate each embedded
            // expression in order, then hand the values to the template to
            // render. Because the embedded expressions are ordinary Exprs,
            // dependency analysis has tracked them, so the html def is
            // recomputed by propagation when a dependency changes.
            let mut values = Vec::new();
            for e in template.embedded_exprs() {
                values.push(eval_inner(e, env, state).await?);
            }
            state
                .inspect(|manager| template.render(&values, &manager.interner))
                .map(Value::Html)
                .ok_or_else(|| {
                    EvalError::RuntimeError("html render: value count mismatch".to_string())
                })
        }

        Expr::Call { func, args } => {
            let func_val = eval_inner(func, env, state).await?;
            // Check arity before evaluating the arguments, so a wrong-arity
            // call fails with this error rather than one an argument raises
            // (#330). `call_closure` checks again for the calls `fold` makes.
            if let Value::Closure { params, .. } = &func_val {
                if params.len() != args.len() {
                    return Err(EvalError::TypeError(format!(
                        "closure expects {} argument(s), got {}",
                        params.len(),
                        args.len()
                    )));
                }
            }
            let mut arg_vals = Vec::new();
            for arg in args {
                arg_vals.push(eval_inner(arg, env, state).await?);
            }
            call_closure(&func_val, arg_vals, state).await
        }

        &Expr::Variable { name } => lookup_name(name, env, state).await,

        Expr::Binop { op, expr1, expr2 } => {
            let val1 = eval_inner(expr1, env, state).await?;
            let val2 = eval_inner(expr2, env, state).await?;
            if *op == BinOp::Eq {
                match (&val1, &val2) {
                    (Value::List { vals: v1 }, Value::List { vals: v2 }) => {
                        return Ok(Value::Bool { val: v1 == v2 });
                    }
                    (Value::Record { .. }, Value::Record { .. }) => {
                        return Ok(Value::Bool { val: val1 == val2 });
                    }
                    (Value::Range { start: s1, end: e1 }, Value::Range { start: s2, end: e2 }) => {
                        // Empty ranges are equal whatever their bounds, since
                        // each of them equals `[]`
                        let both_empty = s1 >= e1 && s2 >= e2;
                        return Ok(Value::Bool {
                            val: both_empty || (s1 == s2 && e1 == e2),
                        });
                    }
                    (Value::List { vals }, Value::Range { start, end })
                    | (Value::Range { start, end }, Value::List { vals }) => {
                        return Ok(Value::Bool {
                            val: list_equals_range(vals, *start, *end),
                        });
                    }
                    _ => {}
                }
            }
            match (op, &val1, &val2) {
                (BinOp::Add, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    let val = v1
                        .checked_add(*v2)
                        .ok_or_else(|| EvalError::RuntimeError("Integer overflow".to_string()))?;
                    Ok(Value::Int { val })
                }
                (BinOp::Sub, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    let val = v1
                        .checked_sub(*v2)
                        .ok_or_else(|| EvalError::RuntimeError("Integer overflow".to_string()))?;
                    Ok(Value::Int { val })
                }
                (BinOp::Mul, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    let val = v1
                        .checked_mul(*v2)
                        .ok_or_else(|| EvalError::RuntimeError("Integer overflow".to_string()))?;
                    Ok(Value::Int { val })
                }
                (BinOp::Div, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    let val = v1.checked_div(*v2).ok_or_else(|| {
                        EvalError::RuntimeError(if *v2 == 0 {
                            "Division by zero".to_string()
                        } else {
                            "Integer overflow".to_string()
                        })
                    })?;
                    Ok(Value::Int { val })
                }
                (BinOp::Eq, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    Ok(Value::Bool { val: v1 == v2 })
                }
                (BinOp::Eq, Value::Bool { val: v1 }, Value::Bool { val: v2 }) => {
                    Ok(Value::Bool { val: v1 == v2 })
                }
                (BinOp::Eq, Value::String { val: v1 }, Value::String { val: v2 }) => {
                    Ok(Value::Bool { val: v1 == v2 })
                }
                (BinOp::Lt, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    Ok(Value::Bool { val: v1 < v2 })
                }
                (BinOp::Gt, Value::Int { val: v1 }, Value::Int { val: v2 }) => {
                    Ok(Value::Bool { val: v1 > v2 })
                }
                (BinOp::And, Value::Bool { val: v1 }, Value::Bool { val: v2 }) => {
                    Ok(Value::Bool { val: *v1 && *v2 })
                }
                (BinOp::Or, Value::Bool { val: v1 }, Value::Bool { val: v2 }) => {
                    Ok(Value::Bool { val: *v1 || *v2 })
                }
                _ => Err(EvalError::TypeError(state.inspect(|manager| {
                    format!(
                        "Type error in binary operation: {} on {} and {}",
                        op,
                        val1.display(&manager.interner),
                        val2.display(&manager.interner)
                    )
                }))),
            }
        }

        Expr::Unop { op, expr } => {
            let val = eval_inner(expr, env, state).await?;
            match (op, val) {
                (UnOp::Neg, Value::Int { val: v }) => {
                    let val = v
                        .checked_neg()
                        .ok_or_else(|| EvalError::RuntimeError("Integer overflow".to_string()))?;
                    Ok(Value::Int { val })
                }
                (UnOp::Not, Value::Bool { val: v }) => Ok(Value::Bool { val: !v }),
                _ => Err(EvalError::TypeError(
                    "Type error in unary operation".to_string(),
                )),
            }
        }

        Expr::If { cond, expr1, expr2 } => {
            let cond_val = eval_inner(cond, env, state).await?;
            match cond_val {
                Value::Bool { val: true } => eval_inner(expr1, env, state).await,
                Value::Bool { val: false } => eval_inner(expr2, env, state).await,
                _ => Err(EvalError::TypeError(
                    "Condition must be boolean".to_string(),
                )),
            }
        }

        Expr::Func {
            params,
            body,
            return_ty,
        } => {
            let var_binded: HashSet<Symbol> = params.iter().map(|p| p.name).collect();
            let free_vars = free_var(body, &var_binded);
            Ok(Value::Closure {
                params: params.clone(),
                body: body.clone(),
                env: capture_env(env, &free_vars),
                service_name: state.service_name,
                return_ty: return_ty.clone(),
            })
        }

        Expr::Action(stmts) => {
            // Use `free_var` on the `Action` expression itself to find
            // free variables; service `vars` or `defs` are looked up fresh via
            // the `manager` at execution time.
            let action_expr = Expr::Action(stmts.clone());
            let free_vars = free_var(&action_expr, &HashSet::new());
            let service = state.service_name;
            let mut captured = capture_env(env, &free_vars);
            // Code that names its service by identity may run on another node
            // than the action's home, so the functions the action captured here
            // are named before it leaves. A def recomputed outside a
            // transaction names none (#376)
            if let EvalSource::Txn { handle, .. } = &mut state.source {
                handle.with(|manager| {
                    if manager.is_identity(service) {
                        for (_, value) in &mut captured {
                            manager.name_services_in_value(value, service)?;
                        }
                    }
                    Ok::<_, EvalError>(())
                })?;
            }
            // Stamp the action with its owning service's identity (which
            // embeds this node's address), so it stays executable wherever
            // the `closure` travels
            let service_net_id = state.inspect(|manager| manager.service_net_id_for_name(service));
            Ok(Value::ActionClosure {
                stmts: stmts.clone(),
                env: captured,
                service_net_id,
            })
        }

        Expr::FieldAccess { record, field } => {
            record_field(&eval_inner(record, env, state).await?, *field)
        }
        &Expr::ServiceAccess { service, member } => state.lookup((service, member)).await,
        // Every path resolves the code it runs; only a peer could send this
        Expr::MemberAccess { .. } => Err(EvalError::RuntimeError(
            "unresolved member access: name resolution has not run".to_string(),
        )),
        Expr::Tuple { val } => eval_tuple(val, env, state).await,
        Expr::KeyVal { name, value } => {
            let v = eval_inner(value, env, state).await?;
            Ok(Value::Record {
                fields: vec![(*name, v)],
            })
        }
        Expr::Table { .. } => Err(EvalError::NotImplemented),
        Expr::Fold {
            table_name,
            column_name,
            operation,
            identity,
        } => eval_fold(*table_name, *column_name, operation, identity, env, state).await,
        Expr::Map {
            var,
            table_name,
            where_clause,
            body,
        } => eval_map(*var, *table_name, where_clause, body, env, state).await,
        Expr::List(exprs) => {
            let mut vals = Vec::new();
            for expr in exprs {
                vals.push(eval_inner(expr, env, state).await?);
            }
            Ok(Value::List { vals })
        }
        Expr::Range { start, end } => {
            let start_val = eval_inner(start, env, state).await?;
            let end_val = eval_inner(end, env, state).await?;
            match (start_val, end_val) {
                (Value::Int { val: s }, Value::Int { val: e }) => {
                    Ok(Value::Range { start: s, end: e })
                }
                _ => Err(EvalError::TypeError(
                    "Range bounds must evaluate to integers".to_string(),
                )),
            }
        }
    }
}

fn record_field(val: &Value, field: Symbol) -> Result<Value, EvalError> {
    match val {
        Value::Record { fields } => fields
            .iter()
            .find(|(k, _)| *k == field)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| EvalError::TypeError("unknown record field".to_string())),
        _ => Err(EvalError::TypeError(
            "member access on a non-record value".to_string(),
        )),
    }
}

/// Whether a list has the same elements as `start..end`
///
/// The range isn't built: its bounds can come from a remote write or from a
/// peer, and a list of all its elements may not fit in memory.
fn list_equals_range(vals: &[Value], start: i32, end: i32) -> bool {
    let range_len = (i64::from(end) - i64::from(start)).max(0);
    i64::try_from(vals.len()) == Ok(range_len)
        && vals
            .iter()
            .zip(start..end)
            .all(|(v, i)| *v == Value::Int { val: i })
}

async fn eval_tuple(
    elems: &[Expr],
    env: &[(Symbol, Value)],
    state: &mut EvalState<'_>,
) -> Result<Value, EvalError> {
    let all_keyvals = elems.iter().all(|e| matches!(e, Expr::KeyVal { .. }));
    if all_keyvals && !elems.is_empty() {
        let mut fields = Vec::new();
        for e in elems {
            let Expr::KeyVal { name, value } = e else {
                unreachable!();
            };
            fields.push((*name, eval_inner(value, env, state).await?));
        }
        return Ok(Value::Record { fields });
    }
    let mut vals = Vec::new();
    for e in elems {
        vals.push(eval_inner(e, env, state).await?);
    }
    Ok(Value::List { vals })
}

async fn lookup_name(
    name: Symbol,
    env: &[(Symbol, Value)],
    state: &mut EvalState<'_>,
) -> Result<Value, EvalError> {
    for (var_name, var_val) in env.iter().rev() {
        if *var_name == name {
            return Ok(var_val.clone());
        }
    }
    state.lookup((state.service_name, name)).await
}

async fn call_closure(
    func: &Value,
    args: Vec<Value>,
    state: &mut EvalState<'_>,
) -> Result<Value, EvalError> {
    let Value::Closure {
        params,
        body,
        env: closure_env,
        service_name: closure_svc,
        ..
    } = func
    else {
        return Err(EvalError::TypeError(
            "Attempting to call a non-function value".to_string(),
        ));
    };
    if params.len() != args.len() {
        return Err(EvalError::TypeError(format!(
            "closure expects {} argument(s), got {}",
            params.len(),
            args.len()
        )));
    }
    // Extend a copy of the captured environment. The body stays borrowed.
    let mut call_env = closure_env.clone();
    for (param, arg_val) in params.iter().zip(args) {
        call_env.push((param.name, arg_val));
    }
    let prev_service = std::mem::replace(&mut state.service_name, *closure_svc);
    let result = eval_inner(body, &call_env, state).await;
    state.service_name = prev_service;
    result
}

async fn eval_fold(
    table_name: Symbol,
    column_name: Symbol,
    operation: &Expr,
    identity: &Expr,
    env: &[(Symbol, Value)],
    state: &mut EvalState<'_>,
) -> Result<Value, EvalError> {
    let table = lookup_name(table_name, env, state).await?;
    let rows = match table {
        Value::List { vals } => vals,
        _ => {
            return Err(EvalError::TypeError(
                "fold expects a table (list of rows)".to_string(),
            ))
        }
    };
    let op = eval_inner(operation, env, state).await?;
    let mut acc = eval_inner(identity, env, state).await?;
    for row in rows {
        let item = record_field(&row, column_name)?;
        acc = match &op {
            Value::Closure { params, .. } if params.len() == 2 => {
                call_closure(&op, vec![acc, item], state).await?
            }
            Value::Closure { params, .. } if params.len() == 1 => {
                let inner = call_closure(&op, vec![acc], state).await?;
                call_closure(&inner, vec![item], state).await?
            }
            _ => {
                return Err(EvalError::TypeError(
                    "fold operation must be a function".to_string(),
                ))
            }
        };
    }
    Ok(acc)
}

async fn eval_map(
    var: Symbol,
    table_name: Symbol,
    where_clause: &Expr,
    body: &Expr,
    env: &[(Symbol, Value)],
    state: &mut EvalState<'_>,
) -> Result<Value, EvalError> {
    let table = lookup_name(table_name, env, state).await?;
    let rows = match table {
        Value::List { vals } => vals,
        _ => {
            return Err(EvalError::TypeError(
                "map expects a table (list of rows)".to_string(),
            ))
        }
    };
    let mut out = Vec::new();
    let mut row_env = env.to_vec();
    row_env.push((var, Value::Int { val: 0 }));
    let row_idx = row_env.len() - 1;
    for row in rows {
        row_env[row_idx] = (var, row);
        match eval_inner(where_clause, &row_env, state).await? {
            Value::Bool { val: true } => out.push(eval_inner(body, &row_env, state).await?),
            Value::Bool { val: false } => {}
            _ => {
                return Err(EvalError::TypeError(
                    "map where clause must be boolean".to_string(),
                ))
            }
        }
    }
    Ok(Value::List { vals: out })
}

/// Unit tests for the evaluator
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ActionStmt, BinOp, Expr, Value};
    use crate::runtime::interner::Interner;
    use crate::runtime::tt::Param;
    use crate::runtime::Manager;

    /// Verify that evaluating a literal expression returns the expected runtime `Value`
    #[tokio::test]
    async fn test_literal() {
        let manager = Manager::new(Interner::new());
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let expr = Expr::Literal {
            val: Value::Int { val: 42 },
        };
        let result = eval(&expr, &[], &mut ctx).await.unwrap();
        assert_eq!(result, Value::Int { val: 42 });
    }

    /// Verify that evaluating a binary add operation returns the sum of the numbers
    #[tokio::test]
    async fn test_binop_add() {
        let manager = Manager::new(Interner::new());
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let expr = Expr::Binop {
            op: BinOp::Add,
            expr1: Box::new(Expr::Literal {
                val: Value::Int { val: 2 },
            }),
            expr2: Box::new(Expr::Literal {
                val: Value::Int { val: 3 },
            }),
        };
        let result = eval(&expr, &[], &mut ctx).await.unwrap();
        assert_eq!(result, Value::Int { val: 5 });
    }

    /// Verify that defining a function and calling it yields the expected computed `Value`
    #[tokio::test]
    async fn test_func_and_call() {
        let mut manager = Manager::new(Interner::new());
        let x = manager.interner.insert("x");
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let func_expr = Expr::Func {
            params: vec![Param { name: x, ty: None }],
            body: Box::new(Expr::Binop {
                op: BinOp::Add,
                expr1: Box::new(Expr::Variable { name: x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 10 },
                }),
            }),
            return_ty: None,
        };
        let call_expr = Expr::Call {
            func: Box::new(func_expr),
            args: vec![Expr::Literal {
                val: Value::Int { val: 5 },
            }],
        };
        let result = eval(&call_expr, &[], &mut ctx).await.unwrap();
        assert_eq!(result, Value::Int { val: 15 });
    }

    /// Calling a closure with a different number of arguments than it has parameters must be a TypeError
    #[tokio::test]
    async fn test_closure_arity_mismatch_is_error() {
        let mut manager = Manager::new(Interner::new());
        let x = manager.interner.insert("x");
        let missing = manager.interner.insert("missing");
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let func_expr = Expr::Func {
            params: vec![Param { name: x, ty: None }],
            body: Box::new(Expr::Variable { name: x }),
            return_ty: None,
        };
        let call_expr = Expr::Call {
            func: Box::new(func_expr),
            args: vec![
                Expr::Literal {
                    val: Value::Int { val: 5 },
                },
                Expr::Variable { name: missing },
            ],
        };
        let result = eval(&call_expr, &[], &mut ctx).await;
        match result {
            Err(EvalError::TypeError(message)) => {
                assert_eq!(message, "closure expects 1 argument(s), got 2")
            }
            other => panic!("arity mismatch should be a TypeError, got {:?}", other),
        }
    }

    /// Verify that evaluating an action statement block produces an action `Value::ActionClosure`
    #[tokio::test]
    async fn test_action_creation() {
        let mut manager = Manager::new(Interner::new());
        let var_name = manager.interner.insert("var_name");
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let action_expr = Expr::Action(vec![ActionStmt::Assign {
            name: var_name,
            expr: Expr::Literal {
                val: Value::Int { val: 5 },
            },
        }]);
        let result = eval(&action_expr, &[], &mut ctx).await.unwrap();
        match result {
            Value::ActionClosure { stmts, .. } => assert_eq!(stmts.len(), 1),
            _ => panic!("Expected ActionClosure"),
        }
    }

    /// Verify that created `Value::Closure`s capture only their referenced free variables from the environment
    #[tokio::test]
    async fn test_closure_captures_only_free_vars() {
        let mut manager = Manager::new(Interner::new());
        let v1 = manager.interner.insert("v1");
        let v2 = manager.interner.insert("v2");
        let v3 = manager.interner.insert("v3");
        let v4 = manager.interner.insert("v4");
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let env = vec![
            (v1, Value::Int { val: 1 }),
            (v2, Value::Int { val: 2 }),
            (v3, Value::Int { val: 3 }),
        ];
        let func_expr = Expr::Func {
            params: vec![Param { name: v4, ty: None }],
            body: Box::new(Expr::Binop {
                op: BinOp::Add,
                expr1: Box::new(Expr::Variable { name: v4 }),
                expr2: Box::new(Expr::Variable { name: v1 }),
            }),
            return_ty: None,
        };
        let result = eval(&func_expr, &env, &mut ctx).await.unwrap();
        match result {
            Value::Closure {
                params,
                body: _,
                env: captured_env,
                ..
            } => {
                assert_eq!(params.len(), 1);
                assert_eq!(captured_env.len(), 1);
                assert_eq!(captured_env[0].0, v1);
                assert_eq!(captured_env[0].1, Value::Int { val: 1 });
            }
            _ => panic!("Expected Closure"),
        }
    }

    #[tokio::test]
    async fn test_division_by_zero_returns_runtime_error() {
        let manager = Manager::new(Interner::new());
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let expr = Expr::Binop {
            op: BinOp::Div,
            expr1: Box::new(Expr::Literal {
                val: Value::Int { val: 42 },
            }),
            expr2: Box::new(Expr::Literal {
                val: Value::Int { val: 0 },
            }),
        };
        let result = eval(&expr, &[], &mut ctx).await;
        match result {
            Err(EvalError::RuntimeError(ref s)) => assert_eq!(s, "Division by zero"),
            other => panic!("Expected Err(EvalError::RuntimeError), got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_division_overflow_returns_runtime_error() {
        let manager = Manager::new(Interner::new());
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let expr = Expr::Binop {
            op: BinOp::Div,
            expr1: Box::new(Expr::Literal {
                val: Value::Int { val: i32::MIN },
            }),
            expr2: Box::new(Expr::Literal {
                val: Value::Int { val: -1 },
            }),
        };
        let result = eval(&expr, &[], &mut ctx).await;
        match result {
            Err(EvalError::RuntimeError(ref s)) => assert_eq!(s, "Integer overflow"),
            other => panic!("Expected Err(EvalError::RuntimeError), got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_int_add_sub_mul_neg_overflow_returns_runtime_error() {
        let cases = vec![
            (
                Expr::Binop {
                    op: BinOp::Add,
                    expr1: Box::new(Expr::Literal {
                        val: Value::Int { val: i32::MAX },
                    }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                "add",
            ),
            (
                Expr::Binop {
                    op: BinOp::Sub,
                    expr1: Box::new(Expr::Literal {
                        val: Value::Int { val: i32::MIN },
                    }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                "sub",
            ),
            (
                Expr::Binop {
                    op: BinOp::Mul,
                    expr1: Box::new(Expr::Literal {
                        val: Value::Int { val: i32::MAX },
                    }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 2 },
                    }),
                },
                "mul",
            ),
            (
                Expr::Unop {
                    op: UnOp::Neg,
                    expr: Box::new(Expr::Literal {
                        val: Value::Int { val: i32::MIN },
                    }),
                },
                "neg",
            ),
        ];
        for (expr, name) in cases {
            let manager = Manager::new(Interner::new());
            let mut handle = ManagerHandle::new(manager);
            let mut ctx = EvalContext {
                handle: &mut handle,
                service_name: Symbol::empty(),
                txn: None,
            };
            let result = eval(&expr, &[], &mut ctx).await;
            match result {
                Err(EvalError::RuntimeError(ref s)) => {
                    assert_eq!(s, "Integer overflow", "{name} overflow")
                }
                other => panic!("Expected Err(EvalError::RuntimeError), got {:?}", other),
            }
        }
    }

    #[tokio::test]
    async fn test_list_and_range_evaluation() {
        let manager = Manager::new(Interner::new());
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };

        // Test list literal [1, 2, 3]
        let list_expr = Expr::List(vec![
            Expr::Literal {
                val: Value::Int { val: 1 },
            },
            Expr::Literal {
                val: Value::Int { val: 2 },
            },
            Expr::Literal {
                val: Value::Int { val: 3 },
            },
        ]);
        let list_val = eval(&list_expr, &[], &mut ctx).await.unwrap();
        assert_eq!(
            list_val,
            Value::List {
                vals: vec![
                    Value::Int { val: 1 },
                    Value::Int { val: 2 },
                    Value::Int { val: 3 },
                ]
            }
        );

        // Test range literal 0..3
        let range_expr = Expr::Range {
            start: Box::new(Expr::Literal {
                val: Value::Int { val: 0 },
            }),
            end: Box::new(Expr::Literal {
                val: Value::Int { val: 3 },
            }),
        };
        let range_val = eval(&range_expr, &[], &mut ctx).await.unwrap();
        assert_eq!(range_val, Value::Range { start: 0, end: 3 });

        // Test equality between list and range
        let eq_expr = Expr::Binop {
            op: BinOp::Eq,
            expr1: Box::new(list_expr),
            expr2: Box::new(range_expr),
        };
        let eq_val = eval(&eq_expr, &[], &mut ctx).await.unwrap();
        assert_eq!(eq_val, Value::Bool { val: false });

        // Test equality between range 1..4 and list [1, 2, 3]
        let range_expr_2 = Expr::Range {
            start: Box::new(Expr::Literal {
                val: Value::Int { val: 1 },
            }),
            end: Box::new(Expr::Literal {
                val: Value::Int { val: 4 },
            }),
        };
        let list_expr_2 = Expr::List(vec![
            Expr::Literal {
                val: Value::Int { val: 1 },
            },
            Expr::Literal {
                val: Value::Int { val: 2 },
            },
            Expr::Literal {
                val: Value::Int { val: 3 },
            },
        ]);
        let eq_expr_2 = Expr::Binop {
            op: BinOp::Eq,
            expr1: Box::new(list_expr_2),
            expr2: Box::new(range_expr_2),
        };
        let eq_val_2 = eval(&eq_expr_2, &[], &mut ctx).await.unwrap();
        assert_eq!(eq_val_2, Value::Bool { val: true });
    }

    /// A list and a range compare by their elements, without building the
    /// range: one with the largest bounds would need far more memory than the
    /// node has.
    #[tokio::test]
    async fn test_list_and_range_equality() {
        let mut handle = ManagerHandle::new(Manager::new(Interner::new()));
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };

        let int = |val: i32| Expr::Literal {
            val: Value::Int { val },
        };
        let list = |vals: &[i32]| Expr::List(vals.iter().map(|n| int(*n)).collect());
        let range = |start: i32, end: i32| Expr::Range {
            start: Box::new(int(start)),
            end: Box::new(int(end)),
        };

        let cases = [
            (list(&[1]), range(0, i32::MAX), false),
            (list(&[1]), range(i32::MIN, i32::MAX), false),
            (list(&[]), range(i32::MAX, i32::MIN), true),
            (list(&[]), range(5, 5), true),
            (list(&[]), range(0, 1), false),
            (list(&[0, 1, 2]), range(0, 3), true),
            (list(&[0, 1, 3]), range(0, 3), false),
            (list(&[0, 1]), range(0, 3), false),
            (list(&[0, 1, 2, 3]), range(0, 3), false),
            (list(&[-1, 0]), range(-1, 1), true),
            (range(0, 0), range(5, 5), true),
            (range(0, 0), range(5, 4), true),
            (range(0, 0), range(0, 1), false),
            (range(0, 3), range(0, 3), true),
            (range(0, 3), range(1, 4), false),
        ];
        for (left, right, expected) in cases {
            for (expr1, expr2) in [(&left, &right), (&right, &left)] {
                let eq = Expr::Binop {
                    op: BinOp::Eq,
                    expr1: Box::new(expr1.clone()),
                    expr2: Box::new(expr2.clone()),
                };
                assert_eq!(
                    eval(&eq, &[], &mut ctx).await.unwrap(),
                    Value::Bool { val: expected },
                    "{expr1:?} == {expr2:?}"
                );
            }
        }
    }

    /// Two records compare by the same equality lists already use for their
    /// elements, so a record and a list of that record agree.
    #[tokio::test]
    async fn test_record_equality_matches_list_equality() {
        let mut manager = Manager::new(Interner::new());
        let id = manager.interner.insert("id");
        let x = manager.interner.insert("x");
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };

        let record = |n: i32| Expr::Tuple {
            val: vec![
                Expr::KeyVal {
                    name: id,
                    value: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                Expr::KeyVal {
                    name: x,
                    value: Box::new(Expr::Literal {
                        val: Value::Int { val: n },
                    }),
                },
            ],
        };
        let eq = |left: Expr, right: Expr| Expr::Binop {
            op: BinOp::Eq,
            expr1: Box::new(left),
            expr2: Box::new(right),
        };

        let same = eval(&eq(record(2), record(2)), &[], &mut ctx)
            .await
            .unwrap();
        assert_eq!(same, Value::Bool { val: true });

        let different = eval(&eq(record(2), record(3)), &[], &mut ctx)
            .await
            .unwrap();
        assert_eq!(different, Value::Bool { val: false });

        let nested = eval(
            &eq(Expr::List(vec![record(2)]), Expr::List(vec![record(2)])),
            &[],
            &mut ctx,
        )
        .await
        .unwrap();
        assert_eq!(nested, Value::Bool { val: true });
    }

    /// Fold applies one borrowed closure to every row. A captured binding
    /// is still visible, and a one-parameter function is applied twice.
    #[tokio::test]
    async fn test_fold_applies_closure_per_row() {
        let mut manager = Manager::new(Interner::new());
        let tasks = manager.interner.insert("tasks");
        let minutes = manager.interner.insert("minutes");
        let acc = manager.interner.insert("acc");
        let item = manager.interner.insert("item");
        let extra = manager.interner.insert("extra");
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let row = |n: i32| Value::Record {
            fields: vec![(minutes, Value::Int { val: n })],
        };
        let env = vec![
            (
                tasks,
                Value::List {
                    vals: vec![row(1), row(2)],
                },
            ),
            (extra, Value::Int { val: 10 }),
        ];
        let add_all = Expr::Binop {
            op: BinOp::Add,
            expr1: Box::new(Expr::Binop {
                op: BinOp::Add,
                expr1: Box::new(Expr::Variable { name: acc }),
                expr2: Box::new(Expr::Variable { name: item }),
            }),
            expr2: Box::new(Expr::Variable { name: extra }),
        };
        let two_param = Expr::Fold {
            table_name: tasks,
            column_name: minutes,
            operation: Box::new(Expr::Func {
                params: vec![
                    Param {
                        name: acc,
                        ty: None,
                    },
                    Param {
                        name: item,
                        ty: None,
                    },
                ],
                body: Box::new(add_all.clone()),
                return_ty: None,
            }),
            identity: Box::new(Expr::Literal {
                val: Value::Int { val: 0 },
            }),
        };
        let result = eval(&two_param, &env, &mut ctx).await.unwrap();
        assert_eq!(result, Value::Int { val: 23 });

        let curried = Expr::Fold {
            table_name: tasks,
            column_name: minutes,
            operation: Box::new(Expr::Func {
                params: vec![Param {
                    name: acc,
                    ty: None,
                }],
                body: Box::new(Expr::Func {
                    params: vec![Param {
                        name: item,
                        ty: None,
                    }],
                    body: Box::new(add_all),
                    return_ty: None,
                }),
                return_ty: None,
            }),
            identity: Box::new(Expr::Literal {
                val: Value::Int { val: 0 },
            }),
        };
        let result = eval(&curried, &env, &mut ctx).await.unwrap();
        assert_eq!(result, Value::Int { val: 23 });

        let wrong_arity_curried = Expr::Fold {
            table_name: tasks,
            column_name: minutes,
            operation: Box::new(Expr::Func {
                params: vec![Param {
                    name: acc,
                    ty: None,
                }],
                body: Box::new(Expr::Func {
                    params: vec![
                        Param {
                            name: item,
                            ty: None,
                        },
                        Param {
                            name: extra,
                            ty: None,
                        },
                    ],
                    body: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                    return_ty: None,
                }),
                return_ty: None,
            }),
            identity: Box::new(Expr::Literal {
                val: Value::Int { val: 0 },
            }),
        };
        let result = eval(&wrong_arity_curried, &env, &mut ctx).await;
        match result {
            Err(EvalError::TypeError(message)) => {
                assert_eq!(message, "closure expects 2 argument(s), got 1")
            }
            other => panic!(
                "fold closure arity mismatch should be a TypeError, got {:?}",
                other
            ),
        }
    }

    /// #39: an html template evaluates to a Value::Html whose rendered markup
    /// has the interpolation substituted from the environment.
    #[tokio::test]
    async fn test_html_renders_with_interpolation() {
        use crate::runtime::parser::parse_template;
        let mut manager = Manager::new(Interner::new());
        let count = manager.interner.insert("count");
        let template = parse_template("The count is {count}.", &mut manager.interner)
            .expect("parse html template");
        let expr = Expr::Html(template);
        let env = vec![(count, Value::Int { val: 2 })];
        let mut handle = ManagerHandle::new(manager);
        let mut ctx = EvalContext {
            handle: &mut handle,
            service_name: Symbol::empty(),
            txn: None,
        };
        let result = eval(&expr, &env, &mut ctx).await.unwrap();
        match result {
            Value::Html(html) => assert_eq!(html.as_str(), "The count is 2."),
            other => panic!("expected Value::Html, got {:?}", other),
        }
    }

    /// Snapshot::Inputs must be enforced through every evaluator helper:
    /// FieldAccess, Tuple (record and positional), Fold (table, op, identity,
    /// 2-arg and curried reducers), Map (table, where, body), and Call.
    /// None may fall through to Manager::lookup even when the member exists.
    #[tokio::test]
    async fn snapshot_inputs_enforced_across_all_helpers() {
        use crate::runtime::txn::VarState;

        let mut manager = Manager::new(Interner::new());
        let [s, rec, tbl, f, missing, col, a, b, row, k] = [
            "s", "rec", "tbl", "f", "missing", "col", "a", "b", "row", "k",
        ]
        .map(|name| manager.interner.insert(name));

        let mut handle = ManagerHandle::new(manager);
        handle.create_service(s, vec![]).await.unwrap();
        handle.with(|manager| {
            let svc = manager.services.get_mut(&s).unwrap();
            svc.vars.insert(
                rec,
                VarState::new(Value::Record {
                    fields: vec![(col, Value::Int { val: 99 })],
                }),
            );
            let rows = Value::List {
                vals: vec![Value::Record {
                    fields: vec![(col, Value::Int { val: 2 })],
                }],
            };
            svc.vars.insert(tbl, VarState::new(rows.clone()));
            svc.vars
                .insert(missing, VarState::new(Value::Int { val: 7 }));
            let closure_reading_missing = Value::Closure {
                params: vec![Param { name: a, ty: None }],
                body: Box::new(Expr::Variable { name: missing }),
                env: vec![],
                service_name: s,
                return_ty: None,
            };
            svc.vars
                .insert(f, VarState::new(closure_reading_missing.clone()));

            let empty = HashMap::new();
            let with_tbl = HashMap::from([((s, tbl), rows)]);
            let with_f = HashMap::from([((s, f), closure_reading_missing)]);

            let assert_not_ready =
                |expr: &Expr, inputs: &HashMap<(Symbol, Symbol), Value>, what| {
                    let res = eval_now(expr, &[], manager, s, Snapshot::Inputs(inputs));
                    assert!(
                        matches!(res, Err(EvalError::InputNotReady(_))),
                        "{what}: expected InputNotReady, got {res:?}"
                    );
                };

            // FieldAccess on a service member record
            assert_not_ready(
                &Expr::FieldAccess {
                    record: Box::new(Expr::Variable { name: rec }),
                    field: col,
                },
                &empty,
                "FieldAccess",
            );

            // Tuple: record form and positional form
            assert_not_ready(
                &Expr::Tuple {
                    val: vec![Expr::KeyVal {
                        name: k,
                        value: Box::new(Expr::Variable { name: missing }),
                    }],
                },
                &empty,
                "record Tuple",
            );
            assert_not_ready(
                &Expr::Tuple {
                    val: vec![Expr::Variable { name: missing }],
                },
                &empty,
                "positional Tuple",
            );

            // Call closure path
            assert_not_ready(
                &Expr::Call {
                    func: Box::new(Expr::Variable { name: f }),
                    args: vec![Expr::Literal {
                        val: Value::Int { val: 1 },
                    }],
                },
                &with_f,
                "Call closure reading missing member",
            );

            // Fold: missing table, missing identity, 2-arg reducer, curried 1-arg reducer
            let ok_op2 = Expr::Func {
                params: vec![Param { name: a, ty: None }, Param { name: b, ty: None }],
                body: Box::new(Expr::Variable { name: a }),
                return_ty: None,
            };
            assert_not_ready(
                &Expr::Fold {
                    table_name: tbl,
                    column_name: col,
                    operation: Box::new(ok_op2.clone()),
                    identity: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                },
                &empty,
                "Fold missing table",
            );
            assert_not_ready(
                &Expr::Fold {
                    table_name: tbl,
                    column_name: col,
                    operation: Box::new(ok_op2),
                    identity: Box::new(Expr::Variable { name: missing }),
                },
                &with_tbl,
                "Fold missing identity",
            );
            assert_not_ready(
                &Expr::Fold {
                    table_name: tbl,
                    column_name: col,
                    operation: Box::new(Expr::Func {
                        params: vec![Param { name: a, ty: None }, Param { name: b, ty: None }],
                        body: Box::new(Expr::Variable { name: missing }),
                        return_ty: None,
                    }),
                    identity: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                },
                &with_tbl,
                "Fold 2-arg reducer reading missing member",
            );
            assert_not_ready(
                &Expr::Fold {
                    table_name: tbl,
                    column_name: col,
                    operation: Box::new(Expr::Func {
                        params: vec![Param { name: a, ty: None }],
                        body: Box::new(Expr::Func {
                            params: vec![Param { name: b, ty: None }],
                            body: Box::new(Expr::Variable { name: missing }),
                            return_ty: None,
                        }),
                        return_ty: None,
                    }),
                    identity: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                },
                &with_tbl,
                "Fold curried reducer reading missing member",
            );

            // Map: missing table, missing where, missing body
            assert_not_ready(
                &Expr::Map {
                    var: row,
                    table_name: tbl,
                    where_clause: Box::new(Expr::Literal {
                        val: Value::Bool { val: true },
                    }),
                    body: Box::new(Expr::FieldAccess {
                        record: Box::new(Expr::Variable { name: row }),
                        field: col,
                    }),
                },
                &empty,
                "Map missing table",
            );
            assert_not_ready(
                &Expr::Map {
                    var: row,
                    table_name: tbl,
                    where_clause: Box::new(Expr::Binop {
                        op: BinOp::Eq,
                        expr1: Box::new(Expr::FieldAccess {
                            record: Box::new(Expr::Variable { name: row }),
                            field: col,
                        }),
                        expr2: Box::new(Expr::Variable { name: missing }),
                    }),
                    body: Box::new(Expr::FieldAccess {
                        record: Box::new(Expr::Variable { name: row }),
                        field: col,
                    }),
                },
                &with_tbl,
                "Map where reading missing member",
            );
            assert_not_ready(
                &Expr::Map {
                    var: row,
                    table_name: tbl,
                    where_clause: Box::new(Expr::Literal {
                        val: Value::Bool { val: true },
                    }),
                    body: Box::new(Expr::Variable { name: missing }),
                },
                &with_tbl,
                "Map body reading missing member",
            );
        });
    }

    #[test]
    fn a_closure_captures_the_visible_bindings_in_order() {
        let mut interner = Interner::new();
        let [a, b, c] = ["a", "b", "c"].map(|name| interner.insert(name));
        let env = [(b, 1), (a, 2), (c, 3), (b, 4), (c, 5)];
        let captured = capture_env(&env, &HashSet::from([a, b]));
        assert_eq!(captured, [(a, 2), (b, 4)]);
    }
}
