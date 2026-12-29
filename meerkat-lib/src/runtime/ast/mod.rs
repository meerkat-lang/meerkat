use crate::net::ServiceNetId;
use crate::runtime::html::{Html, HtmlTemplate};
use crate::runtime::interner::{Interner, Symbol};
use crate::runtime::tt::{Param, Type};
use std::fmt::Display;

pub mod printer;
pub use printer::AstPrinter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnOp {
    Neg, // negate
    Not, // logical not
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,

    Eq,
    Lt,
    Gt,

    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ActionStmt {
    Let {
        name: Symbol,
        ty: Option<Type>,
        expr: Expr,
    },
    Expr(Expr),
    Do(Expr),
    /// `@service do expr`: `do expr` runs as an action whose home is `service`
    DoAt {
        service: Symbol,
        expr: Expr,
    },
    /// An `assert` statement to check invariants
    ///
    /// The `String` parameter captures the exact raw source
    /// string of the assertion condition for error reporting
    Assert(Expr, String),
    Assign {
        name: Symbol,
        expr: Expr,
    },
    Insert {
        row: Expr,
        table_name: Symbol,
    },
    For {
        var: Symbol,
        iterable: Expr,
        body: Vec<ActionStmt>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Stmt {
    ActionStmt(ActionStmt),
    Atomic {
        updates: Vec<Stmt>,
    },
    Update {
        service_name: Symbol,
        decls: Vec<Decl>,
    },
    Connect {
        path: String,
        addr: String,
    },
    Import {
        path: String,
        service_name: Symbol,
    },
    Service {
        name: Symbol,
        decls: Vec<Decl>,
    },
    Test {
        service_name: Symbol,
        stmts: Vec<ActionStmt>,
    },
    Watch {
        expr: Expr,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    Int {
        val: i32,
    },
    Bool {
        val: bool,
    },
    String {
        val: String,
    },
    /// An evaluated HTML value. The representation is encapsulated by the
    /// `Html` ADT; see `runtime::html`.
    Html(Html),
    Closure {
        params: Vec<Param>,
        body: Box<Expr>,
        env: Vec<(Symbol, Value)>,
        service_name: Symbol,
        /// Important: `None` indicates missing type info, not the
        /// `unit` type. In practice, return types for closures should
        /// generally be `Some` type; however, this was left as an
        /// `Option` for now for maximum flexibility as development
        /// continues
        return_ty: Option<Type>,
    },
    ActionClosure {
        stmts: Vec<ActionStmt>,
        env: Vec<(Symbol, Value)>,
        /// Identity of the service this action belongs to
        ///
        /// Carries the owning node's address, so the action can be
        /// executed even if its service is not imported into the scope
        /// where the closure is later used
        service_net_id: ServiceNetId,
    },
    List {
        vals: Vec<Value>,
    },
    Record {
        fields: Vec<(Symbol, Value)>,
    },
    Range {
        start: i32,
        end: i32,
    },
}

impl Value {
    /// Whether the value is a function: applying it reads what its body reads
    pub fn is_function(&self) -> bool {
        matches!(self, Value::Closure { .. })
    }

    /// Whether the code the value holds, in closures it is or contains, is
    /// resolved (`Expr::is_resolved`)
    pub fn is_resolved(&self) -> bool {
        let captured = |env: &[(Symbol, Value)]| env.iter().all(|(_, v)| v.is_resolved());
        match self {
            Value::Closure { body, env, .. } => body.is_resolved() && captured(env),
            Value::ActionClosure { stmts, env, .. } => {
                stmts
                    .iter()
                    .flat_map(ActionStmt::exprs)
                    .all(Expr::is_resolved)
                    && captured(env)
            }
            Value::List { vals } => vals.iter().all(Value::is_resolved),
            Value::Record { fields } => captured(fields),
            Value::Html(html) => html.handlers().iter().all(|(_, v)| v.is_resolved()),
            Value::Int { .. } | Value::Bool { .. } | Value::String { .. } | Value::Range { .. } => {
                true
            }
        }
    }

    /// Whether the code the value holds, in closures it is or contains, assigns
    /// or inserts (`Expr::contains_write`)
    pub fn contains_write(&self) -> bool {
        let captured = |env: &[(Symbol, Value)]| env.iter().any(|(_, v)| v.contains_write());
        match self {
            Value::Closure { body, env, .. } => body.contains_write() || captured(env),
            Value::ActionClosure { stmts, env, .. } => {
                stmts.iter().any(ActionStmt::contains_write) || captured(env)
            }
            Value::List { vals } => vals.iter().any(Value::contains_write),
            Value::Record { fields } => captured(fields),
            Value::Html(html) => html.handlers().iter().any(|(_, v)| v.contains_write()),
            Value::Int { .. } | Value::Bool { .. } | Value::String { .. } | Value::Range { .. } => {
                false
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Expr {
    /// Basic Lambda Core expressions
    Literal {
        val: Value,
    },
    /// An HTML template literal. The representation is encapsulated by the
    /// `HtmlTemplate` ADT in `runtime::html`; the embedded expressions are
    /// reached through its interface so dependency analysis tracks them, and
    /// it renders to a `Value::Html` at evaluation time.
    Html(HtmlTemplate),
    Variable {
        name: Symbol,
    },
    Tuple {
        val: Vec<Expr>,
    },
    KeyVal {
        // TODO: replace with a `Record` type (different from `Tuple`) that is a list of key value pairs
        name: Symbol,
        value: Box<Expr>,
    },
    Unop {
        op: UnOp,
        expr: Box<Expr>,
    },
    Binop {
        op: BinOp,
        expr1: Box<Expr>,
        expr2: Box<Expr>,
    },

    If {
        cond: Box<Expr>,
        expr1: Box<Expr>,
        expr2: Box<Expr>,
    },

    Func {
        params: Vec<Param>,
        body: Box<Expr>,
        /// Important: `None` indicates missing type info, not the
        /// `unit` type. In practice, return types for closures should
        /// generally be `Some` type; however, this was left as an
        /// `Option` for now for maximum flexibility as development
        /// continues
        return_ty: Option<Type>,
    },
    Call {
        func: Box<Expr>,
        args: Vec<Expr>,
    },

    /// Action
    Action(Vec<ActionStmt>),

    MemberAccess {
        service_name: Symbol,
        member_name: Symbol,
    },
    /// Record field. Name resolution rewrites `x.f` into this unless `x` is a service.
    FieldAccess {
        record: Box<Expr>,
        field: Symbol,
    },
    /// Service member. Name resolution rewrites `x.f` into this when `x` is a service.
    ServiceAccess {
        service: Symbol,
        member: Symbol,
    },
    Table {
        // TODO: remove this, we should just have `Record`s and `Tuple`s
        schema: Vec<Field>,
        records: Vec<Expr>,
        /* How do records differ from rows?
         *
         * - Records only consist of data contained within tables: `{1, "A", 18}`
         * - Rows are what are written inside insert statements: `insert {id: 1, name: "A", age: 18}`
         */
    },
    Fold {
        table_name: Symbol,
        column_name: Symbol,
        operation: Box<Expr>,
        identity: Box<Expr>,
    },
    Map {
        var: Symbol,
        table_name: Symbol,
        where_clause: Box<Expr>,
        body: Box<Expr>,
    },
    List(Vec<Expr>),
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
    },
}

impl Expr {
    /// The immediate subexpressions, in source order. A pass that gives some
    /// forms their own meaning recurses over these for all the others
    pub fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Literal { .. }
            | Expr::Variable { .. }
            | Expr::MemberAccess { .. }
            | Expr::ServiceAccess { .. } => Vec::new(),
            Expr::FieldAccess { record, .. } => vec![record],
            Expr::KeyVal { value, .. } => vec![value],
            Expr::Unop { expr, .. } => vec![expr],
            Expr::Binop { expr1, expr2, .. }
            | Expr::Range {
                start: expr1,
                end: expr2,
            }
            | Expr::Fold {
                operation: expr1,
                identity: expr2,
                ..
            } => vec![expr1, expr2],
            Expr::If { cond, expr1, expr2 } => vec![cond, expr1, expr2],
            Expr::Func { body, .. } => vec![body],
            Expr::Call { func, args } => std::iter::once(func.as_ref()).chain(args).collect(),
            Expr::Tuple { val } | Expr::List(val) | Expr::Table { records: val, .. } => {
                val.iter().collect()
            }
            Expr::Html(template) => template.embedded_exprs().collect(),
            Expr::Action(stmts) => stmts.iter().flat_map(ActionStmt::exprs).collect(),
            Expr::Map {
                where_clause, body, ..
            } => vec![where_clause, body],
        }
    }

    /// The error for a write inside the operand of `@service do`
    pub const LOCATED_WRITE_ERROR: &'static str =
        "an assignment or insert cannot appear inside the operand of `@service do`";

    /// Whether the expression contains an assignment or an `insert`, at any
    /// depth: in an action literal, a function body, a loop body or the
    /// closures of its literals
    pub fn contains_write(&self) -> bool {
        match self {
            Expr::Literal { val } => val.contains_write(),
            Expr::Action(stmts) => stmts.iter().any(ActionStmt::contains_write),
            _ => self.children().into_iter().any(Expr::contains_write),
        }
    }

    /// Whether name resolution has rewritten every `x.f` in it, including in
    /// the closures of its literals: no `MemberAccess` is left
    pub fn is_resolved(&self) -> bool {
        match self {
            Expr::MemberAccess { .. } => false,
            Expr::Literal { val } => val.is_resolved(),
            _ => self.children().into_iter().all(Expr::is_resolved),
        }
    }
}

impl ActionStmt {
    /// The expressions the statement evaluates, in source order, including
    /// those of the statements in a loop body
    pub fn exprs(&self) -> Vec<&Expr> {
        match self {
            ActionStmt::Let { expr, .. }
            | ActionStmt::Expr(expr)
            | ActionStmt::Do(expr)
            | ActionStmt::DoAt { expr, .. }
            | ActionStmt::Assert(expr, _)
            | ActionStmt::Assign { expr, .. }
            | ActionStmt::Insert { row: expr, .. } => vec![expr],
            ActionStmt::For { iterable, body, .. } => std::iter::once(iterable)
                .chain(body.iter().flat_map(ActionStmt::exprs))
                .collect(),
        }
    }

    /// Whether the statement is an assignment or an `insert`, or contains one
    /// (`Expr::contains_write`)
    pub fn contains_write(&self) -> bool {
        match self {
            ActionStmt::Assign { .. } | ActionStmt::Insert { .. } => true,
            ActionStmt::Let { expr, .. }
            | ActionStmt::Expr(expr)
            | ActionStmt::Do(expr)
            | ActionStmt::DoAt { expr, .. }
            | ActionStmt::Assert(expr, _) => expr.contains_write(),
            ActionStmt::For { iterable, body, .. } => {
                iterable.contains_write() || body.iter().any(ActionStmt::contains_write)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Decl {
    VarDecl {
        name: Symbol,
        ty: Option<Type>,
        val: Expr,
    },
    DefDecl {
        name: Symbol,
        ty: Option<Type>,
        val: Expr,
        is_pub: bool,
    },
    TableDecl {
        name: Symbol,
        fields: Vec<Field>,
    },
}

impl Decl {
    /// The member the declaration declares
    pub fn name(&self) -> Symbol {
        match self {
            Decl::VarDecl { name, .. }
            | Decl::DefDecl { name, .. }
            | Decl::TableDecl { name, .. } => *name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Field {
    pub name: Symbol,
    pub ty: TableType,
}

/// Schema of `table_name` if it is declared in `decls`.
pub fn table_decl_fields<'a, I>(decls: I, table_name: Symbol) -> Option<&'a [Field]>
where
    I: IntoIterator<Item = &'a Decl>,
{
    for d in decls {
        if let Decl::TableDecl { name, fields } = d {
            if *name == table_name {
                return Some(fields.as_slice());
            }
        }
    }
    None
}

/// Schema of `table_name` on `service_name` in `program`.
pub fn table_decl_in_service(
    program: &[Stmt],
    service_name: Symbol,
    table_name: Symbol,
) -> Option<&[Field]> {
    for stmt in program {
        if let Stmt::Service { name, decls } = stmt {
            if *name == service_name {
                return table_decl_fields(decls, table_name);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TableType {
    String,
    Int,
    Bool,
}

impl Display for UnOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnOp::Neg => write!(f, "-"),
            UnOp::Not => write!(f, "!"),
        }
    }
}

impl Display for BinOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BinOp::Add => write!(f, "+"),
            BinOp::Sub => write!(f, "-"),
            BinOp::Mul => write!(f, "*"),
            BinOp::Div => write!(f, "/"),
            BinOp::Eq => write!(f, "=="),
            BinOp::Lt => write!(f, "<"),
            BinOp::Gt => write!(f, ">"),
            BinOp::And => write!(f, "&&"),
            BinOp::Or => write!(f, "||"),
        }
    }
}

/// Implement the `Display` trait for the `Value` type
///
/// This prints a human-readable representation of runtime values
impl Display for Value {
    /// Format the value for display
    ///
    /// Args:
    ///     `f` (`&mut std::fmt::Formatter<'_>`): The formatter target
    ///
    /// Returns:
    ///     `std::fmt::Result`: The result of the formatting operation
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format_value(self, None, f)
    }
}

/// Display adapter that pairs a runtime [`Value`] with an [`Interner`] so
/// record fields, closure parameters and bodies, return types, action
/// statements, and nested closure environment keys resolve to source
/// identifiers instead of `Symbol(n)`.
pub struct ValueDisplay<'a> {
    value: &'a Value,
    interner: &'a Interner,
}

fn format_param(param: &Param, interner: Option<&Interner>) -> String {
    if let Some(interner) = interner {
        return param.format_with_interner(interner);
    }

    match &param.ty {
        Some(ty) => format!("{:?}: {}", param.name, ty),
        None => format!("{:?}", param.name),
    }
}

impl Value {
    /// Format this value with source names in record fields, closure parameters
    /// and bodies, return types, action statements, and nested closure
    /// environments.
    pub fn display<'a>(&'a self, interner: &'a Interner) -> ValueDisplay<'a> {
        ValueDisplay {
            value: self,
            interner,
        }
    }
}

fn format_env_entries(env: &[(Symbol, Value)], interner: Option<&Interner>) -> Vec<String> {
    env.iter()
        .map(|(key, value)| match interner {
            Some(interner) => format!("{}: {}", interner.get(*key), value.display(interner)),
            None => format!("{:?}: {}", key, value),
        })
        .collect()
}

fn format_value(
    value: &Value,
    interner: Option<&Interner>,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    match value {
        Value::Int { val } => write!(f, "{}", val),
        Value::Bool { val } => write!(f, "{}", val),
        Value::String { val } => write!(f, "\"{}\"", val),
        Value::Html(html) => write!(f, "{}", html),
        Value::Closure {
            params,
            body,
            env,
            return_ty,
            ..
        } => {
            let params_str: Vec<String> = params
                .iter()
                .map(|param| format_param(param, interner))
                .collect();
            let env_str = format_env_entries(env, interner);
            let body_str = interner.map_or_else(
                || body.to_string(),
                |interner| crate::runtime::update::format_expr(body, interner),
            );
            if let Some(ref ty) = return_ty {
                let return_ty_str = interner.map_or_else(
                    || ty.to_string(),
                    |interner| ty.display(interner).to_string(),
                );
                write!(
                    f,
                    "fn({}) -> {}[{:?}]{{{}}}",
                    params_str.join(","),
                    return_ty_str,
                    env_str,
                    body_str
                )
            } else {
                write!(
                    f,
                    "fn({})[{:?}]{{{}}}",
                    params_str.join(","),
                    env_str,
                    body_str
                )
            }
        }
        Value::ActionClosure {
            stmts,
            env,
            service_net_id,
        } => {
            let env_str = format_env_entries(env, interner);
            let stmts_str = interner.map_or_else(
                || format!("{:?}", stmts),
                |interner| {
                    stmts
                        .iter()
                        .map(|stmt| crate::runtime::update::format_action_stmt(stmt, interner))
                        .collect::<Vec<_>>()
                        .join("; ")
                },
            );
            write!(
                f,
                "action[{:?}][{}]{{{}}}",
                env_str, service_net_id.0, stmts_str
            )
        }
        Value::List { vals } => {
            write!(f, "[")?;
            for (i, val) in vals.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                format_value(val, interner, f)?;
            }
            write!(f, "]")
        }
        Value::Record { fields } => {
            write!(f, "{{")?;
            for (i, (name, val)) in fields.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                if let Some(interner) = interner {
                    write!(f, "{}: ", interner.get(*name))?;
                } else {
                    write!(f, "{:?}: ", name)?;
                }
                format_value(val, interner, f)?;
            }
            write!(f, "}}")
        }
        Value::Range { start, end } => write!(f, "{}..{}", start, end),
    }
}

impl Display for ValueDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format_value(self.value, Some(self.interner), f)
    }
}

/// Implement the `Display` trait for the `Expr` type
///
/// This prints a human-readable representation of abstract syntax tree
/// expressions
impl Display for Expr {
    /// Format the expression for display
    ///
    /// Args:
    ///     `f` (`&mut std::fmt::Formatter<'_>`): The formatter target
    ///
    /// Returns:
    ///     `std::fmt::Result`: The result of the formatting operation
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expr::Literal { val } => write!(f, "{}", val),
            Expr::Html(_) => write!(f, "<html>"),
            Expr::Tuple { .. } => write!(f, "vector"),
            Expr::KeyVal { name, value } => write!(f, "keyval: {:?}, {}", name, value),
            Expr::Variable { name } => write!(f, "{:?}", name),
            Expr::Unop { op, expr } => write!(f, "{}{}", op, expr),
            Expr::Binop { op, expr1, expr2 } => write!(f, "{} {} {}", expr1, op, expr2),
            Expr::If { cond, expr1, expr2 } => {
                write!(f, "if {} then {} else {}", cond, expr1, expr2)
            }
            Expr::Func {
                params,
                body,
                return_ty,
            } => {
                let params_str: Vec<String> = params
                    .iter()
                    .map(|param| format_param(param, None))
                    .collect();
                if let Some(ref ty) = return_ty {
                    write!(f, "fn({}) -> {}[{}]", params_str.join(","), ty, body)
                } else {
                    write!(f, "fn({})[{}]", params_str.join(","), body)
                }
            }
            Expr::Call { func, args } => write!(
                f,
                "{}({})",
                func,
                args.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Expr::Action(stmts) => write!(
                f,
                "Action({:?})",
                stmts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Expr::MemberAccess {
                service_name,
                member_name,
            }
            | Expr::ServiceAccess {
                service: service_name,
                member: member_name,
            } => write!(f, "{:?}.{:?}", service_name, member_name),
            Expr::FieldAccess { record, field } => write!(f, "{}.{:?}", record, field),
            Expr::Table { records, .. } => {
                write!(f, "[",)?;
                for (i, record) in records.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{{")?;
                    match record {
                        Expr::Tuple { val } => {
                            for (j, entry) in val.iter().enumerate() {
                                if j > 0 {
                                    write!(f, ", ")?;
                                }
                                write!(f, "{}", entry)?;
                            }
                        }
                        other => {
                            write!(f, "{}", other)?;
                        }
                    }
                    write!(f, "}}")?;
                }
                write!(f, "]")
            }
            Expr::Fold { .. } => write!(f, "fold"),
            Expr::Map { .. } => write!(f, "map"),
            Expr::List(exprs) => {
                write!(f, "[")?;
                for (i, expr) in exprs.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", expr)?;
                }
                write!(f, "]")
            }
            Expr::Range { start, end } => {
                write!(f, "{}..{}", start, end)
            }
        }
    }
}

/// Implement the `Display` trait for the `ActionStmt` type
///
/// This prints a human-readable representation of action statements
impl Display for ActionStmt {
    /// Format the action statement for display
    ///
    /// Args:
    ///     `f` (`&mut std::fmt::Formatter<'_>`): The formatter target
    ///
    /// Returns:
    ///     `std::fmt::Result`: The result of the formatting operation
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActionStmt::Let { name, ty, expr } => {
                if let Some(t) = ty {
                    write!(f, "let {:?}: {} = {}", name, t, expr)
                } else {
                    write!(f, "let {:?} = {}", name, expr)
                }
            }
            ActionStmt::Expr(expr) => write!(f, "{}", expr),
            ActionStmt::Do(expr) => write!(f, "do {}", expr),
            ActionStmt::DoAt { service, expr } => write!(f, "@{:?} do {}", service, expr),
            ActionStmt::Assert(expr, _) => write!(f, "assert {}", expr),
            ActionStmt::Assign { name, expr } => write!(f, "{:?} = {}", name, expr),
            ActionStmt::Insert { row, table_name } => {
                write!(f, "insert into {:?} {}", table_name, row)
            }
            ActionStmt::For {
                var,
                iterable,
                body,
            } => {
                write!(f, "for {:?} in {} {{ ", var, iterable)?;
                for stmt in body {
                    write!(f, "{}; ", stmt)?;
                }
                write!(f, "}}")
            }
        }
    }
}

/// Implement the `Display` trait for the `Decl` type
///
/// This prints a human-readable representation of declarations
impl Display for Decl {
    /// Format the declaration for display
    ///
    /// Args:
    ///     `f` (`&mut std::fmt::Formatter<'_>`): The formatter target
    ///
    /// Returns:
    ///     `std::fmt::Result`: The result of the formatting operation
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Decl::VarDecl { name, ty, val } => {
                if let Some(t) = ty {
                    write!(f, "var {:?}: {} = {}", name, t, val)
                } else {
                    write!(f, "var {:?} = {}", name, val)
                }
            }
            Decl::DefDecl {
                name,
                ty,
                val,
                is_pub,
            } => {
                let prefix = if *is_pub { "pub " } else { "" };
                if let Some(t) = ty {
                    write!(f, "{}def {:?}: {} = {}", prefix, name, t, val)
                } else {
                    write!(f, "{}def {:?} = {}", prefix, name, val)
                }
            }
            Decl::TableDecl { name, .. } => {
                write!(f, "table {:?} created", name)
            }
        }
    }
}

