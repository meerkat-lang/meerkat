//! Augmented bi-directional type checking.
//!
//! This module implements type validation and type inference by
//! propagating expected types downward through expressions, or
//! synthesizing types upward from sub-expressions.
//!
//! # High-Level Design
//!
//! The algorithm splits type validation into two mutually recursive
//! procedures:
//!
//! - Checking mode (`check_expr`): Validates an expression against
//!   a known expected type. Used for constructors (introduction
//!   forms) like lambdas, lists, and tuples where pushing the
//!   expected type down prevents ambiguity
//! - Synthesis mode (`infer`): Computes the type of an expression
//!   independently. Used for eliminators (destructors) like
//!   function calls, operators, and literals
//!
//! # The Bridge Rule
//!
//! When checking an expression that naturally synthesizes its type
//! (e.g., a function call or literal), the checker delegates to
//! `infer` and asserts structural equality between the synthesized
//! and expected types:
//!
//! `check(e, expected) = (infer(e) == expected)`
//!
//! # Augmented BDTC Relaxations
//!
//! Standard bidirectional typing is strictly polarized. We relax
//! this rigidity in two ways:
//!
//! - Synthesizing Constructors: We allow inferring types of lists,
//!   tuples, and annotated lambdas directly
//! - Flexible Bindings: Type annotations on `let`, `var`, and `def`
//!   can be omitted, falling back to `infer` on the right-hand side.
//!   However, context-free unannotated closures (e.g. `fn x => x`)
//!   will fail to infer; they require an annotation on either the
//!   parameter or the binding to push expected types down
//!
//! # Security & Resource Bounds
//!
//! - Recursion depth limit: Enforces `limits::MAX_SCOPE_DEPTH`
//! - Type structure depth limit: Enforces `limits::MAX_TYPE_DEPTH`

use crate::runtime::ast::{ActionStmt, BinOp, Decl, Expr, Field, Stmt, TableType, UnOp, Value};
use crate::runtime::interner::Symbol;
use crate::runtime::tt::types::{Param, RecordType, ServiceType, TupleType, Type};
use crate::runtime::Env;
use std::collections::HashSet;

/// Validate the structural depth of a type representation
///
/// Args:
///     ty (&Type): The type to evaluate
///     depth (usize): The current depth in the type tree
///
/// Returns:
///     Result<(), Error>: Ok if depth limits are not exceeded
///
/// Raises:
///     Error::DepthLimitExceeded: If type depth limit is exceeded
fn check_type(ty: &Type, depth: usize) -> Result<(), Error> {
    if depth > crate::runtime::limits::MAX_TYPE_DEPTH {
        return Err(Error::DepthLimitExceeded);
    }
    match ty {
        Type::Int | Type::String | Type::Bool | Type::Unit | Type::UnresolvedService(_) => Ok(()),
        Type::Tuple(ts) => {
            for t in ts.iter() {
                check_type(t, depth + 1)?;
            }
            Ok(())
        }
        Type::Record(fields) => {
            for (_, t) in fields.fields() {
                check_type(t, depth + 1)?;
            }
            Ok(())
        }
        Type::Func(t1, t2) => {
            check_type(t1, depth + 1)?;
            check_type(t2, depth + 1)?;
            Ok(())
        }
        Type::List(inner) => check_type(inner, depth + 1),
    }
}

fn table_field_type(ty: &TableType) -> Type {
    match ty {
        TableType::Int => Type::Int,
        TableType::String => Type::String,
        TableType::Bool => Type::Bool,
    }
}

fn table_list_type(fields: &[Field]) -> Result<Type, Error> {
    let cols = fields
        .iter()
        .map(|f| (f.name, table_field_type(&f.ty)))
        .collect();
    let row_ty = Type::Record(RecordType::new(cols).map_err(|_| Error::CannotInferType)?);
    Ok(Type::List(Box::new(row_ty)))
}

/// A `fold` operation is either `(acc, column) -> acc` or `acc -> column -> acc`.
fn fold_operation_matches(op: &Type, acc: &Type, col: &Type) -> bool {
    match op {
        Type::Func(param, ret) if ret.as_ref() == acc => match param.as_ref() {
            Type::Tuple(ts) => ts.len() == 2 && &ts[0] == acc && &ts[1] == col,
            _ => false,
        },
        Type::Func(param, ret) if param.as_ref() == acc => {
            matches!(
                ret.as_ref(),
                Type::Func(inner_param, inner_ret)
                    if inner_param.as_ref() == col && inner_ret.as_ref() == acc
            )
        }
        _ => false,
    }
}

/// Why an `insert` row does not match the table's columns.
///
/// Names stay as symbols until the error is shown, so callers with an
/// interner can print the identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertRowReason {
    MixedNamedAndPositional,
    UnknownField(Symbol),
    DuplicateField(Symbol),
    MissingField(Symbol),
    PositionalArity {
        expected: usize,
        found: usize,
    },
    /// A value whose type does not match its column. `position` is set for positional rows.
    ColumnType {
        column: Symbol,
        position: Option<usize>,
        expected: Box<Type>,
        found: Box<Type>,
    },
    RowType {
        expected: Box<Type>,
        found: Box<Type>,
    },
}

impl InsertRowReason {
    /// Render the reason, resolving each symbol with `name`.
    pub fn render(&self, name: &dyn Fn(Symbol) -> String) -> String {
        match self {
            InsertRowReason::MixedNamedAndPositional => {
                "row mixes named and positional values".to_string()
            }
            InsertRowReason::UnknownField(f) => format!("unknown field '{}'", name(*f)),
            InsertRowReason::DuplicateField(f) => format!("duplicate field '{}'", name(*f)),
            InsertRowReason::MissingField(f) => format!("missing field '{}'", name(*f)),
            InsertRowReason::PositionalArity { expected, found } => {
                format!("expected {} positional values, found {}", expected, found)
            }
            InsertRowReason::ColumnType {
                column,
                position,
                expected,
                found,
            } => {
                let at = match position {
                    Some(p) => format!("column '{}' (position {})", name(*column), p),
                    None => format!("column '{}'", name(*column)),
                };
                format!(
                    "{}: type mismatch: expected {}, found {}",
                    at,
                    type_text(expected, name),
                    type_text(found, name)
                )
            }
            InsertRowReason::RowType { expected, found } => {
                format!(
                    "expected a row of type {}, found {}",
                    type_text(expected, name),
                    type_text(found, name)
                )
            }
        }
    }
}

