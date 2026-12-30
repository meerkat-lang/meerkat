//! Checking code updates without executing them (E1 of
//! `docs/plan/sequential-code-updates-plan.md`)
//!
//! An update executes its declarations as steps, in source order, against
//! the services as they are and the steps before it ("Steps" in
//! `docs/design/sequential-code-updates.md`). The checker follows the same
//! order over a static view: each member's binding (its declaration) and,
//! for a var, the type its step established. It checks each step against the
//! view before the step, then advances the view without computing a value.
//! Nothing here evaluates an initializer or a def, or needs a `Manager`.
//!
//! - **Availability.** What a step's code reads eagerly, directly, through
//!   the functions it applies, and through the current code of every def it
//!   reads, must be available: an existing member, or one an earlier step
//!   declared. The effects analysis finds the reads, from a fresh analysis
//!   of the view at each step, so a def that calls a function an earlier
//!   step replaced is analyzed with the new function.
//! - **Types.** A step's code is typed against the view. A var's type is the
//!   one its step established: var initializers are history and are not
//!   inferred again. A def's type is inferred from its current code, so
//!   reading a def that an earlier step left incompatible is an error.
//! - **Final state.** After the last step, every def is typed against the
//!   final bindings and the reactive graph must be acyclic. Declaration
//!   positions do not matter: the steps established availability. A var
//!   that may hold a function or action runs that code against the final
//!   bindings, but its type doesn't describe what the code reads (D2 of the
//!   plan). Until it does, if the update changed some member's type, such a
//!   var's initializer must type check against the final bindings.
//!
//! Delayed code in a step may name a member a later step adds. It gets the
//! type that member's own step establishes: the steps are walked until those
//! types stand still, and then checked with them.
//!
//! A member declared again in a separate update of one `atomic` block is a
//! new step. Changing a member's kind (var, def or table) is reported as not
//! yet supported (units E2 and H of the plan).
//!
//! Two interim limits. Name resolution lets a step name eagerly only the
//! members that exist before it, so such a read is reported as unavailable
//! from the resolver's error, without the step. And after `var f = e` where
//! `e` applies `f`'s old function value, the view no longer holds the old
//! function, so applying the new `f` reads only what its own code reads.
//! Execution still validates updates its own way until E2.

use std::collections::{HashMap, HashSet};

use crate::runtime::ast::{Decl, Expr, Stmt};
use crate::runtime::graphs::effects::{self, Effects, Member};
use crate::runtime::graphs::free_var::free_var;
use crate::runtime::interner::{Interner, Symbol};
use crate::runtime::nameres::{self, ExpectedSort};
use crate::runtime::node::StaticError;
use crate::runtime::tt::{self, ServiceType, Type};
use crate::runtime::Env;

/// A member's kind: what its declaration is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Var,
    Def,
    Table,
}

impl Kind {
    fn of(decl: &Decl) -> Kind {
        match decl {
            Decl::VarDecl { .. } => Kind::Var,
            Decl::DefDecl { .. } => Kind::Def,
            Decl::TableDecl { .. } => Kind::Table,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Var => "var",
            Kind::Def => "def",
            Kind::Table => "table",
        }
    }
}

/// A member whose type earlier steps of the same update changed: `types`
/// holds its type before the first such step, then each type a step gave
/// it, in order
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Changed {
    member: Member,
    types: Vec<Type>,
}

/// Why an update fails the check
#[derive(Debug)]
pub(crate) enum Error {
    /// A step reads a member that this update declares at that step or
    /// later. `step` is the member the step declares, when known; `through`
    /// is the def whose code makes the read, if the step doesn't make it
    /// itself
    Unavailable {
        step: Option<Member>,
        read: Member,
        through: Option<Member>,
    },
    /// A step changes a member's kind, which execution doesn't support yet
    KindChange {
        service: Symbol,
        member: Symbol,
        from: Kind,
        to: Kind,
    },
    /// A step's code fails a static check against the view before it
    Step {
        service: Symbol,
        member: Symbol,
        cause: Box<StaticError>,
        changed: Vec<Changed>,
    },
    /// A var that may hold a function or action has an initializer that
    /// doesn't type check against the final bindings, after the update
    /// changed some member's type
    StoredCode {
        member: Member,
        cause: Box<StaticError>,
        changed: Vec<Changed>,
    },
    /// The state the update leaves fails a static check: `member` is the def
    /// whose code fails, if a def's does
    Final {
        member: Option<Member>,
        cause: Box<StaticError>,
        changed: Vec<Changed>,
    },
}

