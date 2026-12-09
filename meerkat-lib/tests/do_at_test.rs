//! `@service do expr` (issue #20, part 1a): `do expr` runs as an action whose
//! home is `service`.
//!
//! Inside the operand a bare name is a local, and a member of a service is
//! written with its service, `a.x`.
//!
//! The services here live on one node without a network address. These tests
//! cover parsing, the rule for names and what a program computes. On one node
//! a member read at the target gives the same value as one sent with the
//! code, so they do not show that values travel. That is checked by the unit
//! tests in `interpreter/located.rs`, which look at the code that is sent,
//! and across nodes by `scripts/tests/integration/location`.

use meerkat_lib::net::ast::NetActionStmt;
use meerkat_lib::net::codec::{decode_action_stmt, encode_action_stmt};
use meerkat_lib::runtime::ast::{ActionStmt, Decl, Expr, Stmt};
use meerkat_lib::runtime::interner::Symbol;
use meerkat_lib::runtime::parser::parse_string;
use meerkat_lib::runtime::txn::VClock;
use meerkat_lib::runtime::update::format_decl;
use meerkat_lib::runtime::{Interner, Manager, Node};
use std::collections::HashMap;

/// The target service. Its `x` differs from the caller's `x`, so a test that
/// reads the wrong service's `x` takes the wrong branch
const B: &str = "service b {
    var x = 5;
    var hits = 0;
    pub def inc = action { hits = hits + 1; };
    pub def dec = action { hits = hits - 1; };
}";

/// Parse and start the services, with or without the static checks the CLI
/// runs on a file. Returns the manager and the program's `@test` blocks, or
/// the first failure as text
async fn start_with(
    code: &str,
    checked: bool,
) -> Result<(Manager, Vec<(Symbol, Vec<ActionStmt>)>), String> {
    let mut interner = Interner::new();
    let ast = parse_string(code, &mut interner)?;
    let mut node = Node::new();
    node.interner = interner;
    node.unified_ast = ast;
    if checked {
        node.static_checks().map_err(|e| format!("static: {e}"))?;
    }
    let local_ast = node.unified_ast.clone();
    let manager = node
        .on_manager_startup(true, None, HashMap::new(), &local_ast)
        .await
        .map_err(|e| format!("startup: {e}"))?;
    let blocks = local_ast
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::Test {
                service_name,
                stmts,
            } => Some((*service_name, stmts.clone())),
            _ => None,
        })
        .collect();
    Ok((manager, blocks))
}

async fn start(code: &str) -> Result<(Manager, Vec<(Symbol, Vec<ActionStmt>)>), String> {
    start_with(code, true).await
}

/// Start the program and run every `@test` block as one transaction
async fn run_blocks(code: &str, checked: bool) -> Result<(), String> {
    let (mut manager, blocks) = start_with(code, checked).await?;
    for (service, stmts) in &blocks {
        manager
            .execute_action(*service, stmts)
            .await
            .map_err(|e| format!("run: {e:?}"))?;
    }
    Ok(())
}

async fn run(code: &str) -> Result<(), String> {
    run_blocks(code, true).await
}

/// Service `a` with one action `go`, plus the test block that runs it
fn program(go_body: &str, check: &str) -> String {
    format!(
        "{B}
        service a {{
            var x = 7;
            def y = x + 1;
            pub def go = action {{ {go_body} }};
        }}
        @test(a) {{ do go; {check} }}"
    )
}

#[test]
fn at_service_do_parses_next_to_the_test_keyword() {
    let mut interner = Interner::new();
    let ast = parse_string(
        "@b do b.inc; @tests do x; @test(a) { do go; }",
        &mut interner,
    )
    .expect("valid syntax");
    let mut services = Vec::new();
    let mut test_blocks = 0;
    for stmt in &ast {
        match stmt {
            Stmt::ActionStmt(ActionStmt::DoAt { service, .. }) => {
                services.push(interner.get(*service).to_string())
            }
            Stmt::Test { .. } => test_blocks += 1,
            other => panic!("unexpected statement {other:?}"),
        }
    }
    assert_eq!(services, ["b", "tests"]);
    assert_eq!(test_blocks, 1);

    // A service name that is too long is a parse error, as for any name
    let long = format!("@{} do b.inc;", "x".repeat(70));
    assert!(parse_string(&long, &mut interner).is_err());
}