/// Render a type as `Type`'s `Display` does, but with record field names
/// resolved by `name` instead of their symbol numbers.
fn type_text(ty: &Type, name: &dyn Fn(Symbol) -> String) -> String {
    match ty {
        Type::Int => "int".to_string(),
        Type::String => "string".to_string(),
        Type::Bool => "bool".to_string(),
        Type::Unit => "unit".to_string(),
        Type::Tuple(ts) => {
            let parts: Vec<String> = ts.iter().map(|t| type_text(t, name)).collect();
            format!("({})", parts.join(", "))
        }
        Type::Record(r) => {
            let parts: Vec<String> = r
                .fields()
                .iter()
                .map(|(f, t)| format!("{}: {}", name(*f), type_text(t, name)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Type::Func(param, ret) => match param.as_ref() {
            Type::Func(..) => format!("({}) -> {}", type_text(param, name), type_text(ret, name)),
            Type::Unit => format!("() -> {}", type_text(ret, name)),
            _ => format!("{} -> {}", type_text(param, name), type_text(ret, name)),
        },
        Type::List(t) => match t.as_ref() {
            Type::Func(..) => format!("({}) list", type_text(t, name)),
            _ => format!("{} list", type_text(t, name)),
        },
        Type::UnresolvedService(s) => format!("unresolved_service({})", name(*s)),
    }
}

/// Whether a value of type `found` may stand in a column of type `expected`.
/// An unresolved service type matches any type, as `check_expr` allows.
fn column_accepts(expected: &Type, found: &Type) -> bool {
    found == expected
        || matches!(found, Type::UnresolvedService(_))
        || matches!(expected, Type::UnresolvedService(_))
}

/// Attach the table and column to a type mismatch found while checking an insert value.
/// Other errors pass through unchanged.
fn insert_column_error(
    table: Symbol,
    column: Symbol,
    position: Option<usize>,
    err: Error,
) -> Error {
    match err {
        Error::TypeMismatch { expected, found } => Error::InvalidInsertRow {
            table,
            reason: InsertRowReason::ColumnType {
                column,
                position,
                expected,
                found,
            },
        },
        other => other,
    }
}

/// Explain why an inferred row type does not fit the table, or `Ok` if it does.
/// The row is already inferred, so its component types are compared directly.
fn inferred_row_mismatch(ty: &Type, table: &RecordType) -> Result<(), InsertRowReason> {
    match ty {
        Type::Record(r) => {
            if let Some((n, _)) = r
                .fields()
                .iter()
                .find(|(n, _)| table.field_type(*n).is_none())
            {
                return Err(InsertRowReason::UnknownField(*n));
            }
            for (column, col_ty) in table.fields() {
                match r.field_type(*column) {
                    None => return Err(InsertRowReason::MissingField(*column)),
                    Some(found) if !column_accepts(col_ty, found) => {
                        return Err(InsertRowReason::ColumnType {
                            column: *column,
                            position: None,
                            expected: Box::new(col_ty.clone()),
                            found: Box::new(found.clone()),
                        })
                    }
                    Some(_) => {}
                }
            }
            Ok(())
        }
        Type::Tuple(ts) => {
            let columns = table.fields();
            if ts.len() != columns.len() {
                return Err(InsertRowReason::PositionalArity {
                    expected: columns.len(),
                    found: ts.len(),
                });
            }
            for (i, (found, (column, col_ty))) in ts.iter().zip(columns).enumerate() {
                if !column_accepts(col_ty, found) {
                    return Err(InsertRowReason::ColumnType {
                        column: *column,
                        position: Some(i + 1),
                        expected: Box::new(col_ty.clone()),
                        found: Box::new(found.clone()),
                    });
                }
            }
            Ok(())
        }
        _ => Err(InsertRowReason::RowType {
            expected: Box::new(Type::Record(table.clone())),
            found: Box::new(ty.clone()),
        }),
    }
}

/// Type checking errors in Meerkat
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    UnboundVariable(Symbol),
    UnknownUpdateTarget(Symbol),
    DuplicateService(Symbol),
    DuplicateMember {
        service: Symbol,
        member: Symbol,
    },
    TypeMismatch {
        expected: Box<Type>,
        found: Box<Type>,
    },
    CannotInferType,
    DepthLimitExceeded,
    InvalidTupleArity,
    InvalidInsertRow {
        table: Symbol,
        reason: InsertRowReason,
    },
    NotAFunction,
    RecursiveTypeInference {
        service: Symbol,
        member: Symbol,
    },
    RecursiveMemberNeedsAnnotation {
        service: Symbol,
        member: Symbol,
        cycle: Vec<(Symbol, Symbol)>,
    },
    /// An action assigns to a def, whose value only its expression may set (#293)
    AssignToDef {
        service: Symbol,
        member: Symbol,
    },
    /// An action assigns to a name that is not a member of its service, such
    /// as a `let` local: an assignment always writes a member
    AssignToNonMember {
        service: Symbol,
        name: Symbol,
    },
    /// A brace literal mixes named (`name: value`) and positional elements
    MixedNamedAndPositional,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UnboundVariable(s) => {
                write!(f, "unbound variable: {:?}", s)
            }
            Error::UnknownUpdateTarget(s) => {
                write!(f, "target service '{:?}' for update not found.", s)
            }
            Error::DuplicateService(service) => {
                write!(f, "service '{:?}' is declared more than once.", service)
            }
            Error::DuplicateMember { service, member } => {
                write!(
                    f,
                    "duplicate member '{:?}' in service '{:?}'.",
                    member, service
                )
            }
            Error::TypeMismatch { expected, found } => {
                write!(f, "type mismatch: expected {}, found {}.", expected, found)
            }
            Error::CannotInferType => {
                write!(f, "cannot infer type.")
            }
            Error::DepthLimitExceeded => {
                write!(f, "depth limit exceeded.")
            }
            Error::InvalidTupleArity => {
                write!(f, "invalid tuple arity.")
            }
            Error::InvalidInsertRow { table, reason } => {
                write!(
                    f,
                    "insert into table '{:?}': {}.",
                    table,
                    reason.render(&|s| format!("{:?}", s))
                )
            }
            Error::NotAFunction => {
                write!(f, "not a function.")
            }
            Error::RecursiveTypeInference { service, member } => {
                write!(
                    f,
                    "dependency cycle detected at service '{:?}', member '{:?}'.",
                    service, member
                )
            }
            Error::RecursiveMemberNeedsAnnotation {
                service, member, ..
            } => {
                write!(
                    f,
                    "cannot infer the type of recursive member '{:?}' in service '{:?}'. Please add a type annotation.",
                    member, service
                )
            }
            Error::AssignToDef { service, member } => {
                write!(
                    f,
                    "cannot assign to def '{:?}' in service '{:?}'.",
                    member, service
                )
            }
            Error::AssignToNonMember { service, name } => {
                write!(
                    f,
                    "cannot assign to '{:?}': it is not a var of service '{:?}'.",
                    name, service
                )
            }
            Error::MixedNamedAndPositional => {
                write!(f, "a brace literal cannot mix named and positional values.")
            }
        }
    }
}

/// Each service name identifies one declaration in a checked program.
pub(crate) fn check_unique_services(program: &[Stmt]) -> Result<(), Error> {
    let mut services = HashSet::new();
    for stmt in program {
        if let Stmt::Service { name, .. } = stmt {
            if !services.insert(*name) {
                return Err(Error::DuplicateService(*name));
            }
        }
    }
    Ok(())
}