impl Error {
    /// The error in program terms
    pub(crate) fn message(&self, interner: &Interner) -> String {
        let name = |s: Symbol| interner.get(s).to_string();
        // A member of the step's own service by name, another as `s.m`
        let member = |service: Symbol, (owner, m): Member| match owner == service {
            true => format!("'{}'", name(m)),
            false => format!("'{}.{}'", name(owner), name(m)),
        };
        // The cause, and the type changes that may explain it
        let explained = |cause: &StaticError, changed: &[Changed]| -> String {
            let cause = cause.message(interner);
            if changed.is_empty() {
                return cause;
            }
            let notes: Vec<_> = changed
                .iter()
                .map(|c| {
                    let types: Vec<_> = c
                        .types
                        .iter()
                        .map(|t| t.display(interner).to_string())
                        .collect();
                    format!(
                        "'{}.{}' changed type from {}",
                        name(c.member.0),
                        name(c.member.1),
                        types.join(" to ")
                    )
                })
                .collect();
            format!(
                "{} ({} earlier in this update).",
                cause.trim_end_matches('.'),
                notes.join(", ")
            )
        };
        match self {
            Error::Unavailable {
                step: Some((service, step)),
                read,
                through,
            } => {
                let through = match through {
                    Some(def) => format!(" through def {}", member(*service, *def)),
                    None => String::new(),
                };
                format!(
                    "update of service '{}', step '{}': reads {}{through} before the step \
                     that declares it",
                    name(*service),
                    name(*step),
                    member(*service, *read),
                )
            }
            Error::Unavailable {
                step: None, read, ..
            } => format!(
                "update reads '{}.{}' before the step that declares it",
                name(read.0),
                name(read.1)
            ),
            Error::KindChange {
                service,
                member,
                from,
                to,
            } => format!(
                "update of service '{}', step '{}': changing a {} into a {} is not supported yet",
                name(*service),
                name(*member),
                from.name(),
                to.name()
            ),
            Error::Step {
                service,
                member,
                cause,
                changed,
            } => format!(
                "update of service '{}', step '{}': {}",
                name(*service),
                name(*member),
                explained(cause, changed)
            ),
            Error::StoredCode {
                member: (service, var),
                cause,
                changed,
            } => format!(
                "after the update, var '{}' of service '{}' may hold code that no longer type \
                 checks: {}",
                name(*var),
                name(*service),
                explained(cause, changed)
            ),
            Error::Final {
                member,
                cause,
                changed,
            } => {
                let at = match member {
                    Some((service, def)) => {
                        format!(" in def '{}' of service '{}'", name(*def), name(*service))
                    }
                    None => String::new(),
                };
                format!("after the update{at}: {}", explained(cause, changed))
            }
        }
    }
}

fn update_error(error: Error) -> StaticError {
    StaticError::Update(Box::new(error))
}

/// A static view of a program's services: each member's binding, and the
/// type of each member as the program or an update's step established it
pub(crate) struct View {
    /// The services, each member declared once, as name resolution left them
    program: Vec<Stmt>,
    types: HashMap<Member, Type>,
}

impl View {
    /// The view of `program`, services that passed `check_program`, whose
    /// member types are in `types`
    pub(crate) fn new(program: Vec<Stmt>, types: &Env<'static, ServiceType>) -> View {
        let mut known = HashMap::new();
        for stmt in &program {
            let Stmt::Service { name, decls } = stmt else {
                continue;
            };
            let Some(service) = types.find(*name) else {
                continue;
            };
            for decl in decls {
                if let Some(ty) = service.fields().find(decl.name()) {
                    known.insert((*name, decl.name()), ty.clone());
                }
            }
        }
        View {
            program,
            types: known,
        }
    }

    /// The services as the view has them
    pub(crate) fn program(&self) -> &[Stmt] {
        &self.program
    }

    /// The type environment for checking code against the view: the type of
    /// each var, and an empty record for every service, so that defs are
    /// inferred again from their current code
    pub(crate) fn var_types(&self) -> Env<'static, ServiceType> {
        var_types(&self.program, &self.types, &HashMap::new())
    }

    /// Check `transaction`, the updates of one `update` or `atomic` statement,
    /// and advance the view to the state it leaves. On failure the view is
    /// unchanged
    pub(crate) fn check(&mut self, transaction: &[Stmt]) -> Result<(), StaticError> {
        let mut updates = Vec::new();
        flatten(transaction, &mut updates);
        for update in &updates {
            let Stmt::Update {
                service_name,
                decls,
            } = update
            else {
                continue;
            };
            if service_decls(&self.program, *service_name).is_none() {
                return Err(StaticError::Types(tt::check::Error::UnknownUpdateTarget(
                    *service_name,
                )));
            }
            tt::check::check_unique_members(*service_name, decls).map_err(StaticError::Types)?;
        }

        // Every step, in source order across the updates
        let new_members = {
            let mut new = HashMap::new();
            let mut index = 0;
            for update in &updates {
                if let Stmt::Update {
                    service_name,
                    decls,
                } = update
                {
                    for decl in decls {
                        let member = (*service_name, decl.name());
                        if decl_of(&self.program, member).is_none() {
                            new.entry(member).or_insert(index);
                        }
                        index += 1;
                    }
                }
            }
            new
        };
        nameres::resolve_in(&self.program, [], &mut updates)
            .map_err(|e| unavailable_name(e, &new_members))?;
        let steps: Vec<(Symbol, Decl)> = updates
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Update {
                    service_name,
                    decls,
                } => Some(decls.iter().map(|decl| (*service_name, decl.clone()))),
                _ => None,
            })
            .flatten()
            .collect();

        // Delayed code in a step may name a member a later step adds, which
        // has the type its own step establishes. Walk the steps until those
        // types stand still, then check each step with them
        let mut future = HashMap::new();
        if !new_members.is_empty() {
            for _ in 0..=steps.len() {
                let walked = walk(self, &steps, &new_members, &future, false)?;
                let next: HashMap<Member, Type> = new_members
                    .iter()
                    .filter_map(|(m, first)| walked.step_types.get(first).map(|t| (*m, t.clone())))
                    .collect();
                if next == future {
                    break;
                }
                future = next;
            }
        }
        let walked = walk(self, &steps, &new_members, &future, true)?;
        check_final(&walked.program, &walked.types, &walked.changed)?;
        self.program = walked.program;
        self.types = walked.types;
        Ok(())
    }
}