#[test]
fn a_write_inside_the_operand_is_a_parse_error() {
    for operand in [
        "action { x = 1; }",
        "f(fn () => action { x = 1; })",
        "action { for i in xs { x = 1; } }",
        "action { insert r into t }",
    ] {
        let mut interner = Interner::new();
        let err = parse_string(&format!("@b do {operand};"), &mut interner)
            .expect_err("a write in the operand must be rejected");
        assert!(err.contains("assignment or insert"), "{operand}: {err}");
    }
    // The same statements are fine in a plain `do`
    let mut interner = Interner::new();
    parse_string("do action { x = 1; };", &mut interner).expect("valid syntax");
}

#[tokio::test]
async fn an_unknown_service_is_a_static_error() {
    let err = run(&program("@nosuch do b.inc;", ""))
        .await
        .expect_err("`nosuch` is not a service");
    assert!(
        err.starts_with("static:") && err.contains("nosuch"),
        "{err}"
    );
}

#[tokio::test]
async fn an_unknown_service_in_unchecked_code_is_a_run_time_error() {
    let err = run_blocks(&program("@nosuch do b.inc;", ""), false)
        .await
        .expect_err("`nosuch` is not a service");
    assert!(err.starts_with("run:") && err.contains("nosuch"), "{err}");
}

#[tokio::test]
async fn an_unknown_service_in_a_nested_located_do_is_an_error() {
    // The nested statement is on the branch that is not taken. It is still
    // refused: sent by name, `nosuch` could mean a service at the target
    let code = program(
        "@b do (if 1 == 2 then action { @nosuch do b.inc; } else b.inc);",
        "",
    );
    let err = run(&code).await.expect_err("`nosuch` is not a service");
    assert!(
        err.starts_with("static:") && err.contains("nosuch"),
        "{err}"
    );
    let err = run_blocks(&code, false)
        .await
        .expect_err("`nosuch` is not a service");
    assert!(err.starts_with("run:") && err.contains("nosuch"), "{err}");
}

#[tokio::test]
async fn a_bare_member_in_the_operand_is_a_static_error() {
    let err = run(&program("@b do (if x == 7 then b.inc else b.dec);", ""))
        .await
        .expect_err("`x` must be written `a.x`");
    assert!(
        err.starts_with("static:") && err.contains("unbound variable: 'x'"),
        "{err}"
    );
}

#[tokio::test]
async fn a_bare_member_in_unchecked_code_is_a_run_time_error() {
    // The REPL and code from a peer run without the static checks
    let code = program("@b do (if x == 7 then b.inc else b.dec);", "");
    let err = run_blocks(&code, false)
        .await
        .expect_err("`x` must be written `a.x`");
    assert!(err.contains("not a local variable"), "{err}");
}