/// Service members have one declaration, both for type queries and installation.
pub(crate) fn check_unique_members(service: Symbol, decls: &[Decl]) -> Result<(), Error> {
    let mut members = HashSet::new();
    for decl in decls {
        if !members.insert(decl.name()) {
            return Err(Error::DuplicateMember {
                service,
                member: decl.name(),
            });
        }
    }
    Ok(())
}

/// Type checking context containing environment and limits tracking
pub struct Context<'a, 'b> {
    depth: usize,
    program: &'a [Stmt],
    /// Type environments for services that are declared locally in this program
    local_services: &'b mut Env<'static, ServiceType>,
    checking_stack: Vec<(Symbol, Symbol)>,
    /// Stack length when entering the innermost lambda or action body.
    deferred_boundary: usize,
    current_service: Option<Symbol>,
}

impl<'a, 'b> Context<'a, 'b> {
    /// Create a new type checking context
    ///
    /// Args:
    ///     `program` (`&'a [Stmt]`): Slices of parsed statements
    ///     `local_services` (`&'b mut Env<'static, ServiceType>`): Mutable
    ///         environment mapping locally-declared service names to their
    ///         accumulated `ServiceType` records
    ///
    /// Returns:
    ///     `Self`: The `Context` instance
    fn new(program: &'a [Stmt], local_services: &'b mut Env<'static, ServiceType>) -> Self {
        Self {
            depth: 0,
            program,
            local_services,
            checking_stack: Vec::new(),
            deferred_boundary: 0,
            current_service: None,
        }
    }

    /// Increment depth counter and check against the recursion limit
    ///
    /// Returns:
    ///     Result<(), Error>: Ok if within bounds
    ///
    /// Raises:
    ///     Error::DepthLimitExceeded: If scope depth limit is exceeded
    fn inc_depth(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > crate::runtime::limits::MAX_SCOPE_DEPTH {
            Err(Error::DepthLimitExceeded)
        } else {
            Ok(())
        }
    }

    /// Decrement depth counter
    fn dec_depth(&mut self) {
        if self.depth > 0 {
            self.depth -= 1;
        }
    }

    /// Execute type checking on all program statements
    ///
    /// Returns:
    ///     `Result<(), Error>`: Ok on success
    pub fn check_all(&mut self) -> Result<(), Error> {
        // First pass: register all service names (local and imported) so that
        // forward-reference lookups within `type_of_member` can find them.
        // Both local and imported Stmt::Service nodes are present in the
        // unified AST passed from Node::static_checks.
        for stmt in self.program {
            if let Stmt::Service { name, decls } = stmt {
                check_unique_members(*name, decls)?;
                if self.local_services.find(*name).is_none() {
                    self.local_services.bind(*name, ServiceType::default());
                }
            }
        }

        for stmt in self.program {
            if let Stmt::Service { name, .. } = stmt {
                self.check_service(*name)?;
            }
        }

        for stmt in self.program {
            match stmt {
                Stmt::ActionStmt(action) => {
                    let mut local_env = Env::new(None);
                    self.check_action_stmt(action, &mut local_env)?;
                }
                Stmt::Watch { expr } => {
                    let mut local_env = Env::new(None);
                    self.infer(expr, &mut local_env, 1)?;
                }
                Stmt::Test {
                    service_name,
                    stmts,
                } => {
                    self.check_test(*service_name, stmts)?;
                }
                Stmt::Connect { .. }
                | Stmt::Service { .. }
                | Stmt::Import { .. }
                | Stmt::Update { .. }
                | Stmt::Atomic { .. } => {}
            }
        }

        Ok(())
    }