/// Apply a sequence of service update statements to a base AST
///
/// Produces a new AST where target `Stmt::Service` declarations are updated
/// in-place with new or modified declarations, and `Stmt::Update` and
/// `Stmt::Atomic` nodes are removed from the top level
///
/// Args:
///     `base_ast` (`&[Stmt]`): The original AST statements
///     `updates` (`&[Stmt]`): The update statements to apply
///
/// Returns:
///     `Result<Vec<Stmt>, Symbol>`: The updated AST or the missing service Symbol
///
/// Raises:
///     `Symbol`: If a target service for an update is not found
pub fn apply_updates_to_ast(base_ast: &[Stmt], updates: &[Stmt]) -> Result<Vec<Stmt>, Symbol> {
    let mut patched_ast: Vec<Stmt> = base_ast
        .iter()
        .filter(|stmt| !matches!(stmt, Stmt::Update { .. } | Stmt::Atomic { .. }))
        .cloned()
        .collect();

    for stmt in updates {
        let (updated_svc_name, updated_decls) = match stmt {
            Stmt::Service { name, decls } => (name, decls),
            Stmt::Update {
                service_name: name,
                decls,
            } => (name, decls),
            Stmt::Atomic {
                updates: inner_updates,
            } => {
                patched_ast = apply_updates_to_ast(&patched_ast, inner_updates)?;
                continue;
            }
            Stmt::Connect { .. }
            | Stmt::Import { .. }
            | Stmt::Test { .. }
            | Stmt::ActionStmt(_)
            | Stmt::Watch { .. } => continue,
        };

        let mut found_service = false;
        for existing_stmt in &mut patched_ast {
            if let Stmt::Service {
                name: existing_svc_name,
                decls: existing_decls,
            } = existing_stmt
            {
                if *existing_svc_name == *updated_svc_name {
                    found_service = true;
                    for up_decl in updated_decls {
                        let up_name = match up_decl {
                            Decl::VarDecl { name: n, .. }
                            | Decl::DefDecl { name: n, .. }
                            | Decl::TableDecl { name: n, .. } => *n,
                        };

                        let mut matched_existing = false;
                        for ex_decl in existing_decls.iter_mut() {
                            let ex_name = match ex_decl {
                                Decl::VarDecl { name: n, .. }
                                | Decl::DefDecl { name: n, .. }
                                | Decl::TableDecl { name: n, .. } => *n,
                            };
                            if ex_name == up_name {
                                *ex_decl = up_decl.clone();
                                matched_existing = true;
                                break;
                            }
                        }

                        if !matched_existing {
                            existing_decls.push(up_decl.clone());
                        }
                    }
                }
            }
        }

        if !found_service {
            return Err(*updated_svc_name);
        }
    }

    Ok(patched_ast)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::interner::Interner;

    /// Tests that `apply_updates_to_ast` returns an `Err` containing
    /// the target `Symbol` when an update targets a missing service
    #[test]
    fn test_apply_updates_to_ast_missing_service_returns_err() {
        let mut interner = Interner::new();
        let target_sym = interner.insert("non_existent_service");

        let base_ast: Vec<Stmt> = Vec::new();
        let updates: Vec<Stmt> = vec![Stmt::Update {
            service_name: target_sym,
            decls: Vec::new(),
        }];

        let result = apply_updates_to_ast(&base_ast, &updates);
        assert_eq!(result, Err(target_sym));
    }

    #[test]
    fn value_display_resolves_record_field_names() {
        let mut interner = Interner::new();
        let id = interner.insert("id");
        let title = interner.insert("title");
        let nested = interner.insert("meta");
        let record = Value::Record {
            fields: vec![
                (id, Value::Int { val: 1 }),
                (
                    title,
                    Value::String {
                        val: "fix lamp".to_string(),
                    },
                ),
            ],
        };
        let list = Value::List {
            vals: vec![record.clone()],
        };
        let outer = Value::Record {
            fields: vec![(nested, record)],
        };

        assert_eq!(
            list.display(&interner).to_string(),
            "[{id: 1, title: \"fix lamp\"}]"
        );
        assert_eq!(
            outer.display(&interner).to_string(),
            "{meta: {id: 1, title: \"fix lamp\"}}"
        );
        assert_eq!(
            list.to_string(),
            format!("[{{{:?}: 1, {:?}: \"fix lamp\"}}]", id, title)
        );
    }

    #[test]
    fn value_display_resolves_closure_parameter_names() {
        let mut interner = Interner::new();
        let param_name = interner.insert("input");
        let service_name = interner.insert("fixture");
        let closure = Value::Closure {
            params: vec![Param {
                name: param_name,
                ty: Some(Type::Int),
            }],
            body: Box::new(Expr::Variable { name: param_name }),
            env: Vec::new(),
            service_name,
            return_ty: None,
        };

        assert_eq!(
            closure.display(&interner).to_string(),
            "fn(input: int)[[]]{input}"
        );
    }

    #[test]
    fn value_display_resolves_symbols_inside_html_closure_bodies() {
        let mut interner = Interner::new();
        let service_name = interner.insert("fixture");

        let template = crate::runtime::parser::parse_template(
            "<button onclick=\"{click}\">{label}</button>",
            &mut interner,
        )
        .unwrap();

        let closure = Value::Closure {
            params: Vec::new(),
            body: Box::new(Expr::Html(template)),
            env: Vec::new(),
            service_name,
            return_ty: None,
        };

        assert_eq!(
            closure.display(&interner).to_string(),
            "fn()[[]]{(<button onclick=\"{click}\">{label}</button>)}"
        );
    }

    #[test]
    fn value_display_resolves_action_statement_symbols_and_types() {
        let mut interner = Interner::new();
        let result = interner.insert("result");
        let input = interner.insert("input");
        let payload = interner.insert("payload");
        let service = interner.insert("service");
        let action = Value::ActionClosure {
            stmts: vec![ActionStmt::Let {
                name: result,
                ty: Some(Type::Record(
                    crate::runtime::tt::RecordType::new(vec![(
                        payload,
                        Type::UnresolvedService(service),
                    )])
                    .unwrap(),
                )),
                expr: Expr::Variable { name: input },
            }],
            env: Vec::new(),
            service_net_id: ServiceNetId::new("service-net-id"),
        };

        assert_eq!(
            action.display(&interner).to_string(),
            "action[[]][service-net-id]{let result: {payload: unresolved_service(service)} = input}"
        );
    }
}