/// The view after a walk over an update's steps
struct Walked {
    program: Vec<Stmt>,
    types: HashMap<Member, Type>,
    /// The members whose types the steps changed, even if a later step
    /// changed one back: code typed between the two saw the other type
    changed: Vec<Changed>,
    /// The type each step established, by its index
    step_types: HashMap<usize, Type>,
}

/// Check `steps` in order from `view`, advancing a copy of it. `future` holds
/// the types members the update adds get at their own steps, as far as they
/// are known. A strict walk stops at the first error; otherwise a step that
/// fails establishes no type and the walk goes on
fn walk(
    view: &View,
    steps: &[(Symbol, Decl)],
    new_members: &HashMap<Member, usize>,
    future: &HashMap<Member, Type>,
    strict: bool,
) -> Result<Walked, StaticError> {
    let mut walked = Walked {
        program: view.program.clone(),
        types: view.types.clone(),
        changed: Vec::new(),
        step_types: HashMap::new(),
    };
    for (index, (service, decl)) in steps.iter().enumerate() {
        let checked = check_step(
            &walked.program,
            &walked.types,
            steps,
            new_members,
            future,
            index,
            &walked.changed,
        );
        let member = (*service, decl.name());
        match checked {
            Ok(ty) => {
                if let Some(old) = walked.types.get(&member).filter(|old| **old != ty) {
                    match walked.changed.iter_mut().find(|c| c.member == member) {
                        Some(c) => c.types.push(ty.clone()),
                        None => walked.changed.push(Changed {
                            member,
                            types: vec![old.clone(), ty.clone()],
                        }),
                    }
                }
                walked.types.insert(member, ty.clone());
                walked.step_types.insert(index, ty);
            }
            Err(e) if strict => return Err(e),
            Err(_) => {}
        }
        install(&mut walked.program, *service, decl.clone());
    }
    Ok(walked)
}

/// The updates of `stmts`, in source order, with `atomic` blocks opened
fn flatten(stmts: &[Stmt], into: &mut Vec<Stmt>) {
    for stmt in stmts {
        match stmt {
            Stmt::Atomic { updates } => flatten(updates, into),
            Stmt::Update { .. } => into.push(stmt.clone()),
            _ => {}
        }
    }
}

/// A name resolution error, as an availability error if it names a member
/// the update declares later: name resolution lets a step name eagerly only
/// the members that exist before it. The error's context is the service the
/// name was looked up in. A table name is never eager in an update (only an
/// action's statements name one, and they see every member of the update),
/// so an unknown table is no availability error: the member isn't a table
fn unavailable_name(error: nameres::Error, new_members: &HashMap<Member, usize>) -> StaticError {
    let missing_member = match &error {
        nameres::Error::UnknownIdentifier {
            name,
            expected: ExpectedSort::Service | ExpectedSort::Variable,
            context_name: Some(service),
        }
        | nameres::Error::UnknownReceiver {
            name,
            context_name: Some(service),
        } => Some((*service, *name)),
        _ => None,
    };
    if let Some(read) = missing_member {
        if new_members.contains_key(&read) {
            return update_error(Error::Unavailable {
                step: None,
                read,
                through: None,
            });
        }
    }
    StaticError::Names(error)
}

fn service_decls(program: &[Stmt], service: Symbol) -> Option<&[Decl]> {
    program.iter().find_map(|stmt| match stmt {
        Stmt::Service { name, decls } if *name == service => Some(decls.as_slice()),
        _ => None,
    })
}

fn decl_of(program: &[Stmt], (service, member): Member) -> Option<&Decl> {
    service_decls(program, service)?
        .iter()
        .find(|decl| decl.name() == member)
}

/// Bind `decl` in `service`: in place of the member's declaration, or after
/// the service's last member if it is new. Positions don't affect the checks
fn install(program: &mut [Stmt], service: Symbol, decl: Decl) {
    for stmt in program {
        let Stmt::Service { name, decls } = stmt else {
            continue;
        };
        if *name != service {
            continue;
        }
        match decls.iter_mut().find(|d| d.name() == decl.name()) {
            Some(existing) => *existing = decl,
            None => decls.push(decl),
        }
        return;
    }
}

/// Whether a value of type `ty` may be or contain a function or an action,
/// whose type is `Unit`
fn holds_code(ty: &Type) -> bool {
    match ty {
        Type::Func(..) | Type::Unit => true,
        Type::Tuple(tuple) => tuple.iter().any(holds_code),
        Type::Record(record) => record.fields().iter().any(|(_, ty)| holds_code(ty)),
        Type::List(element) => holds_code(element),
        Type::Int | Type::String | Type::Bool | Type::UnresolvedService(_) => false,
    }
}