    /// Find the declarations of a service in the program
    ///
    /// Args:
    ///     service_name (Symbol): The service name symbol
    ///
    /// Returns:
    ///     Result<&'a [Decl], Error>: Slice of declarations
    ///
    /// Raises:
    ///     Error::UnboundVariable: If service is not found
    fn find_service_decls(&self, service_name: Symbol) -> Result<&'a [Decl], Error> {
        // TODO(Issue #156): Support looking up declarations
        // from Stmt::Update (deferred per Issue #34)
        for stmt in self.program {
            if let Stmt::Service { name, decls } = stmt {
                if *name == service_name {
                    return Ok(decls);
                }
            }
        }
        Err(Error::UnboundVariable(service_name))
    }

    /// Retrieve or compute the type of a service member on-demand
    ///
    /// Args:
    ///     service_name (Symbol): The service name
    ///     member_name (Symbol): The member field name
    ///
    /// Returns:
    ///     Result<Type, Error>: The type of the member
    ///
    /// Raises:
    ///     Error::DependencyCycle: On cyclic member dependencies
    ///     Error::UnboundVariable: If member is not found
    fn type_of_member(&mut self, service_name: Symbol, member_name: Symbol) -> Result<Type, Error> {
        // Fast path: member type already cached from a prior check
        if let Some(st) = self.local_services.find(service_name) {
            if let Some(ty) = st.fields().find(member_name) {
                return Ok(ty.clone());
            }
        }

        // An annotated member's type is its annotation, so a lookup needs
        // only the signature. Its body is checked by `check_service`, so a
        // cycle through an annotated member never re-enters inference (#438).
        if let Some(expected) = self.declared_type(service_name, member_name)? {
            check_type(expected, 1)?;
            let ty = expected.clone();
            if let Some(mut st) = self.local_services.remove(service_name) {
                let _ = st.add_field(member_name, ty.clone());
                self.local_services.bind(service_name, st);
            }
            return Ok(ty);
        }

        // The checking_stack detects mutual type recursion (e.g. `def a
        // = b; def b = a;`). Execution-order dependencies are analyzed
        // in a separate compiler pass. This check strictly exists to
        // ensure type inference terminates and avoids stack overflows.
        let key = (service_name, member_name);
        if let Some(start) = self.checking_stack.iter().position(|&member| member == key) {
            // The caller checks whether initialization forces this body.
            if start < self.deferred_boundary {
                return Err(Error::RecursiveMemberNeedsAnnotation {
                    service: service_name,
                    member: member_name,
                    cycle: self.checking_stack[start..].to_vec(),
                });
            }
            return Err(Error::RecursiveTypeInference {
                service: service_name,
                member: member_name,
            });
        }

        self.checking_stack.push(key);
        let prev_service = self.current_service;
        self.current_service = Some(service_name);

        let res = self.type_of_member_inner(service_name, member_name);

        self.current_service = prev_service;
        self.checking_stack.pop();

        res
    }

    fn in_deferred_body(
        &mut self,
        check: impl FnOnce(&mut Self) -> Result<Type, Error>,
    ) -> Result<Type, Error> {
        let outer = self.deferred_boundary;
        self.deferred_boundary = self.checking_stack.len();
        let result = check(self);
        self.deferred_boundary = outer;
        result
    }

    /// Return the annotation of a `var` or `def` member, if it has one
    ///
    /// Args:
    ///     service_name (Symbol): The service name
    ///     member_name (Symbol): The member field name
    ///
    /// Returns:
    ///     Result<Option<&'a Type>, Error>: The annotation, or `None` if the
    ///     member is unannotated or is a table
    fn declared_type(
        &self,
        service_name: Symbol,
        member_name: Symbol,
    ) -> Result<Option<&'a Type>, Error> {
        let decls = self.find_service_decls(service_name)?;
        Ok(decls.iter().find_map(|d| match d {
            Decl::VarDecl { name, ty, .. } | Decl::DefDecl { name, ty, .. }
                if *name == member_name =>
            {
                ty.as_ref()
            }
            _ => None,
        }))
    }

    /// Check the body of an annotated member against its annotation
    ///
    /// Args:
    ///     service_name (Symbol): The service name
    ///     expected (&Type): The member's annotation
    ///     val (&Expr): The member's body
    ///
    /// Returns:
    ///     Result<(), Error>: Ok if the body matches the annotation
    fn check_annotated_body(
        &mut self,
        service_name: Symbol,
        expected: &Type,
        val: &Expr,
    ) -> Result<(), Error> {
        let prev_service = self.current_service;
        self.current_service = Some(service_name);
        let mut env = Env::new(None);
        let res = self.check_expr(val, expected, &mut env);
        self.current_service = prev_service;
        res.map(|_| ())
    }

    fn type_of_member_inner(
        &mut self,
        service_name: Symbol,
        member_name: Symbol,
    ) -> Result<Type, Error> {
        let decls = self.find_service_decls(service_name)?;
        let decl = decls
            .iter()
            .find(|d| match d {
                Decl::VarDecl { name, .. } | Decl::DefDecl { name, .. } => *name == member_name,
                Decl::TableDecl { name, .. } => *name == member_name,
            })
            .ok_or(Error::UnboundVariable(member_name))?;

        let ty = match decl {
            // Annotated members are returned by `declared_type` before this point.
            Decl::VarDecl { val, .. } | Decl::DefDecl { val, .. } => {
                let mut env = Env::new(None);
                self.infer(val, &mut env, 1)?
            }
            Decl::TableDecl { fields, .. } => table_list_type(fields)?,
        };

        if let Some(mut st) = self.local_services.remove(service_name) {
            let _ = st.add_field(member_name, ty.clone());
            self.local_services.bind(service_name, st);
        }

        Ok(ty)
    }

    /// Check an `insert` row against the columns of a table, mirroring `row_to_record`.
    ///
    /// Named rows must name each column exactly once, positional rows must
    /// have one value per column (including a single column), and any other
    /// expression must be a single value for a one-column table or a row of
    /// the table's columns, in any field order.
    fn check_insert_row(
        &mut self,
        table_name: Symbol,
        row: &Expr,
        env: &mut Env<'_, Type>,
    ) -> Result<(), Error> {
        let table = self.row_type(table_name, env)?;
        let insert_err = |reason: InsertRowReason| Error::InvalidInsertRow {
            table: table_name,
            reason,
        };
        match row {
            Expr::Tuple { val }
                if !val.is_empty() && val.iter().all(|e| matches!(e, Expr::KeyVal { .. })) =>
            {
                let mut seen = HashSet::new();
                for e in val {
                    let Expr::KeyVal { name, value } = e else {
                        unreachable!()
                    };
                    let col_ty = table
                        .field_type(*name)
                        .ok_or_else(|| insert_err(InsertRowReason::UnknownField(*name)))?;
                    if !seen.insert(*name) {
                        return Err(insert_err(InsertRowReason::DuplicateField(*name)));
                    }
                    self.check_insert_column(table_name, *name, None, value, col_ty, env)?;
                }
                if let Some((missing, _)) = table.fields().iter().find(|(n, _)| !seen.contains(n)) {
                    return Err(insert_err(InsertRowReason::MissingField(*missing)));
                }
                Ok(())
            }
            Expr::Tuple { val } if !val.is_empty() => {
                if val.iter().any(|e| matches!(e, Expr::KeyVal { .. })) {
                    return Err(insert_err(InsertRowReason::MixedNamedAndPositional));
                }
                let columns = table.fields();
                if val.len() != columns.len() {
                    return Err(insert_err(InsertRowReason::PositionalArity {
                        expected: columns.len(),
                        found: val.len(),
                    }));
                }
                self.check_positional_row(table_name, columns, val, env)
            }
            Expr::Tuple { .. } => {
                // Empty braces are an empty row, which only a zero-column table takes.
                let expected = table.fields().len();
                if expected == 0 {
                    Ok(())
                } else {
                    Err(insert_err(InsertRowReason::PositionalArity {
                        expected,
                        found: 0,
                    }))
                }
            }
            _ => {
                let columns = table.fields();
                // A list literal is a positional row, as the runtime accepts it. A one-column
                // table takes a list through `check_single_column_row` instead.
                if let Expr::List(elems) = row {
                    if columns.len() != 1 && elems.len() == columns.len() {
                        return self.check_positional_row(table_name, columns, elems, env);
                    }
                }
                if let [(column, col_ty)] = columns {
                    return self
                        .check_single_column_row(table_name, &table, *column, col_ty, row, env);
                }
                let ty = self.infer(row, env, 1)?;
                inferred_row_mismatch(&ty, &table).map_err(insert_err)
            }
        }
    }

    /// Check positional values against the columns they fill, in order. The
    /// first mismatch names its table, column and position.
    fn check_positional_row(
        &mut self,
        table_name: Symbol,
        columns: &[(Symbol, Type)],
        values: &[Expr],
        env: &mut Env<'_, Type>,
    ) -> Result<(), Error> {
        for (i, (elem, (name, col_ty))) in values.iter().zip(columns).enumerate() {
            self.check_insert_column(table_name, *name, Some(i + 1), elem, col_ty, env)?;
        }
        Ok(())
    }

    /// Check a row for a one-column table: a single value for the column, a
    /// one-element list holding such a value, or a row of the table's type.
    ///
    /// The row is inferred once. Only forms whose checking depends on the
    /// expected type (lists, tuples, functions, actions, `if`) are checked
    /// again against the column, which is the authority for their errors.
    fn check_single_column_row(
        &mut self,
        table_name: Symbol,
        table: &RecordType,
        column: Symbol,
        col_ty: &Type,
        row: &Expr,
        env: &mut Env<'_, Type>,
    ) -> Result<(), Error> {
        let depth = self.depth;
        if let Expr::List(elems) = row {
            if let [elem] = elems.as_slice() {
                let fits = self.check_expr(elem, col_ty, env).is_ok();
                self.depth = depth;
                if fits {
                    return Ok(());
                }
            }
        }
        // Forms that check against the expected type are not decided by their inferred type alone.
        let checked_against_expected = matches!(
            row,
            Expr::Tuple { .. }
                | Expr::List(_)
                | Expr::Func { .. }
                | Expr::Action(_)
                | Expr::If { .. }
        );
        match self.infer(row, env, 1) {
            Ok(ty) if column_accepts(col_ty, &ty) => return Ok(()),
            Ok(ty @ (Type::Record(_) | Type::Tuple(_))) => {
                return inferred_row_mismatch(&ty, table).map_err(|reason| {
                    Error::InvalidInsertRow {
                        table: table_name,
                        reason,
                    }
                })
            }
            Ok(ty) if !checked_against_expected => {
                return Err(Error::InvalidInsertRow {
                    table: table_name,
                    reason: InsertRowReason::ColumnType {
                        column,
                        position: None,
                        expected: Box::new(col_ty.clone()),
                        found: Box::new(ty),
                    },
                })
            }
            _ => {}
        }
        self.depth = depth;
        self.check_insert_column(table_name, column, None, row, col_ty, env)
    }

    /// Check one column's value, naming the table and column when the types differ.
    fn check_insert_column(
        &mut self,
        table_name: Symbol,
        column: Symbol,
        position: Option<usize>,
        value: &Expr,
        col_ty: &Type,
        env: &mut Env<'_, Type>,
    ) -> Result<(), Error> {
        match self.check_expr(value, col_ty, env) {
            Ok(_) => Ok(()),
            Err(e) => Err(insert_column_error(table_name, column, position, e)),
        }
    }

    /// Row type of a table named in the local environment or the current service.
    fn row_type(&mut self, table_name: Symbol, env: &Env<'_, Type>) -> Result<RecordType, Error> {
        let table_ty = if let Some(ty) = env.find(table_name) {
            ty.clone()
        } else if let Some(svc) = self.current_service {
            self.type_of_member(svc, table_name)?
        } else {
            return Err(Error::UnboundVariable(table_name));
        };
        match table_ty {
            Type::List(inner) => match *inner {
                Type::Record(rec) => Ok(rec),
                other => Err(Error::TypeMismatch {
                    expected: Box::new(Type::List(Box::new(Type::Record(
                        RecordType::new(Vec::new()).unwrap(),
                    )))),
                    found: Box::new(Type::List(Box::new(other))),
                }),
            },
            other => Err(Error::TypeMismatch {
                expected: Box::new(Type::List(Box::new(Type::Record(
                    RecordType::new(Vec::new()).unwrap(),
                )))),
                found: Box::new(other),
            }),
        }
    }

    /// Type check all declarations within a service
    ///
    /// Args:
    ///     service_name (Symbol): The service name
    ///
    /// Returns:
    ///     Result<(), Error>: Ok on success
    fn check_service(&mut self, service_name: Symbol) -> Result<(), Error> {
        let decls = self.find_service_decls(service_name)?;
        for decl in decls {
            match decl {
                Decl::VarDecl { name, ty, val, .. } | Decl::DefDecl { name, ty, val, .. } => {
                    self.type_of_member(service_name, *name)?;
                    if let Some(expected) = ty {
                        self.check_annotated_body(service_name, expected, val)?;
                    }
                }
                Decl::TableDecl { name, .. } => {
                    self.type_of_member(service_name, *name)?;
                }
            }
        }
        Ok(())
    }

    /// Type check a test block associated with a service
    ///
    /// Args:
    ///     service_name (Symbol): The service name
    ///     stmts (&[ActionStmt]): The action statements inside the test
    ///
    /// Returns:
    ///     Result<(), Error>: Ok on success
    fn check_test(&mut self, service_name: Symbol, stmts: &[ActionStmt]) -> Result<(), Error> {
        // Members are not bound here: `current_service` finds them. In the
        // operand of `@service do` no service is current, so a bare name there
        // must be a local
        let mut test_env = Env::new(None);

        let prev_service = self.current_service;
        self.current_service = Some(service_name);
        for stmt in stmts {
            self.check_action_stmt(stmt, &mut test_env)?;
        }
        self.current_service = prev_service;
        Ok(())
    }

    fn check_action_body(
        &mut self,
        stmts: &[ActionStmt],
        env: &Env<'_, Type>,
    ) -> Result<Type, Error> {
        self.in_deferred_body(|ctx| {
            let mut action_env = Env::new(Some(env));
            for stmt in stmts {
                ctx.check_action_stmt(stmt, &mut action_env)?;
            }
            Ok(Type::Unit)
        })
    }

    /// Type check an action statement
    ///
    /// Args:
    ///     stmt (&ActionStmt): The action statement to check
    ///     env (&mut Env<'_, Type>): The local types environment
    ///
    /// Returns:
    ///     Result<(), Error>: Ok on success
    fn check_action_stmt(
        &mut self,
        stmt: &ActionStmt,
        env: &mut Env<'_, Type>,
    ) -> Result<(), Error> {
        self.inc_depth()?;
        let res = match stmt {
            ActionStmt::Let { name, ty, expr } => {
                if let Some(expected) = ty {
                    check_type(expected, 1)?;
                    let actual_ty = self.check_expr(expr, expected, env)?;
                    env.bind(*name, actual_ty);
                } else {
                    let inferred = self.infer(expr, env, 1)?;
                    env.bind(*name, inferred);
                }
                Ok(())
            }
            ActionStmt::Expr(expr) => {
                self.infer(expr, env, 1)?;
                Ok(())
            }
            ActionStmt::DoAt { expr, .. } => {
                // Inside the operand a bare name is a local. A member of a
                // service is written with its service, `a.x`
                let service = self.current_service.take();
                let ty = self.infer(expr, env, 1);
                self.current_service = service;
                ty.map(|_| ())
            }
            ActionStmt::Do(expr) => {
                self.infer(expr, env, 1)?;
                Ok(())
            }
            ActionStmt::Assert(expr, _) => {
                self.check_expr(expr, &Type::Bool, env)?;
                Ok(())
            }
            ActionStmt::Assign { name, expr } => {
                // An assignment always writes the service's member, even one
                // a local shadows, so it is checked against the member, not
                // against locals. A def's value comes from its expression
                // (#293), and a local, such as one bound by `let`, can't be
                // assigned at all
                let Some(svc) = self.current_service else {
                    return Err(Error::UnboundVariable(*name));
                };
                match self
                    .find_service_decls(svc)?
                    .iter()
                    .find(|d| d.name() == *name)
                {
                    Some(Decl::DefDecl { .. }) => {
                        return Err(Error::AssignToDef {
                            service: svc,
                            member: *name,
                        })
                    }
                    Some(Decl::VarDecl { .. } | Decl::TableDecl { .. }) => {}
                    None if env.find(*name).is_some() => {
                        return Err(Error::AssignToNonMember {
                            service: svc,
                            name: *name,
                        })
                    }
                    None => return Err(Error::UnboundVariable(*name)),
                }
                let ty = self.type_of_member(svc, *name)?;
                self.check_expr(expr, &ty, env)?;
                Ok(())
            }
            ActionStmt::Insert { row, table_name } => self.check_insert_row(*table_name, row, env),
            ActionStmt::For {
                var,
                iterable,
                body,
            } => {
                let iter_ty = self.infer(iterable, env, 1)?;
                if let Type::List(elem_ty) = iter_ty {
                    let mut for_env = Env::new(Some(env));
                    for_env.bind(*var, (*elem_ty).clone());
                    for b_stmt in body {
                        self.check_action_stmt(b_stmt, &mut for_env)?;
                    }
                    Ok(())
                } else {
                    Err(Error::TypeMismatch {
                        expected: Box::new(Type::List(Box::new(Type::Unit))),
                        found: Box::new(iter_ty),
                    })
                }
            }
        };
        self.dec_depth();
        res
    }

    /// Type check an expression against an expected type
    ///
    /// Args:
    ///     expr (&Expr): The expression to check
    ///     expected (&Type): The expected type target
    ///     env (&mut Env<'_, Type>): The local environment
    ///
    /// Returns:
    ///     Result<(), Error>: Ok if expression checks successfully
    fn check_expr(
        &mut self,
        expr: &Expr,
        expected: &Type,
        env: &mut Env<'_, Type>,
    ) -> Result<Type, Error> {
        self.inc_depth()?;
        let res = match (expr, expected) {
            (Expr::Tuple { val }, Type::Tuple(_))
                if val.iter().any(|e| matches!(e, Expr::KeyVal { .. })) =>
            {
                // A brace literal with named elements is a record, not a tuple
                let found = self.infer(expr, env, 1)?;
                Err(Error::TypeMismatch {
                    expected: Box::new(expected.clone()),
                    found: Box::new(found),
                })
            }
            (Expr::Tuple { val }, Type::Tuple(tuple_ty)) => {
                if val.len() != tuple_ty.len() {
                    return Err(Error::InvalidTupleArity);
                }
                let mut actual_types = Vec::new();
                for (i, elem) in val.iter().enumerate() {
                    actual_types.push(self.check_expr(elem, &tuple_ty[i], env)?);
                }
                let actual_tuple = TupleType::new(actual_types).unwrap();
                Ok(Type::Tuple(actual_tuple))
            }
            (Expr::Tuple { val }, Type::Unit) => {
                if val.is_empty() {
                    Ok(Type::Unit)
                } else {
                    let types = val.iter().map(|_| Type::Unit).collect();
                    let tuple_ty = TupleType::new(types).map_err(|_| Error::InvalidTupleArity)?;
                    Err(Error::TypeMismatch {
                        expected: Box::new(Type::Unit),
                        found: Box::new(Type::Tuple(tuple_ty)),
                    })
                }
            }
            (Expr::List(elems), Type::List(inner)) => {
                for elem in elems {
                    self.check_expr(elem, inner, env)?;
                }
                Ok(Type::List(inner.clone()))
            }
            (
                Expr::Func {
                    params,
                    body,
                    return_ty,
                },
                Type::Func(expected_param, expected_ret),
            ) => {
                if let Some(ret_ty) = return_ty {
                    if ret_ty != expected_ret.as_ref() {
                        return Err(Error::TypeMismatch {
                            expected: Box::new((**expected_ret).clone()),
                            found: Box::new(ret_ty.clone()),
                        });
                    }
                }
                let mut local_env = Env::new(Some(env));
                if params.is_empty() {
                    if **expected_param != Type::Unit {
                        return Err(Error::TypeMismatch {
                            expected: Box::new((**expected_param).clone()),
                            found: Box::new(Type::Unit),
                        });
                    }
                } else if params.len() == 1 {
                    if let Some(param_ty) = &params[0].ty {
                        if param_ty != expected_param.as_ref() {
                            return Err(Error::TypeMismatch {
                                expected: Box::new((**expected_param).clone()),
                                found: Box::new(param_ty.clone()),
                            });
                        }
                    }
                    local_env.bind(params[0].name, (**expected_param).clone());
                } else if let Type::Tuple(ts) = expected_param.as_ref() {
                    if params.len() != ts.len() {
                        return Err(Error::InvalidTupleArity);
                    }
                    for (i, param) in params.iter().enumerate() {
                        if let Some(param_ty) = &param.ty {
                            if param_ty != &ts[i] {
                                return Err(Error::TypeMismatch {
                                    expected: Box::new(ts[i].clone()),
                                    found: Box::new(param_ty.clone()),
                                });
                            }
                        }
                        local_env.bind(param.name, ts[i].clone());
                    }
                } else {
                    let types = params.iter().map(|_| Type::Unit).collect();
                    let tuple_ty = TupleType::new(types).map_err(|_| Error::InvalidTupleArity)?;
                    return Err(Error::TypeMismatch {
                        expected: Box::new((**expected_param).clone()),
                        found: Box::new(Type::Tuple(tuple_ty)),
                    });
                }
                let actual_ret = self
                    .in_deferred_body(|ctx| ctx.check_expr(body, expected_ret, &mut local_env))?;
                Ok(Type::Func(expected_param.clone(), Box::new(actual_ret)))
            }
            (Expr::Action(stmts), Type::Unit) => self.check_action_body(stmts, env),
            (Expr::If { cond, expr1, expr2 }, _) => {
                self.check_expr(cond, &Type::Bool, env)?;
                let ty1 = self.check_expr(expr1, expected, env)?;
                self.check_expr(expr2, expected, env)?;
                Ok(ty1)
            }
            (e, t) => {
                let inferred = self.infer(e, env, 1)?;
                // Structural equality bridge: if either the inferred type or
                // the expected type is an UnresolvedService sentinel, we bypass
                // the check, treating it as a dynamic/any type
                if inferred == *t
                    || matches!(inferred, Type::UnresolvedService(_))
                    || matches!(t, Type::UnresolvedService(_))
                {
                    Ok(inferred)
                } else {
                    Err(Error::TypeMismatch {
                        expected: Box::new(t.clone()),
                        found: Box::new(inferred),
                    })
                }
            }
        };
        self.dec_depth();
        res
    }

    /// Synthesize the type of an expression
    ///
    /// Args:
    ///     expr (&Expr): The expression to evaluate
    ///     env (&mut Env<'_, Type>): The local environment
    ///     type_depth (usize): The current type depth
    ///
    /// Returns:
    ///     Result<Type, Error>: The synthesized type on success
    fn infer(
        &mut self,
        expr: &Expr,
        env: &mut Env<'_, Type>,
        type_depth: usize,
    ) -> Result<Type, Error> {
        if type_depth > crate::runtime::limits::MAX_TYPE_DEPTH {
            return Err(Error::DepthLimitExceeded);
        }
        self.inc_depth()?;
        let res = match expr {
            Expr::Literal { val } => match val {
                Value::Closure {
                    params,
                    body,
                    return_ty,
                    ..
                } => self.infer_function_type(params, body, return_ty.as_ref(), env, type_depth),
                Value::ActionClosure { stmts, .. } => self.check_action_body(stmts, env),
                Value::Int { .. }
                | Value::Bool { .. }
                | Value::String { .. }
                | Value::Html(..)
                | Value::List { .. }
                | Value::Record { .. }
                | Value::Range { .. } => Self::infer_value(val, type_depth),
            },
            Expr::Html(_) => Ok(Type::String),
            Expr::Variable { name } => {
                if let Some(ty) = env.find(*name) {
                    Ok(ty.clone())
                } else if let Some(svc) = self.current_service {
                    self.type_of_member(svc, *name)
                } else {
                    Err(Error::UnboundVariable(*name))
                }
            }
            Expr::Tuple { val } => {
                if !val.is_empty() && val.iter().all(|e| matches!(e, Expr::KeyVal { .. })) {
                    let mut fields = Vec::new();
                    for e in val {
                        let Expr::KeyVal { name, value } = e else {
                            unreachable!()
                        };
                        fields.push((*name, self.infer(value, env, type_depth + 1)?));
                    }
                    let rec = RecordType::new(fields).map_err(|_| Error::CannotInferType)?;
                    Ok(Type::Record(rec))
                } else if val.iter().any(|e| matches!(e, Expr::KeyVal { .. })) {
                    Err(Error::MixedNamedAndPositional)
                } else if val.is_empty() {
                    Ok(Type::Unit)
                } else if val.len() < 2 {
                    Err(Error::InvalidTupleArity)
                } else {
                    let mut types = Vec::new();
                    for elem in val {
                        types.push(self.infer(elem, env, type_depth + 1)?);
                    }
                    let tuple_ty = TupleType::new(types).map_err(|_| Error::InvalidTupleArity)?;
                    Ok(Type::Tuple(tuple_ty))
                }
            }
            Expr::KeyVal { value, .. } => self.infer(value, env, type_depth),
            Expr::Unop { op, expr } => match op {
                UnOp::Neg => {
                    self.check_expr(expr, &Type::Int, env)?;
                    Ok(Type::Int)
                }
                UnOp::Not => {
                    self.check_expr(expr, &Type::Bool, env)?;
                    Ok(Type::Bool)
                }
            },
            Expr::Binop { op, expr1, expr2 } => match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                    self.check_expr(expr1, &Type::Int, env)?;
                    self.check_expr(expr2, &Type::Int, env)?;
                    Ok(Type::Int)
                }
                BinOp::Lt | BinOp::Gt => {
                    self.check_expr(expr1, &Type::Int, env)?;
                    self.check_expr(expr2, &Type::Int, env)?;
                    Ok(Type::Bool)
                }
                BinOp::And | BinOp::Or => {
                    self.check_expr(expr1, &Type::Bool, env)?;
                    self.check_expr(expr2, &Type::Bool, env)?;
                    Ok(Type::Bool)
                }
                BinOp::Eq => {
                    let ty1 = self.infer(expr1, env, type_depth)?;
                    self.check_expr(expr2, &ty1, env)?;
                    Ok(Type::Bool)
                }
            },
            Expr::If { cond, expr1, expr2 } => {
                self.check_expr(cond, &Type::Bool, env)?;
                let ty1 = self.infer(expr1, env, type_depth)?;
                self.check_expr(expr2, &ty1, env)?;
                Ok(ty1)
            }
            Expr::Func {
                params,
                body,
                return_ty,
            } => self.infer_function_type(params, body, return_ty.as_ref(), env, type_depth),
            Expr::Call { func, args } => {
                let func_ty = self.infer(func, env, type_depth)?;
                if let Type::Func(param_ty, ret_ty) = func_ty {
                    if args.is_empty() {
                        if *param_ty != Type::Unit {
                            return Err(Error::TypeMismatch {
                                expected: Box::new((*param_ty).clone()),
                                found: Box::new(Type::Unit),
                            });
                        }
                    } else if args.len() == 1 {
                        self.check_expr(&args[0], &param_ty, env)?;
                    } else if let Type::Tuple(ts) = &*param_ty {
                        if args.len() != ts.len() {
                            return Err(Error::InvalidTupleArity);
                        }
                        for (i, arg) in args.iter().enumerate() {
                            self.check_expr(arg, &ts[i], env)?;
                        }
                    } else {
                        let types = args.iter().map(|_| Type::Unit).collect();
                        let tuple_ty =
                            TupleType::new(types).map_err(|_| Error::InvalidTupleArity)?;
                        return Err(Error::TypeMismatch {
                            expected: Box::new((*param_ty).clone()),
                            found: Box::new(Type::Tuple(tuple_ty)),
                        });
                    }
                    Ok(*ret_ty)
                } else {
                    Err(Error::NotAFunction)
                }
            }
            Expr::Action(stmts) => self.check_action_body(stmts, env),
            Expr::FieldAccess { record, field } => match self.infer(record, env, type_depth)? {
                Type::Record(rec) => rec
                    .field_type(*field)
                    .cloned()
                    .ok_or(Error::UnboundVariable(*field)),
                other => Err(Error::TypeMismatch {
                    expected: Box::new(Type::Record(RecordType::new(Vec::new()).unwrap())),
                    found: Box::new(other),
                }),
            },
            Expr::ServiceAccess { service, member } => self.type_of_member(*service, *member),
            Expr::MemberAccess {
                service_name,
                member_name,
            } => {
                let recv = if let Some(ty) = env.find(*service_name) {
                    Some(ty.clone())
                } else if let Some(svc) = self.current_service {
                    match self.type_of_member(svc, *service_name) {
                        Ok(ty) => Some(ty),
                        Err(Error::UnboundVariable(_)) => None,
                        Err(e) => return Err(e),
                    }
                } else {
                    None
                };
                if let Some(Type::Record(rec)) = recv {
                    rec.field_type(*member_name)
                        .cloned()
                        .ok_or(Error::UnboundVariable(*member_name))
                } else {
                    self.type_of_member(*service_name, *member_name)
                }
            }
            Expr::Table { .. } => Ok(Type::Unit),
            Expr::Fold {
                table_name,
                column_name,
                operation,
                identity,
            } => {
                let row = self.row_type(*table_name, env)?;
                let col_ty = row
                    .field_type(*column_name)
                    .cloned()
                    .ok_or(Error::UnboundVariable(*column_name))?;
                let acc_ty = self.infer(identity, env, type_depth + 1)?;
                let op_ty = self.infer(operation, env, type_depth + 1)?;
                if !fold_operation_matches(&op_ty, &acc_ty, &col_ty) {
                    let params = TupleType::new(vec![acc_ty.clone(), col_ty])
                        .map_err(|_| Error::InvalidTupleArity)?;
                    return Err(Error::TypeMismatch {
                        expected: Box::new(Type::Func(
                            Box::new(Type::Tuple(params)),
                            Box::new(acc_ty),
                        )),
                        found: Box::new(op_ty),
                    });
                }
                Ok(acc_ty)
            }
            Expr::Map {
                var,
                table_name,
                where_clause,
                body,
            } => {
                let row = self.row_type(*table_name, env)?;
                let mut row_env = Env::new(Some(env));
                row_env.bind(*var, Type::Record(row));
                self.check_expr(where_clause, &Type::Bool, &mut row_env)?;
                let body_ty = self.infer(body, &mut row_env, type_depth + 1)?;
                Ok(Type::List(Box::new(body_ty)))
            }
            Expr::List(elems) => {
                if elems.is_empty() {
                    Err(Error::CannotInferType)
                } else {
                    let first_ty = self.infer(&elems[0], env, type_depth + 1)?;
                    for elem in elems {
                        self.check_expr(elem, &first_ty, env)?;
                    }
                    Ok(Type::List(Box::new(first_ty)))
                }
            }
            Expr::Range { start, end } => {
                self.check_expr(start, &Type::Int, env)?;
                self.check_expr(end, &Type::Int, env)?;
                Ok(Type::List(Box::new(Type::Int)))
            }
        };
        self.dec_depth();
        res
    }

    /// Infer the type of a function or closure
    ///
    /// Args:
    ///     `params` (`&[Param]`): The function `Param` list
    ///     `body` (`&Expr`): The function body `Expr`
    ///     `return_ty` (`Option<&Type>`): The optional return
    ///         `Type` annotation
    ///     `env` (`&mut Env<'_, Type>`): The local `Env` environment
    ///     `type_depth` (`usize`): The current type depth
    ///
    /// Returns:
    ///     `Result<Type, Error>`: The inferred function `Type`
    ///
    /// Raises:
    ///     `Error`: If type check fails or recursion limit exceeded
    fn infer_function_type(
        &mut self,
        params: &[Param],
        body: &Expr,
        return_ty: Option<&Type>,
        env: &mut Env<'_, Type>,
        type_depth: usize,
    ) -> Result<Type, Error> {
        let mut local_env = Env::new(Some(env));
        let mut param_types = Vec::new();
        for param in params {
            if let Some(p_ty) = &param.ty {
                local_env.bind(param.name, p_ty.clone());
                param_types.push(p_ty.clone());
            } else {
                return Err(Error::CannotInferType);
            }
        }
        let p_ty = if param_types.is_empty() {
            Type::Unit
        } else if param_types.len() == 1 {
            param_types[0].clone()
        } else {
            let tuple_ty = TupleType::new(param_types).map_err(|_| Error::InvalidTupleArity)?;
            Type::Tuple(tuple_ty)
        };
        check_type(&p_ty, type_depth + 1)?;
        let r_ty = self.in_deferred_body(|ctx| {
            if let Some(annotated_ret) = return_ty {
                check_type(annotated_ret, type_depth + 1)?;
                ctx.check_expr(body, annotated_ret, &mut local_env)
            } else {
                ctx.infer(body, &mut local_env, type_depth + 1)
            }
        })?;
        Ok(Type::Func(Box::new(p_ty), Box::new(r_ty)))
    }

    /// Helper to infer type from Value literals directly
    ///
    /// Args:
    ///     val (&Value): The value to infer
    ///     type_depth (usize): The current type depth
    ///
    /// Returns:
    ///     Result<Type, Error>: Inferred type
    fn infer_value(val: &Value, type_depth: usize) -> Result<Type, Error> {
        if type_depth > crate::runtime::limits::MAX_TYPE_DEPTH {
            return Err(Error::DepthLimitExceeded);
        }
        match val {
            Value::Int { .. } => Ok(Type::Int),
            Value::Bool { .. } => Ok(Type::Bool),
            Value::String { .. } => Ok(Type::String),
            Value::Html(..) => Ok(Type::String),
            Value::List { vals } => {
                if vals.is_empty() {
                    Err(Error::CannotInferType)
                } else {
                    let inner = Self::infer_value(&vals[0], type_depth + 1)?;
                    for v in vals {
                        let v_ty = Self::infer_value(v, type_depth + 1)?;
                        if v_ty != inner {
                            return Err(Error::TypeMismatch {
                                expected: Box::new(inner),
                                found: Box::new(v_ty),
                            });
                        }
                    }
                    Ok(Type::List(Box::new(inner)))
                }
            }
            Value::Record { fields } => {
                let mut tys = Vec::new();
                for (name, v) in fields {
                    tys.push((*name, Self::infer_value(v, type_depth + 1)?));
                }
                let rec = RecordType::new(tys).map_err(|_| Error::CannotInferType)?;
                Ok(Type::Record(rec))
            }
            Value::Range { .. } => Ok(Type::List(Box::new(Type::Int))),
            Value::ActionClosure { .. } => Ok(Type::Unit),
            Value::Closure {
                params, return_ty, ..
            } => {
                if let Some(ret_ty) = return_ty {
                    let mut param_types = Vec::new();
                    for param in params {
                        if let Some(param_ty) = &param.ty {
                            param_types.push(param_ty.clone());
                        } else {
                            // If any parameter lacks type annotation,
                            // we cannot statically infer the closure's
                            // full type signature without an env.
                            return Err(Error::CannotInferType);
                        }
                    }
                    let expected_param = if param_types.is_empty() {
                        Type::Unit
                    } else if param_types.len() == 1 {
                        param_types[0].clone()
                    } else {
                        let tuple_ty =
                            TupleType::new(param_types).map_err(|_| Error::InvalidTupleArity)?;
                        Type::Tuple(tuple_ty)
                    };
                    check_type(&expected_param, type_depth + 1)?;
                    check_type(ret_ty, type_depth + 1)?;
                    Ok(Type::Func(
                        Box::new(expected_param),
                        Box::new(ret_ty.clone()),
                    ))
                } else {
                    Err(Error::CannotInferType)
                }
            }
        }
    }
}