#[tokio::test]
async fn the_operand_reads_the_callers_member_by_its_service() {
    // `x` is 7 in `a` and 5 in `b`
    run(&program(
        "@b do (if a.x == 7 then b.inc else b.dec);",
        "assert(b.hits == 1);",
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn unchecked_code_reads_the_callers_member_too() {
    let code = program(
        "@b do (if a.x == 7 then b.inc else b.dec);",
        "assert(b.hits == 1);",
    );
    run_blocks(&code, false).await.unwrap();
}

#[tokio::test]
async fn a_local_stays_bare_and_travels_as_a_value() {
    run(&program(
        "let x = 9; @b do (if x == 9 then b.inc else b.dec);",
        "assert(b.hits == 1);",
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn the_operand_sees_a_write_made_earlier_in_the_same_transaction() {
    run(&program(
        "x = 8; @b do (if a.x == 8 then b.inc else b.dec);",
        "assert(b.hits == 1);",
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn a_def_of_the_caller_is_read_too() {
    run(&program(
        "@b do (if a.y == 8 then b.inc else b.dec);",
        "assert(b.hits == 1);",
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn the_targets_member_is_written_with_its_service_name() {
    run(&program(
        "@b do (if b.x == 5 then b.inc else b.dec);",
        "assert(b.hits == 1);",
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failure_after_the_located_do_undoes_it() {
    let code = format!(
        "{}\n@test(a) {{ assert(b.hits == 0); }}",
        program("@b do b.inc; assert(b.hits == 1); assert(false);", "")
    );
    let (mut manager, blocks) = start(&code).await.unwrap();
    let (service, go) = &blocks[0];
    let err = manager
        .execute_action(*service, go)
        .await
        .expect_err("the action fails on its last statement");
    assert!(format!("{err:?}").contains("Assertion"), "{err:?}");
    // The run at `b` belonged to the failed transaction
    let (service, hits_is_zero) = &blocks[1];
    manager
        .execute_action(*service, hits_is_zero)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_located_do_written_directly_in_a_test_block_runs() {
    // The path the CLI takes: each statement of the block is its own
    // transaction, and the located `do` is not inside another action
    let code = format!(
        "{B}
        service a {{ var x = 7; }}
        @test(a) {{ @b do (if a.x == 7 then b.inc else b.dec); assert(b.hits == 1); }}"
    );
    let (mut manager, blocks) = start(&code).await.unwrap();
    let (service, stmts) = &blocks[0];
    manager.execute_test_block(*service, stmts).await.unwrap();
}

#[tokio::test]
async fn a_located_do_typed_at_the_repl_runs() {
    // The REPL runs a bare statement in no service, without static checks
    let (mut manager, _) = start(B).await.unwrap();
    let typed = parse_string(
        "@b do (if b.x == 5 then b.inc else b.dec); assert(b.hits == 1);",
        &mut manager.interner,
    )
    .expect("valid syntax");
    let mut env = Vec::new();
    let mut clock = VClock::new();
    for stmt in &typed {
        let Stmt::ActionStmt(stmt) = stmt else {
            panic!("expected a statement");
        };
        manager
            .execute_statement(Symbol::empty(), stmt, &mut env, &mut clock)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_field_of_a_local_record_works_at_the_repl() {
    // REPL input is not name-resolved, so `r.f` looks like a member of a
    // service named `r`
    let (mut manager, _) = start(B).await.unwrap();
    let typed = parse_string(
        "let r = {f: 1}; @b do (if r.f == 1 then b.inc else b.dec); assert(b.hits == 1);",
        &mut manager.interner,
    )
    .expect("valid syntax");
    let mut env = Vec::new();
    let mut clock = VClock::new();
    for stmt in &typed {
        let Stmt::ActionStmt(stmt) = stmt else {
            panic!("expected a statement");
        };
        manager
            .execute_statement(Symbol::empty(), stmt, &mut env, &mut clock)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_operand_that_is_not_an_action_is_an_error() {
    let err = run(&program("@b do 3;", ""))
        .await
        .expect_err("3 is not an action");
    assert!(err.contains("do expects an action"), "{err}");
}

#[tokio::test]
async fn an_action_literal_in_the_operand_reads_the_callers_member_when_it_runs() {
    // The literal is built on `b`, which declares an `x` of its own
    run(&program("@b do action { assert(a.x == 7); };", ""))
        .await
        .unwrap();
}

#[tokio::test]
async fn an_action_literal_sees_a_write_made_before_it_reads() {
    // `b.chain` runs `a.bump` first, so the literal's `a.x` is 8. A value
    // put into the code when the statement was built would be 7
    run(
        "service a { var x = 7; pub def bump = action { x = x + 1; }; }
         service b { pub def chain = action { do a.bump; }; }
         @test(a) { @b do action { do b.chain; assert(a.x == 8); }; }",
    )
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "#86: an action literal drops a captured local that its own service also declares"]
async fn an_action_literal_reads_a_local_named_like_a_member_of_the_target() {
    // The literal is built on `b`. Building it drops the local `x`, because
    // `b` declares an `x`, so the body reads `b`'s `x`, which is 5
    run(&program("let x = 9; @b do action { assert(x == 9); };", ""))
        .await
        .unwrap();
}

#[test]
fn the_statement_survives_the_wire_and_the_update_printer() {
    let mut interner = Interner::new();
    let source =
        "service a { pub def go = action { @b do (if a.x == 7 then b.inc else b.dec); }; }";
    let ast = parse_string(source, &mut interner).expect("valid syntax");
    let Some(Stmt::Service { decls, .. }) = ast.first() else {
        panic!("expected a service");
    };
    let decl: &Decl = &decls[0];

    // Printed for a live update. The printer does not rebuild the source of
    // an action literal, with or without this statement, so only the
    // statement's own text is checked, and that it parses back
    let printed = format_decl(decl, &interner);
    let statement = "@b do if a.x == 7 then b.inc else b.dec";
    assert!(printed.contains(statement), "{printed}");
    let reparsed = parse_string(&format!("{statement};"), &mut interner).expect("parses");
    let Decl::DefDecl {
        val: Expr::Action(stmts),
        ..
    } = decl
    else {
        panic!("expected an action");
    };
    assert_eq!(reparsed, [Stmt::ActionStmt(stmts[0].clone())]);

    // Encoded for the network and decoded again
    let wire = encode_action_stmt(&stmts[0], &interner).expect("encodes");
    let back = decode_action_stmt(wire, &mut interner).expect("decodes");
    assert_eq!(back, stmts[0]);
}

#[test]
fn a_service_named_by_its_identity_survives_the_wire() {
    let mut interner = Interner::new();
    let located = |service: Symbol, member: Symbol| ActionStmt::DoAt {
        service,
        expr: Expr::ServiceAccess { service, member },
    };
    let inc = interner.insert("inc");

    // A real identity is longer than an identifier
    let identity = interner.insert_service(
        "/ip4/127.0.0.1/tcp/9000/p2p/12D3KooWL3TdAQKRe3dq8jor2mXphoAVjcUUEUurvTf3sZv5qhJw/b",
    );
    let stmt = located(identity, inc);
    let wire = encode_action_stmt(&stmt, &interner).expect("an identity encodes");
    assert_eq!(
        decode_action_stmt(wire, &mut interner).expect("decodes"),
        stmt
    );

    // An identity is a network address that ends in a name
    for bad in [
        "/ip4/127.0.0.1/tcp/9000/",
        "/b c",
        "/not-an-address/b",
        "/b",
    ] {
        let service = interner.insert_service(bad);
        assert!(
            encode_action_stmt(&located(service, inc), &interner).is_err(),
            "{bad:?} is not a service identity"
        );
    }
    // The parser is not the only check: a write in the operand is refused
    // when the statement arrives from a peer
    let writes = parse_string("do action { x = 1; };", &mut interner).expect("parses");
    let [Stmt::ActionStmt(ActionStmt::Do(operand))] = &writes[..] else {
        panic!("expected a do");
    };
    let located = ActionStmt::DoAt {
        service: interner.insert("b"),
        expr: operand.clone(),
    };
    let wire = encode_action_stmt(&located, &interner).expect("encodes");
    assert!(decode_action_stmt(wire, &mut interner).is_err());

    // A long name from a peer that is not an identity is refused, not interned
    let mut wire = encode_action_stmt(&stmt, &interner).expect("encodes");
    let NetActionStmt::DoAt { service, .. } = &mut wire else {
        panic!("expected a located do");
    };
    *service = format!("{}/b", "x".repeat(70));
    assert!(decode_action_stmt(wire, &mut interner).is_err());
}