/// The type environment for checking code against `program`: each var's
/// type from `types`, and each member in `pinned` with its type there,
/// whatever its kind. Every other def is inferred again from its code
fn var_types(
    program: &[Stmt],
    types: &HashMap<Member, Type>,
    pinned: &HashMap<Member, Type>,
) -> Env<'static, ServiceType> {
    let mut env = Env::new(None);
    for stmt in program {
        let Stmt::Service { name, decls } = stmt else {
            continue;
        };
        let mut service = ServiceType::default();
        for decl in decls {
            let member = (*name, decl.name());
            let ty = match (pinned.get(&member), decl) {
                (Some(ty), _) => Some(ty),
                (None, Decl::VarDecl { .. }) => types.get(&member),
                (None, _) => None,
            };
            if let Some(ty) = ty {
                let _ = service.add_field(decl.name(), ty.clone());
            }
        }
        env.bind(*name, service);
    }
    env
}

/// What evaluating `reads` reads: the members themselves, and through each
/// available def, what its current code reads. Each read maps to the def
/// whose code made it, if one did: the nearest, so a read the code makes
/// itself has none. None if the analysis exceeded the depth limit
fn closure<'a>(
    effects: &mut Effects<'a>,
    program: &'a [Stmt],
    reads: HashSet<Member>,
    unavailable: &HashMap<Member, usize>,
) -> Option<HashMap<Member, Option<Member>>> {
    let mut seen: HashMap<Member, Option<Member>> = HashMap::new();
    let mut level: Vec<(Member, Option<Member>)> = sorted(reads).map(|m| (m, None)).collect();
    while !level.is_empty() {
        let mut next = Vec::new();
        for (member, through) in level {
            if seen.contains_key(&member) {
                continue;
            }
            seen.insert(member, through);
            if unavailable.contains_key(&member) {
                continue;
            }
            if let Some(Decl::DefDecl { val, .. }) = decl_of(program, member) {
                let reads = effects.eager_reads(member.0, val)?;
                next.extend(sorted(reads).map(|read| (read, Some(member))));
            }
        }
        level = next;
    }
    Some(seen)
}

fn sorted(members: HashSet<Member>) -> impl Iterator<Item = Member> {
    let mut members: Vec<_> = members.into_iter().collect();
    members.sort();
    members.into_iter()
}

/// Check step `index` of `steps` against `program`, the view before it, and
/// return the type of the member it declares
fn check_step(
    program: &[Stmt],
    types: &HashMap<Member, Type>,
    steps: &[(Symbol, Decl)],
    new_members: &HashMap<Member, usize>,
    future: &HashMap<Member, Type>,
    index: usize,
    changed: &[Changed],
) -> Result<Type, StaticError> {
    let (service, decl) = &steps[index];
    let (service, name) = (*service, decl.name());
    let member = (service, name);
    let existing = decl_of(program, member);
    if let Some(existing) = existing {
        let (from, to) = (Kind::of(existing), Kind::of(decl));
        if from != to {
            return Err(update_error(Error::KindChange {
                service,
                member: name,
                from,
                to,
            }));
        }
    }

    // The members this step may not read eagerly: those the update declares
    // here or later. Their declarations join the view, so that delayed code
    // naming them has their types; the step's own declaration replaces the
    // member's unless it is a var initializer, which reads the old binding
    let unavailable: HashMap<Member, usize> = new_members
        .iter()
        .filter(|(_, &first)| first >= index)
        .map(|(&m, &first)| (m, first))
        .collect();
    let mut view = program.to_vec();
    let mut later: Vec<_> = unavailable.iter().collect();
    later.sort_by_key(|(_, &first)| first);
    for (&(owner, _), &first) in later {
        if first != index {
            install(&mut view, owner, steps[first].1.clone());
        }
    }
    if existing.is_none() || !matches!(decl, Decl::VarDecl { .. }) {
        install(&mut view, service, decl.clone());
    }
    // A member a later step adds has the type its own step establishes, once
    // known, whether it is a var or a def
    let pinned: HashMap<Member, Type> = unavailable
        .iter()
        .filter(|(_, &first)| first > index)
        .filter_map(|(member, _)| future.get(member).map(|ty| (*member, ty.clone())))
        .collect();
    let step_error = |cause: StaticError, changed: Vec<Changed>| {
        update_error(Error::Step {
            service,
            member: name,
            cause: Box::new(cause),
            changed,
        })
    };

    let (Decl::VarDecl { val, ty, .. } | Decl::DefDecl { val, ty, .. }) = decl else {
        let mut env = var_types(&view, types, &pinned);
        return tt::check::member_type(&view, &mut env, service, name)
            .map_err(|e| step_error(StaticError::Types(e), Vec::new()));
    };

    let mut effects = Effects::new(&view, HashMap::new());
    let depth_limit = || {
        StaticError::Effects(effects::Error::DepthLimitExceeded {
            service,
            member: name,
        })
    };
    let reads = effects.eager_reads(service, val).ok_or_else(depth_limit)?;
    let reads = closure(&mut effects, &view, reads, &unavailable).ok_or_else(depth_limit)?;
    if matches!(decl, Decl::DefDecl { .. }) && reads.contains_key(&member) {
        return Err(StaticError::Effects(effects::Error::Cycle {
            service,
            member: name,
        }));
    }
    if let Some((&read, &through)) = reads
        .iter()
        .filter(|(read, _)| unavailable.contains_key(read))
        .min_by_key(|(read, _)| unavailable[read])
    {
        return Err(update_error(Error::Unavailable {
            step: Some(member),
            read,
            through,
        }));
    }

    let mut env = var_types(&view, types, &pinned);
    let typed = match (decl, existing) {
        (Decl::VarDecl { .. }, Some(_)) => {
            tt::check::expr_type(&view, &mut env, service, val, ty.as_ref())
        }
        _ => tt::check::member_type(&view, &mut env, service, name),
    };
    typed.map_err(|e| {
        let relevant = explaining(changed, service, val, |m| reads.contains_key(m));
        step_error(StaticError::Types(e), relevant)
    })
}