/// Perform static type checking on a program statement list
///
/// Args:
///     `program` (`&[Stmt]`): Slices of parsed statements
///     `local_services` (`&mut Env<'static, ServiceType>`): Mutable
///         environment that accumulates type information for each
///         locally-declared service; imported services are skipped
///
/// Returns:
///     `Result<(), Error>`: Ok on success
///
/// Raises:
///     `Error`: Any type error encountered during resolution
pub fn check(
    program: &[Stmt],
    local_services: &mut Env<'static, ServiceType>,
) -> Result<(), Error> {
    let mut context = Context::new(program, local_services);
    context.check_all()
}

/// The type of `member` of `service`, inferred on demand from its declaration
/// in `program`. A member whose type `local_services` already holds is not
/// inferred again, and neither is anything inferred along the way afterwards
pub(crate) fn member_type(
    program: &[Stmt],
    local_services: &mut Env<'static, ServiceType>,
    service: Symbol,
    member: Symbol,
) -> Result<Type, Error> {
    Context::new(program, local_services).type_of_member(service, member)
}

/// The type of `expr`, code of `service` in `program`, checked against
/// `annotation` if there is one, as a member's initializer is
pub(crate) fn expr_type(
    program: &[Stmt],
    local_services: &mut Env<'static, ServiceType>,
    service: Symbol,
    expr: &Expr,
    annotation: Option<&Type>,
) -> Result<Type, Error> {
    let mut context = Context::new(program, local_services);
    context.current_service = Some(service);
    let mut env = Env::new(None);
    match annotation {
        Some(expected) => {
            check_type(expected, 1)?;
            context.check_expr(expr, expected, &mut env)
        }
        None => context.infer(expr, &mut env, 1),
    }
}

#[cfg(test)]
mod tests;