/// The type changes that may explain a type error in `val`, code of
/// `service`: those to a member the code reads eagerly, or to a member of
/// its service that the code names, which includes its delayed code
fn explaining(
    changed: &[Changed],
    service: Symbol,
    val: &Expr,
    reads: impl Fn(&Member) -> bool,
) -> Vec<Changed> {
    let named = free_var(val, &HashSet::new());
    changed
        .iter()
        .filter(|c| reads(&c.member) || (c.member.0 == service && named.contains(&c.member.1)))
        .cloned()
        .collect()
}

/// Check the state an update leaves: every def well typed against the final
/// bindings, and the reactive graph acyclic
fn check_final(
    program: &[Stmt],
    types: &HashMap<Member, Type>,
    changed: &[Changed],
) -> Result<(), StaticError> {
    let mut env = var_types(program, types, &HashMap::new());
    for stmt in program {
        let Stmt::Service { name, decls } = stmt else {
            continue;
        };
        for decl in decls {
            let Decl::DefDecl { val, .. } = decl else {
                continue;
            };
            let member = (*name, decl.name());
            if let Err(e) = tt::check::member_type(program, &mut env, *name, decl.name()) {
                let reads = Effects::new(program, HashMap::new())
                    .eager_reads(*name, val)
                    .unwrap_or_default();
                let relevant = explaining(changed, *name, val, |m| reads.contains(m));
                return Err(update_error(Error::Final {
                    member: Some(member),
                    cause: Box::new(StaticError::Types(e)),
                    changed: relevant,
                }));
            }
        }
    }
    // A var keeps the type its step established, but a function or action
    // it holds runs against the bindings of the time it is called. Until
    // stored code has types of its own (D2 of the plan), a var that may hold
    // code must have an initializer that type checks against the final
    // bindings, once the update has changed some member's type
    if !changed.is_empty() {
        for stmt in program {
            let Stmt::Service { name, decls } = stmt else {
                continue;
            };
            for decl in decls {
                let Decl::VarDecl { val, .. } = decl else {
                    continue;
                };
                let member = (*name, decl.name());
                let Some(ty) = types.get(&member).filter(|ty| holds_code(ty)) else {
                    continue;
                };
                if let Err(e) = tt::check::expr_type(program, &mut env, *name, val, Some(ty)) {
                    return Err(update_error(Error::StoredCode {
                        member,
                        cause: Box::new(StaticError::Types(e)),
                        changed: changed.to_vec(),
                    }));
                }
            }
        }
    }
    effects::check_graph(program).map_err(|e| {
        update_error(Error::Final {
            member: None,
            cause: Box::new(StaticError::Effects(e)),
            changed: Vec::new(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::node::check_program;
    use crate::runtime::parser::parse_string;

    /// Check `source` as `--check` does: its services as a program to
    /// initialize, then each `update` or `atomic` statement as one
    /// transaction. Returns the final view, or the first error's text
    fn check(source: &str) -> Result<(View, Interner), String> {
        let mut interner = Interner::new();
        let program = parse_string(source, &mut interner).expect("parses");
        let (updates, mut services): (Vec<Stmt>, Vec<Stmt>) = program
            .into_iter()
            .partition(|stmt| matches!(stmt, Stmt::Update { .. } | Stmt::Atomic { .. }));
        let types = check_program(&mut services).map_err(|e| e.message(&interner))?;
        let mut view = View::new(services, &types);
        for update in updates {
            view.check(&[update]).map_err(|e| e.message(&interner))?;
        }
        Ok((view, interner))
    }

    fn accepted(source: &str) -> (View, Interner) {
        check(source).unwrap_or_else(|e| panic!("expected the check to pass, got: {e}"))
    }

    fn rejected(source: &str) -> String {
        match check(source) {
            Ok(_) => panic!("expected the check to fail"),
            Err(e) => e,
        }
    }

    /// The type the view gives `service.member`
    fn type_of(view: &View, interner: &mut Interner, service: &str, member: &str) -> Type {
        let member = (interner.insert(service), interner.insert(member));
        view.types[&member].clone()
    }

    // Availability

    #[test]
    fn a_step_reads_a_member_an_earlier_step_added() {
        accepted("service s { var x = 1; } update s { var added = 2; var result = added; }");
    }

    #[test]
    fn a_step_may_not_read_a_member_a_later_step_adds() {
        let e =
            rejected("service s { var x = 1; } update s { var result = added; var added = 2; }");
        assert_eq!(e, "update reads 's.added' before the step that declares it");
    }

    #[test]
    fn a_step_may_not_read_a_field_of_a_member_a_later_step_adds() {
        let e = rejected(
            "service s { var x = 1; }
             update s { var result = added.a; var added = {a: 2}; }",
        );
        assert_eq!(e, "update reads 's.added' before the step that declares it");

        let e = rejected("service s { var x = 1; } update s { var result = missing.a; }");
        assert_eq!(e, "Unknown identifier 'missing' in service 's'");
    }

    #[test]
    fn a_step_reads_the_old_binding_of_a_member_a_later_step_replaces() {
        accepted("service s { var added = 1; } update s { var result = added; var added = 2; }");
    }

    /// The design's `f`, `d`, `later` example: `d` is unchanged, but reading
    /// it calls the new `f`, which reads `later` before its step
    #[test]
    fn reading_an_unchanged_def_checks_the_function_it_now_calls() {
        let e = rejected(
            "service s { var f = fn () => 1; def d = f(); }
             update s { var f = fn () => later; var result = d; var later = 2; }",
        );
        assert_eq!(
            e,
            "update of service 's', step 'result': reads 'later' through def 'd' before the \
             step that declares it"
        );
        accepted(
            "service s { var f = fn () => 1; def d = f(); }
             update s { var f = fn () => later; var later = 2; var result = d; }",
        );
    }

    #[test]
    fn creating_a_function_reads_nothing_but_calling_it_does() {
        accepted("service s { var x = 1; } update s { var f = fn () => later; var later = 2; var r = f(); }");
        let e = rejected(
            "service s { var x = 1; } update s { var f = fn () => later; var r = f(); var later = 2; }",
        );
        assert_eq!(
            e,
            "update of service 's', step 'r': reads 'later' before the step that declares it"
        );
    }

    #[test]
    fn a_function_passed_to_another_is_checked_where_it_is_called() {
        let e = rejected(
            "service s { var call = fn (g: () -> int) => g(); }
             update s { var f = fn () => later; var r = call(f); var later = 2; }",
        );
        assert!(e.contains("step 'r': reads 'later'"), "{e}");
    }

    /// Both branches of a conditional count: the checker doesn't run the
    /// condition to choose the code it checks
    #[test]
    fn a_conditional_function_is_checked_on_every_branch() {
        let e = rejected(
            "service s { var c = true; var a = 1; var f = fn () => a; def d = f(); }
             update s { var f = if c then (fn () => a) else (fn () => later); var r = d; var later = 2; }",
        );
        assert!(e.contains("step 'r': reads 'later' through def 'd'"), "{e}");
        accepted(
            "service s { var c = true; var a = 1; var b = 2; var f = fn () => a; def d = f(); }
             update s { var f = if c then (fn () => a) else (fn () => b); var r = d; }",
        );
    }

    /// `z` is a member of `t`, which an earlier step added; `s` has none
    #[test]
    fn an_unknown_name_is_no_availability_error_for_a_member_of_another_service() {
        let e = rejected(
            "service s { var x = 1; } service t { var x = 1; }
             atomic { update t { var z = 1; } update s { var y = z; } }",
        );
        assert!(e.starts_with("Unknown identifier 'z'"), "{e}");
    }

    /// Delayed code naming `later` gets the type `later`'s own step
    /// establishes, after `x` became a string
    #[test]
    fn delayed_code_sees_a_later_members_type_from_its_own_step() {
        accepted(
            "service s { var x = 1; }
             update s { var f: () -> string = fn () => later; var x = \"a\"; var later = x; }",
        );
        let e = rejected(
            "service s { var x = 1; }
             update s { var f: () -> int = fn () => later; var x = \"a\"; var later = x; }",
        );
        assert!(
            e.starts_with("update of service 's', step 'f': type check error"),
            "{e}"
        );
    }

    #[test]
    fn availability_follows_source_order_across_the_updates_of_an_atomic_block() {
        let e = rejected(
            "service s { var x = 1; } service t { var y = 1; }
             atomic { update s { var a = t.z; } update t { var z = 2; } }",
        );
        assert_eq!(e, "update reads 't.z' before the step that declares it");
        accepted(
            "service s { var x = 1; } service t { var y = 1; }
             atomic { update t { var z = 2; } update s { var a = t.z; } }",
        );
    }

    /// A def's eager reads are checked at its own step, although it is
    /// evaluated only when read
    #[test]
    fn a_def_step_reads_only_available_members() {
        let e = rejected(
            "service s { var x = 1; } service t { var y = 1; }
             atomic { update s { def a = t.z; } update t { var z = 2; } }",
        );
        assert_eq!(
            e,
            "update of service 's', step 'a': reads 't.z' before the step that declares it"
        );
    }

    // Old values and types

    #[test]
    fn a_var_initializer_reads_the_old_value_of_its_own_member() {
        accepted("service s { var x = 1; } update s { var x = x + 1; }");
    }

    #[test]
    fn a_def_step_may_not_read_its_own_member() {
        let e = rejected("service s { var x = 1; def d = x; } update s { def d = d + 1; }");
        assert_eq!(
            e,
            "type check error: dependency cycle detected at service 's', member 'd'."
        );
    }

    /// The design's example: `before` keeps the old integer, and reads after
    /// the replacement see the string
    #[test]
    fn reads_before_a_replacement_see_the_old_type_and_after_it_the_new() {
        let (view, mut interner) = accepted(
            "service s { var x = 1; def d = x * 2; }
             update s { var before = x; var x = \"a\"; var after = x; def d = x; }",
        );
        assert_eq!(type_of(&view, &mut interner, "s", "before"), Type::Int);
        assert_eq!(type_of(&view, &mut interner, "s", "after"), Type::String);
        let e = rejected(
            "service s { var x = 1; }
             update s { var x = \"a\"; var after = x + 1; }",
        );
        assert_eq!(
            e,
            "update of service 's', step 'after': type check error: type mismatch: expected \
             int, found string ('s.x' changed type from int to string earlier in this update)."
        );
    }

    /// A var initializer is history: replacing `x` later doesn't retype `saved`
    #[test]
    fn a_var_keeps_the_type_its_step_established() {
        let (view, mut interner) = accepted(
            "service s { var x = 1; var saved = 0; }
             update s { var saved = x + 1; var x = \"a\"; }",
        );
        assert_eq!(type_of(&view, &mut interner, "s", "saved"), Type::Int);
    }

    /// Checking evaluates no initializer: the division is accepted, and the
    /// type error after it is still found
    #[test]
    fn checking_reports_a_type_error_without_evaluating_earlier_steps() {
        accepted("service s { var y = 1; } update s { var x = 1 / 0; }");
        let e = rejected("service s { var y = 1; } update s { var x = 1 / 0; var z = x + true; }");
        assert_eq!(
            e,
            "update of service 's', step 'z': type check error: type mismatch: expected int, \
             found bool."
        );
    }

    /// Evaluating `g(1)` would never finish
    #[test]
    fn checking_calls_no_function() {
        accepted(
            "service s { var g: (int) -> int = fn (n: int) => g(n); }
             update s { var y = g(1); }",
        );
    }

    // Repeated declarations and kinds

    #[test]
    fn a_member_declared_twice_in_one_update_block_is_rejected() {
        let e = rejected("service s { var x = 1; } update s { var y = 1; var y = 2; }");
        assert_eq!(e, "type check error: duplicate member 'y' in service 's'.");
    }

    #[test]
    fn separate_updates_of_an_atomic_block_may_declare_a_member_again() {
        accepted(
            "service s { var x = 1; }
             atomic { update s { var x = x + 1; } update s { var x = x * 2; } }",
        );
        accepted(
            "service s { var x = 1; }
             atomic { update s { var y = 1; } update s { var y = y + 1; } }",
        );
    }

    #[test]
    fn changing_a_members_kind_is_not_supported_yet() {
        let e = rejected(
            "service s { var x = 1; var y = 5; } update s { var x0 = x; def x = x0 + y; }",
        );
        assert_eq!(
            e,
            "update of service 's', step 'x': changing a var into a def is not supported yet"
        );
        let e = rejected("service t { var y = 5; def d = y * 2; } update t { var d = d; }");
        assert_eq!(
            e,
            "update of service 't', step 'd': changing a def into a var is not supported yet"
        );
    }

    // The final state

    #[test]
    fn a_retained_def_must_be_well_typed_against_the_final_bindings() {
        let e = rejected("service s { var x = 1; def d = x * 2; } update s { var x = \"a\"; }");
        assert_eq!(
            e,
            "after the update in def 'd' of service 's': type check error: type mismatch: \
             expected int, found string ('s.x' changed type from int to string earlier in this \
             update)."
        );
        accepted("service s { var x = 1; def d = x * 2; } update s { var x = \"a\"; def d = x; }");
    }

    /// `f`'s body runs against the final bindings when `d` calls it
    #[test]
    fn a_function_a_var_holds_must_type_check_against_the_final_bindings() {
        let e = rejected(
            "service s { var x = 1; var f = fn () => x + 1; def d = f(); }
             update s { var x = \"a\"; }",
        );
        assert_eq!(
            e,
            "after the update, var 'f' of service 's' may hold code that no longer type checks: \
             type check error: type mismatch: expected int, found string ('s.x' changed type \
             from int to string earlier in this update)."
        );
        accepted(
            "service s { var x = 1; var f = fn () => x + 1; def d = f(); }
             update s { var x = \"a\"; var f = fn () => 1; }",
        );
        accepted(
            "service s { var x = 1; var g = fn () => 2; def d = g(); }
             update s { var x = \"a\"; }",
        );
    }

    /// Code left incompatible for some steps is valid if nothing runs it
    /// before it is repaired
    #[test]
    fn a_def_read_while_temporarily_incompatible_is_rejected() {
        let e = rejected(
            "service s { var x = 1; def d = x + 1; }
             update s { var x = \"a\"; var y = d; def d = x; }",
        );
        assert!(
            e.starts_with("update of service 's', step 'y': type check error"),
            "{e}"
        );
    }

    /// `r` would divide by zero at its own step, but nothing reads it there
    #[test]
    fn a_def_is_not_evaluated_at_its_step() {
        accepted("service s { var x = 0; } update s { def r = 10 / x; var x = 2; }");
    }

    #[test]
    fn the_final_reactive_graph_must_be_acyclic() {
        let e = rejected(
            "service s { var c = true; var a = 1; var f = fn () => a; def d = f(); def e = d + 1; }
             update s { var f = if c then (fn () => a) else (fn () => e); }",
        );
        assert_eq!(
            e,
            "after the update: type check error: dependency cycle detected at service 's', \
             member 'd'."
        );
    }

    /// Storage order doesn't matter: `a` keeps its place before `b`, which
    /// it now reads, here and in a later update
    #[test]
    fn the_final_state_has_no_declaration_order_check() {
        accepted(
            "service s { var a = 1; }
             update s { var b = 2; var a = b; }
             update s { var c = a; def d = a + b; }",
        );
    }

    #[test]
    fn the_265_example_is_valid() {
        accepted(
            "service weather_station { var temperature = 72; pub def is_warm = temperature > 65; }
             update weather_station {
                 var temperature = 22;
                 var is_celsius = true;
                 pub def is_warm = if is_celsius then temperature > 18 else temperature > 65;
             }",
        );
    }

    #[test]
    fn a_failed_check_leaves_the_view_unchanged() {
        let mut interner = Interner::new();
        let mut services =
            parse_string("service s { var x = 1; def d = x * 2; }", &mut interner).unwrap();
        let types = check_program(&mut services)
            .map_err(|e| e.message(&interner))
            .unwrap();
        let mut view = View::new(services, &types);
        let before = (view.program.clone(), view.types.clone());
        let update = parse_string("update s { var y = 3; var x = \"a\"; }", &mut interner).unwrap();
        assert!(view.check(&update).is_err());
        assert_eq!((view.program.clone(), view.types.clone()), before);
    }

    #[test]
    fn delayed_code_sees_a_later_defs_type_from_its_own_step() {
        accepted(
            "service s { var x = 1; }
             update s { var f: () -> string = fn () => d; var x = \"a\"; def d = x; }",
        );
        let e = rejected(
            "service s { var x = 1; }
             update s { var f: () -> int = fn () => d; var x = \"a\"; def d = x; }",
        );
        assert!(e.starts_with("update of service 's', step 'f': "), "{e}");
    }

    #[test]
    fn an_unknown_table_is_no_availability_error() {
        let e = rejected(
            "service s { var x = 1; }
             update s { var t = 1; var a = action { insert { c: 1 } into t }; }",
        );
        assert!(!e.contains("before the step"), "{e}");
        assert!(e.contains("'t'"), "{e}");
    }

    #[test]
    fn a_type_change_note_lists_every_type_the_member_had() {
        let e = rejected(
            "service s { var x = 1; }
             atomic { update s { var x = \"a\"; } update s { var x = true; var y = x + 1; } }",
        );
        assert!(
            e.ends_with("('s.x' changed type from int to string to bool earlier in this update)."),
            "{e}"
        );
    }

    #[test]
    fn a_type_changed_and_back_still_rechecks_stored_code() {
        // Nothing typed against the intermediate type: the stored code
        // checks against the final bindings
        accepted(
            "service s { var x = 1; var f = fn () => x + 1; def d = f(); }
             atomic { update s { var x = \"a\"; } update s { var x = 2; } }",
        );
        // `f` was typed while `x` was a string
        let e = rejected(
            "service s { var x = 1; }
             atomic {
                 update s { var x = \"a\"; var f: () -> string = fn () => x; }
                 update s { var x = 2; }
             }",
        );
        assert!(
            e.starts_with("after the update, var 'f' of service 's' may hold code"),
            "{e}"
        );
        assert!(
            e.ends_with("('s.x' changed type from int to string to int earlier in this update)."),
            "{e}"
        );
    }

    #[test]
    fn a_type_change_note_covers_delayed_code() {
        let e = rejected(
            "service s { var x = 1; }
             update s { var x = \"a\"; var f = fn () => x + 1; }",
        );
        assert!(e.starts_with("update of service 's', step 'f': "), "{e}");
        assert!(
            e.ends_with("('s.x' changed type from int to string earlier in this update)."),
            "{e}"
        );
    }

    #[test]
    fn a_type_change_note_covers_a_retained_defs_delayed_code() {
        let e = rejected(
            "service s { var x = 1; def f = fn () => x + 1; }
             update s { var x = \"a\"; }",
        );
        assert!(
            e.starts_with("after the update in def 'f' of service 's': "),
            "{e}"
        );
        assert!(
            e.ends_with("('s.x' changed type from int to string earlier in this update)."),
            "{e}"
        );
    }
}
