//! Integration tests for atomic update transactions (`runtime::update`)
//!
//! Validates atomic hot-reloading updates on `Manager` instances,
//! testing state separation, replacement-only bounds checks, static
//! analysis validation, and commit fidelity across all high-level
//! algorithm steps

use meerkat_lib::net::ast::NetValue;
use meerkat_lib::net::{
    Address, ClockEntry, MeerkatMessage, NetworkActor, NetworkCommand, NetworkEvent, NetworkReply,
    ServiceNetId,
};
use meerkat_lib::runtime::{
    ast::{ActionStmt, Expr, Stmt, Value},
    interpreter::EvalError,
    limits::MAX_PENDING_UPDATES_PER_PEER,
    parser::parse_string,
    testing::{listening, TestNode},
    txn::{TxnId, VarLock},
    update::{format_update_source, Transaction},
    Interner, Manager, Node, Symbol,
};
use std::collections::HashMap;
use std::time::Duration;

fn set_int(name: Symbol, n: i32) -> ActionStmt {
    ActionStmt::Assign {
        name,
        expr: Expr::Literal {
            val: Value::Int { val: n },
        },
    }
}

/// Helper function to create an initialized test node
///
/// Builds a default running environment containing service `s1` with
/// initial state `var x = 10` and `pub def y = (x * 2)`
///
/// Returns:
///     `TestNode`: Ready test node
async fn setup_test_node() -> TestNode {
    TestNode::new(
        "
        service s1 {
            var x = 10;
            pub def y = (x * 2);
        }
    ",
    )
    .await
}

/// Parse `code` on `node` and apply it as a code update, waiting for the
/// first values of what it introduces
async fn update_service_code(node: &mut TestNode, code: &str) -> Result<(), EvalError> {
    let ast = node.with(|m| parse_string(code, &mut m.interner).unwrap());
    node.poll_update(Transaction::new(ast)).await
}

#[tokio::test]
async fn serialized_record_and_call_updates_preserve_their_results() {
    for (expression, expected) in [
        ("{f: 1}.f", 1),
        ("{f: 1, g: 2}.f", 1),
        ("{f: (1 + 2)}.f", 3),
        ("{f: (if true then 1 else 2)}.f", 1),
        ("if {xs: (0..3)}.xs == [0, 1, 2] then 1 else 0", 1),
        (
            "if {ys: (map (row in t where true) (row.a))}.ys == [] then 1 else 0",
            1,
        ),
        ("{r: {f: 1}}.r.f", 1),
        ("(if true then {f: 1} else {f: 2}).f", 1),
        ("s.r.f", 1),
        ("s.mk(1).f", 1),
        ("(if true then s.f else s.g)(1)", 2),
        ("(if false then s.f else s.g)(1)", 3),
    ] {
        let initial = "service s {
            table t { a: int, b: int, };
            var r = {f: 1}; def mk = fn(n: int) => {f: n};
            def f = fn(n: int) => n + 1; def g = fn(n: int) => n + 2;
        }";
        let source = format!("update s {{ def result: int = {expression}; }}");
        let mut local = TestNode::new(initial).await;
        update_service_code(&mut local, &source).await.unwrap();
        let [service, result] = local.syms(["s", "result"]);
        assert_eq!(
            local.stored_value(service, result),
            Value::Int { val: expected }
        );

        // Forwarded code updates use source text, so exercise the formatter,
        // receiver's parser, and update transaction together.
        let mut interner = Interner::new();
        let original = parse_string(&source, &mut interner).unwrap();
        let Stmt::Update {
            service_name,
            decls,
        } = &original[0]
        else {
            panic!("expected an update");
        };
        let payload = format_update_source(*service_name, decls, &interner);
        let mut receiver = TestNode::new(initial).await;
        update_service_code(&mut receiver, &payload)
            .await
            .unwrap_or_else(|err| panic!("{source} -> {payload}: {err}"));
        let [service, result] = receiver.syms(["s", "result"]);
        assert_eq!(
            receiver.stored_value(service, result),
            Value::Int { val: expected },
            "{source} -> {payload}"
        );
    }
}

/// A function or action body reads a field of a member declared after it, in
/// a service and in an update
#[tokio::test]
async fn deferred_bodies_read_fields_of_later_members() {
    let members = "pub def f = fn () => r.a; pub def go = action { x = r.a; }; var r = {a: 1};";
    let mut declared = TestNode::new(&format!("service s {{ var x = 0; {members} }}")).await;
    let mut updated = TestNode::new("service s { var x = 0; }").await;
    update_service_code(&mut updated, &format!("update s {{ {members} }}"))
        .await
        .unwrap();

    for node in [&mut declared, &mut updated] {
        update_service_code(node, "update s { var result = f(); }")
            .await
            .unwrap();
        let [s, x, result, go] = node.syms(["s", "x", "result", "go"]);
        assert_eq!(node.stored_value(s, result), Value::Int { val: 1 });

        let run = ActionStmt::Do(Expr::Variable { name: go });
        node.execute_action(s, &[run]).await.unwrap();
        assert_eq!(node.stored_value(s, x), Value::Int { val: 1 });
    }
}

/// A member declared after a function or action body hides the outer service
/// of the same name there, in a service and in an update. What calls the
/// function follows the member, not the service
#[tokio::test]
async fn later_members_hide_outer_services_in_deferred_bodies() {
    let outer = "service r { var a = 2; }";
    let members = "pub def f = fn () => r.a; pub def go = action { x = r.a; }; var r = {a: 1};";
    let mut declared =
        TestNode::new(&format!("{outer} service s {{ var x = 0; {members} }}")).await;
    let mut updated = TestNode::new(&format!("{outer} service s {{ var x = 0; }}")).await;
    update_service_code(&mut updated, &format!("update s {{ {members} }}"))
        .await
        .unwrap();

    for node in [&mut declared, &mut updated] {
        update_service_code(node, "update s { pub def d = f(); }")
            .await
            .unwrap();
        let [s, x, d, go] = node.syms(["s", "x", "d", "go"]);
        assert_eq!(node.stored_value(s, d), Value::Int { val: 1 });

        update_service_code(node, "update r { var a = 20; }")
            .await
            .unwrap();
        assert_eq!(node.stored_value(s, d), Value::Int { val: 1 });
        update_service_code(node, "update s { var r = {a: 10}; }")
            .await
            .unwrap();
        assert_eq!(node.stored_value(s, d), Value::Int { val: 10 });

        let run = ActionStmt::Do(Expr::Variable { name: go });
        node.execute_action(s, &[run]).await.unwrap();
        assert_eq!(node.stored_value(s, x), Value::Int { val: 10 });
    }
}

/// The member is selected before its type is checked, so reading a field of
/// an int is an error even where the service it hides has that member
#[tokio::test]
async fn hidden_service_is_not_a_fallback_for_a_later_member() {
    let mut node = TestNode::new("service r { var a = 2; } service s { var x = 0; }").await;
    let result = update_service_code(
        &mut node,
        "update s { pub def f = fn () => r.a; var r = 1; }",
    )
    .await;
    assert!(result.is_err());
}

/// A member a separate, later update adds does not change what a body
/// installed before it reads
#[tokio::test]
async fn separate_update_keeps_an_installed_service_reference() {
    let mut node = TestNode::new(
        "service r { var a = 2; } service s { var x = 0; pub def f = fn () => r.a; }",
    )
    .await;
    update_service_code(&mut node, "update s { var r = {a: 1}; }")
        .await
        .unwrap();
    update_service_code(&mut node, "update s { var result = f(); }")
        .await
        .unwrap();
    let [s, result] = node.syms(["s", "result"]);
    assert_eq!(node.stored_value(s, result), Value::Int { val: 2 });
}

/// Verify Step 1: Malformed update syntax is rejected during parsing
///
/// Ensures syntax validation fails early before `Transaction` creation
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_step1_receive_and_limits_syntax_error() {
    let mut interner = Interner::new();

    let malformed_update_code = "
        update s1 {
            var x = ;
        }
    ";
    let parse_res = parse_string(malformed_update_code, &mut interner);
    assert!(parse_res.is_err());
}

/// Verify Step 2: Lock acquisition conflict aborts update safely
///
/// Pre-locks variable `x` with `VarLock::WriteLocked` and asserts that
/// `Transaction::poll` fails while preserving the original `x = 10` state
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_step2_locking_conflict() {
    let mut node = setup_test_node().await;
    let [s1_sym, x_sym] = node.syms(["s1", "x"]);

    node.with(|m| {
        let lock_txn_id = TxnId::new(m.node_id);
        if let Some(service) = m.services.get_mut(&s1_sym) {
            if let Some(var_state) = service.vars.get_mut(&x_sym) {
                var_state.lock = VarLock::WriteLocked(lock_txn_id);
            }
        }
    });

    let update_code = "
        update s1 {
            var x = 99;
        }
    ";
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_err());

    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 10 });
}

/// Verify Step 3: Non-existent target service update rejection
///
/// Asserts that attempting to update an unknown service `nonexistent_service`
/// is cleanly rejected during transaction validation, returning `Err`
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_step3_nonexistent_service_rejection() {
    let mut node = setup_test_node().await;

    let invalid_update_code = "
        update nonexistent_service {
            var x = 99;
        }
    ";
    let poll_res = update_service_code(&mut node, invalid_update_code).await;
    assert!(poll_res.is_err());

    let [s1_sym, x_sym] = node.syms(["s1", "x"]);
    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 10 });
}

/// Verify Step 4 & 5: Static validation rejection untaints state
///
/// Sends an update assigning a `String` to integer field `x` and asserts
/// that typechecking fails while `Manager` runtime state remains intact
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_step4_and_5_static_validation_rejection() {
    let mut node = setup_test_node().await;

    let ill_typed_update_code = "
        update s1 {
            var x = \"string_value_instead_of_int\";
        }
    ";
    let poll_res = update_service_code(&mut node, ill_typed_update_code).await;
    assert!(poll_res.is_err());

    let [s1_sym, x_sym] = node.syms(["s1", "x"]);
    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 10 });
}

/// Verify Step 6: Old-state evaluation constraint failure aborts
///
/// Sends an update containing a division-by-zero expression `(1 / 0)`
/// and verifies that evaluation against the old state fails safely
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_step6_old_state_evaluation_failure() {
    let mut node = setup_test_node().await;

    let eval_fail_update_code = "
        update s1 {
            var x = (1 / 0);
        }
    ";
    let poll_res = update_service_code(&mut node, eval_fail_update_code).await;
    assert!(poll_res.is_err());

    let [s1_sym, x_sym] = node.syms(["s1", "x"]);
    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 10 });
}

/// Verify Step 8 & 9: Successful update commit and def propagation
///
/// Applies `var x = 42` to service `s1`, asserting that `x` updates to `42`
/// and evaluating `y` (`x * 2`) yields `84`
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_step8_and_9_success_and_propagation() {
    let mut node = setup_test_node().await;

    let update_code = "
        update s1 {
            var x = 42;
        }
    ";
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_ok());

    let [s1_sym, x_sym, y_sym] = node.syms(["s1", "x", "y"]);
    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 42 });

    let y_expr = node.with(|m| m.services[&s1_sym].defs.get(&y_sym).cloned().unwrap());
    let y_val = node.eval(s1_sym, &y_expr, &[]).await.unwrap();
    assert_eq!(y_val, Value::Int { val: 84 });
}

/// Verify type change rejection when dependent expression breaks
///
/// Updating `x` from `Int` to `String` while `y = (x * 2)` exists must fail
/// static typechecking and preserve the original `x = 10` state
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_type_change_incompatible_rejection() {
    let mut node = setup_test_node().await;

    let incompatible_update_code = "
        update s1 {
            var x = \"hello\";
        }
    ";
    let poll_res = update_service_code(&mut node, incompatible_update_code).await;
    assert!(poll_res.is_err());

    let [s1_sym, x_sym] = node.syms(["s1", "x"]);
    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 10 });
}

/// Verify valid type shift when dependent expressions are compatible
///
/// Updates `x` from `Int` to `String` and updates `label` to return `x`,
/// asserting that the type change commits and evaluates correctly
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_type_change_valid_shift() {
    let initial_code = "
        service s1 {
            var x = 10;
            pub def label = \"initial\";
        }
    ";
    let mut node = TestNode::new(initial_code).await;

    let update_code = "
        update s1 {
            var x = \"migrated\";
            pub def label = x;
        }
    ";
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_ok());

    let [s1_sym, x_sym, label_sym] = node.syms(["s1", "x", "label"]);
    assert_eq!(
        node.stored_value(s1_sym, x_sym),
        Value::String {
            val: "migrated".to_string()
        }
    );

    let label_expr = node.with(|m| m.services[&s1_sym].defs.get(&label_sym).cloned().unwrap());
    let label_val = node.eval(s1_sym, &label_expr, &[]).await.unwrap();
    assert_eq!(
        label_val,
        Value::String {
            val: "migrated".to_string()
        }
    );
}

/// Verify that introducing a new field during an update is supported
///
/// Introducing `is_celsius` during an update on `s1` appends the declaration
/// to `existing_decls` and populates `service.vars` upon commit
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_supports_introducing_new_field() {
    let mut node = setup_test_node().await;

    let add_field_update_code = "
        update s1 {
            var is_celsius = true;
        }
    ";
    let poll_res = update_service_code(&mut node, add_field_update_code).await;
    assert!(poll_res.is_ok(), "poll error: {:?}", poll_res);

    let [s1_sym, is_celsius_sym] = node.syms(["s1", "is_celsius"]);
    assert_eq!(
        node.stored_value(s1_sym, is_celsius_sym),
        Value::Bool { val: true }
    );
}

/// Verify that updating a service cannot remove existing fields
///
/// Ensures updating `x` in `s1` retains all existing fields (`x` and `y`)
/// in the runtime `Manager` service environment without dropping members
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_rejects_removing_existing_field() {
    let initial_code = "
        service s1 {
            var x = 10;
            var y = 20;
        }
    ";
    let mut node = TestNode::new(initial_code).await;

    let update_code = "
        update s1 {
            var x = 99;
        }
    ";
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_ok());

    let [s1_sym, x_sym, y_sym] = node.syms(["s1", "x", "y"]);
    assert_eq!(node.stored_value(s1_sym, x_sym), Value::Int { val: 99 });
    assert_eq!(node.stored_value(s1_sym, y_sym), Value::Int { val: 20 });
}

/// Verify introducing a new field fails when whole-service lock is held
///
/// Attempting to introduce `new_field` while another transaction holds a
/// whole-service lock on `s1` returns `Err` under wait-die deadlock prevention
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_new_field_conflict_service_lock_rejection() {
    let mut node = setup_test_node().await;

    let s1_sym = node.sym("s1");
    let holder_txn = TxnId::new(999);
    node.with(|m| m.services.get_mut(&s1_sym).unwrap().service_lock = Some(holder_txn));

    let update_code = "
        update s1 {
            var new_field = 42;
        }
    ";
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_err());

    let new_field_sym = node.sym("new_field");
    node.with(|m| assert!(!m.services[&s1_sym].vars.contains_key(&new_field_sym)));
}

/// Verify introducing multiple new variables and reactive defs in update
///
/// Ensures an update introducing `new_a`, `new_b`, and reactive `sum`
/// succeeds and correctly populates service state upon commit
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_multiple_new_fields_and_reactive_defs_success() {
    let mut node = setup_test_node().await;

    let update_code = "
        update s1 {
            var new_a = 10;
            var new_b = 20;
            pub def sum = new_a + new_b;
        }
    ";
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_ok(), "poll error: {:?}", poll_res);

    let [s1_sym, new_a_sym, new_b_sym, sum_sym] = node.syms(["s1", "new_a", "new_b", "sum"]);
    assert_eq!(node.stored_value(s1_sym, new_a_sym), Value::Int { val: 10 });
    assert_eq!(node.stored_value(s1_sym, new_b_sym), Value::Int { val: 20 });

    let sum_val = node.lookup(sum_sym, s1_sym, None).await.unwrap();
    assert_eq!(sum_val, Value::Int { val: 30 });
}

/// Verify that an atomic block containing updates for multiple services
/// applies all updates atomically
#[tokio::test]
async fn test_atomic_block_multiple_services_update() {
    let initial_code = "
        service s1 {
            var x = 10;
        }
        service s2 {
            var y = 20;
        }
    ";
    let mut node = TestNode::new(initial_code).await;

    let atomic_code = "
        atomic {
            update s1 {
                var x = 100;
            }
            update s2 {
                var y = 200;
            }
        }
    ";
    let ast =
        node.with(|m| parse_string(atomic_code, &mut m.interner).expect("atomic parse failed"));
    assert_eq!(ast.len(), 1);

    if let Stmt::Atomic { updates } = &ast[0] {
        let txn = Transaction::new(updates.clone());
        let poll_res = node.poll_update(txn).await;
        assert!(poll_res.is_ok(), "poll error: {:?}", poll_res);
    } else {
        panic!("expected Stmt::Atomic");
    }

    let [s1_sym, s2_sym, x_sym, y_sym] = node.syms(["s1", "s2", "x", "y"]);
    node.with(|m| {
        let s1 = m.services.get(&s1_sym).expect("service s1 missing");
        assert_eq!(
            s1.vars.get(&x_sym).expect("var x missing").value,
            Value::Int { val: 100 }
        );

        let s2 = m.services.get(&s2_sym).expect("service s2 missing");
        assert_eq!(
            s2.vars.get(&y_sym).expect("var y missing").value,
            Value::Int { val: 200 }
        );
    });
}

/// Verify that an update introducing a new def correctly re-wires listeners
/// so subsequent var assignments trigger reactive propagation
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_listener_rewiring_propagation() {
    let mut node = node_after_update(
        "
        service s1 {
            var x = 10;
        }
        ",
        "
        update s1 {
            var x = 10;
            pub def y = (x + 1);
        }
        ",
    )
    .await;

    let [s1_sym, x_sym, y_sym] = node.syms(["s1", "x", "y"]);

    // Assign x = 20 to trigger reactive propagation over newly re-wired listener
    node.execute_action(s1_sym, &[set_int(x_sym, 20)])
        .await
        .unwrap();

    let y_val = node.lookup(y_sym, s1_sym, None).await.unwrap();
    assert_eq!(y_val, Value::Int { val: 21 });
}

/// Verify cross-service dependency listener re-wiring during update
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_cross_service_listener_rewiring() {
    let mut node = node_after_update(
        "
        service s1 {
            var x = 10;
        }
        service s2 {
            pub def y = s1.x;
        }
        ",
        "
        update s2 {
            pub def y = (s1.x * 3);
        }
        ",
    )
    .await;

    let [s1_sym, s2_sym, x_sym, y_sym] = node.syms(["s1", "s2", "x", "y"]);

    // Assign s1.x = 5 to trigger propagation across services
    node.execute_action(s1_sym, &[set_int(x_sym, 5)])
        .await
        .unwrap();

    let y_val = node.lookup(y_sym, s2_sym, None).await.unwrap();
    assert_eq!(y_val, Value::Int { val: 15 });
}

/// Verify that adding a new cross-service dependency in an update
/// block correctly rewires listener edges
///
/// Ensures listener edges are dynamically established when a definition
/// is updated to reference a cross-service variable
///
/// Returns:
///     `()`
#[tokio::test]
async fn test_update_adds_new_cross_service_listener_edge() {
    let mut node = node_after_update(
        "
        service s1 {
            var x = 100;
        }
        service s2 {
            pub def y = 1;
        }
        ",
        "
        update s2 {
            pub def y = s1.x;
        }
        ",
    )
    .await;

    let [s1_sym, s2_sym, x_sym, y_sym] = node.syms(["s1", "s2", "x", "y"]);

    // Assign s1.x = 200 to verify the newly wired cross-service listener triggers
    node.execute_action(s1_sym, &[set_int(x_sym, 200)])
        .await
        .unwrap();

    let y_val = node.lookup(y_sym, s2_sym, None).await.unwrap();
    assert_eq!(y_val, Value::Int { val: 200 });
}

/// Start a node on `initial_code`, then apply `update_code` to it
async fn node_after_update(initial_code: &str, update_code: &str) -> TestNode {
    let mut node = TestNode::new(initial_code).await;
    let poll_res = update_service_code(&mut node, update_code).await;
    assert!(poll_res.is_ok(), "poll error: {:?}", poll_res);
    node
}

/// Verify an update that turns a def into a var stops it listening to the
/// member the def read in the same service
///
/// This went wrong when the old def stayed in `service.defs` after the update
/// and the listener wiring consulted it (#210): the var stayed wired, and the
/// next change to `x` re-ran the old expression `x + 1` over the var's own
/// value
#[tokio::test]
async fn test_update_def_to_var_unwires_same_service_listener() {
    let mut node = node_after_update(
        "
        service s1 {
            var x = 1;
            pub def d = x + 1;
        }
        ",
        "
        update s1 {
            var d: int = x;
        }
        ",
    )
    .await;

    let [s1_sym, x_sym, d_sym] = node.syms(["s1", "x", "d"]);

    node.execute_action(s1_sym, &[set_int(d_sym, 50)])
        .await
        .unwrap();
    node.execute_action(s1_sym, &[set_int(x_sym, 11)])
        .await
        .unwrap();

    let d_val = node.lookup(d_sym, s1_sym, None).await.unwrap();
    assert_eq!(
        d_val,
        Value::Int { val: 50 },
        "12 means the var was recomputed from the old def expression"
    );
}

/// Verify an update that turns a def into a var stops it listening to the
/// member the def read in another service
#[tokio::test]
async fn test_update_def_to_var_unwires_cross_service_listener() {
    let mut node = node_after_update(
        "
        service b {
            var m = 1;
            pub def mm = m;
        }
        service a {
            pub def d = b.mm + 1;
        }
        ",
        "
        update a {
            var d: int = b.mm;
        }
        ",
    )
    .await;

    let [a_sym, b_sym, m_sym, d_sym] = node.syms(["a", "b", "m", "d"]);

    node.execute_action(a_sym, &[set_int(d_sym, 50)])
        .await
        .unwrap();
    node.execute_action(b_sym, &[set_int(m_sym, 11)])
        .await
        .unwrap();

    let d_val = node.lookup(d_sym, a_sym, None).await.unwrap();
    assert_eq!(
        d_val,
        Value::Int { val: 50 },
        "12 means the var was recomputed from the old def expression"
    );
}

/// Verify an update that turns a def into a var is not undone by an `Update`
/// from a subscription the def made before
///
/// An owner on another node keeps the def's subscription after the update,
/// since nothing cancels it, and keeps sending `Update`s for it. Calling
/// `handle_update` directly delivers one the way the network dispatcher would.
/// Two things each keep the var safe: the update's commit rebuilds
/// `service.defs` without the old def, and a delivery is dropped unless the
/// def's current graph reads that member (`Manager::accept_delivery`)
#[tokio::test]
async fn test_update_def_to_var_ignores_update_from_stale_subscription() {
    let mut node = node_after_update(
        "
        service b {
            var m = 1;
            pub def mm = m;
        }
        service a {
            pub def d = b.mm + 1;
        }
        ",
        "
        update a {
            var d: int = b.mm;
        }
        ",
    )
    .await;

    let [a_sym, b_sym, mm_sym, d_sym] = node.syms(["a", "b", "mm", "d"]);

    node.with(|m| {
        assert!(
            !m.services[&a_sym].defs.contains_key(&d_sym),
            "the update must drop the old def expression for `d`"
        )
    });

    node.execute_action(a_sym, &[set_int(d_sym, 50)])
        .await
        .unwrap();
    node.with(|m| {
        let a_id = m.services[&a_sym].id.clone();
        let value =
            meerkat_lib::net::codec::encode_value(&Value::Int { val: 11 }, &m.interner).unwrap();
        m.handle_update(
            a_id,
            d_sym,
            (b_sym, mm_sym),
            value,
            Default::default(),
            None,
        );

        assert!(
            !m.services[&a_sym].dep_cache.contains_key(&d_sym),
            "an `Update` for a listener that is no longer a def must be ignored"
        );
    });
    let d_val = node.lookup(d_sym, a_sym, None).await.unwrap();
    assert_eq!(
        d_val,
        Value::Int { val: 50 },
        "12 means the var was recomputed from the old def expression"
    );
}

/// Verify empty statement lists do not panic and complete cleanly
#[tokio::test]
async fn test_update_empty_statements_no_panic() {
    let interner = Interner::new();
    let mut node = TestNode::from_manager(Manager::new(interner));
    let txn = Transaction::new(Vec::new());
    let poll_res = node.poll_update(txn).await;
    assert!(
        poll_res.is_ok(),
        "Empty transaction poll should succeed as no-op"
    );
}

/// Verify that failing to create a service due to type mismatch cleans the unified AST
///
/// This ensures phantom `Stmt::Service` nodes are not left in the AST when initialization
/// rolls back due to a failure (e.g. type error).
#[tokio::test]
async fn test_integration_create_service_rollback_cleans_ast() {
    let mut node = setup_test_node().await;

    let [bad_s_sym, x_sym] = node.syms(["bad_service", "x"]);

    // Construct a declaration that adds an Int and a Bool, which will fail type checking/eval
    let bad_decls = vec![meerkat_lib::runtime::ast::Decl::VarDecl {
        name: x_sym,
        ty: None,
        val: meerkat_lib::runtime::ast::Expr::Binop {
            op: meerkat_lib::runtime::ast::BinOp::Add,
            expr1: Box::new(meerkat_lib::runtime::ast::Expr::Literal {
                val: Value::Int { val: 42 },
            }),
            expr2: Box::new(meerkat_lib::runtime::ast::Expr::Literal {
                val: Value::Bool { val: false },
            }),
        },
    }];

    let create_result = node.create_service(bad_s_sym, bad_decls).await;
    assert!(create_result.is_err(), "Service creation should fail");

    node.with(|m| {
        assert!(
            !m.unified_ast().iter().any(|s| {
                if let meerkat_lib::runtime::ast::Stmt::Service { name, .. } = s {
                    *name == bad_s_sym
                } else {
                    false
                }
            }),
            "Phantom service must not remain in unified_ast after integration rollback"
        )
    });
}

// Hot updates publish after successful recomputation when the value/clock pair
// changes or a source-change notification is pending.
async fn setup_gate_test_node() -> (TestNode, NetworkActor, Address) {
    let (network, _) = listening().await;
    let (peer, address) = listening().await;
    let mut interner = Interner::new();
    let ast = parse_string(
        "service remote {
            var input = 20;
            pub def current = input;
        }
        service local {
            var x = 1;
            var y = 1;
            pub def result = x + 1;
            pub def downstream = result * 2;
        }",
        &mut interner,
    )
    .unwrap();
    let local = interner.insert("local");
    let local_ast: Vec<_> = ast
        .iter()
        .filter(|stmt| matches!(stmt, Stmt::Service { name, .. } if *name == local))
        .cloned()
        .collect();
    let mut node = Node::new();
    node.interner = interner;
    node.unified_ast = ast;
    node.static_checks().unwrap();
    let runtime = node
        .on_runtime_startup(
            true,
            Some(network),
            HashMap::from([("remote".to_string(), format!("{}/remote", address.0))]),
            &local_ast,
        )
        .await
        .unwrap();
    (TestNode::from_runtime(runtime), peer, address)
}

fn subscribe(node: &mut TestNode, address: &Address) {
    let [local, result, sink] = node.syms(["local", "result", "sink"]);
    node.with(|m| {
        m.handle_request_updates(
            local,
            result,
            ServiceNetId("observer".to_string()),
            sink,
            address.0.clone(),
        )
    });
}

async fn next_message(peer: &mut NetworkActor) -> MeerkatMessage {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match peer.event_rx.recv().await.expect("network remains open") {
                NetworkEvent::MessageReceived { msg, .. } => return msg,
                NetworkEvent::SendFailed { error, .. } => panic!("send failed: {error:?}"),
                _ => {}
            }
        }
    })
    .await
    .expect("expected message must arrive")
}

async fn assert_update(
    peer: &mut NetworkActor,
    expected_value: i32,
    expected_clock: &[(&str, &str, u64)],
) {
    loop {
        match next_message(peer).await {
            MeerkatMessage::Ping { .. } => continue,
            MeerkatMessage::Update {
                listener_service,
                listener_def,
                source_service,
                member,
                value,
                clock,
                ..
            } => {
                assert_eq!(listener_service, "observer");
                assert_eq!(listener_def, "sink");
                assert_eq!(source_service, "local");
                assert_eq!(member, "result");
                assert!(matches!(value, NetValue::Int { val } if val == expected_value));
                let actual: HashMap<_, _> = clock
                    .into_iter()
                    .map(|entry| ((entry.service, entry.member), entry.counter))
                    .collect();
                let expected = expected_clock
                    .iter()
                    .map(|&(service, member, counter)| {
                        ((service.to_string(), member.to_string()), counter)
                    })
                    .collect();
                assert_eq!(actual, expected);
                return;
            }
            other => panic!("expected result Update, got {other:?}"),
        }
    }
}

// Message IDs are assigned synchronously when a send is submitted. Markers
// count sends without depending on packet order or a no-message timeout.
fn send_marker(node: &mut TestNode, address: &Address) -> u64 {
    let msg = MeerkatMessage::Ping {
        content: "send marker".to_string(),
    };
    let sent = node.with(|m| {
        let network = m.network.as_ref().unwrap();
        network.send_message(address.clone(), msg)
    });
    match sent {
        Ok(msg_id) => msg_id.0,
        Err(error) => panic!("marker send failed: {error:?}"),
    }
}

#[tokio::test]
async fn test_update_waits_for_missing_input_without_publishing() {
    let (mut node, mut peer, address) = setup_gate_test_node().await;
    subscribe(&mut node, &address);
    assert_update(&mut peer, 2, &[]).await;
    let [local, result, downstream, remote, current, input] = node.syms([
        "local",
        "result",
        "downstream",
        "remote",
        "current",
        "input",
    ]);
    let before = send_marker(&mut node, &address);

    update_service_code(
        &mut node,
        "update local { pub def result = remote.current + 1; }",
    )
    .await
    .unwrap();

    let after = send_marker(&mut node, &address);
    // The only operation send is the subscription to the new remote input.
    // The second marker itself consumes one additional ID.
    assert_eq!(
        after - before,
        2,
        "blocked hot update must not publish its old result"
    );
    node.with(|m| {
        let vars = &m.services[&local].vars;
        assert_eq!(vars[&result].value, Value::Int { val: 2 });
        assert!(vars[&result].vector_clock.is_empty());
        assert_eq!(vars[&downstream].value, Value::Int { val: 4 });
        assert!(vars[&downstream].vector_clock.is_empty());
        assert!(!m.services[&local]
            .dep_cache
            .get(&result)
            .and_then(|cache| cache.get(&(remote, current))?.newest())
            .is_some_and(|entry| entry.1.is_some()));
    });

    let (listener_service, listener_def, reply_to) = loop {
        match next_message(&mut peer).await {
            MeerkatMessage::Ping { .. } => continue,
            MeerkatMessage::RequestUpdates {
                service,
                member,
                listener_service,
                listener_def,
                reply_to,
                ..
            } => {
                assert_eq!(service, "remote");
                assert_eq!(member, "current");
                break (listener_service, listener_def, reply_to);
            }
            other => panic!("expected subscription, got {other:?}"),
        }
    };
    let reply = peer
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(reply_to),
            msg: MeerkatMessage::Update {
                listener_service,
                listener_def,
                source_service: "remote".to_string(),
                member: "current".to_string(),
                value: NetValue::Int { val: 20 },
                clock: vec![ClockEntry {
                    service: "remote".to_string(),
                    member: "input".to_string(),
                    counter: 1,
                }],
                sources: Some(vec![("remote".into(), "input".into())]),
            },
        })
        .await;
    assert!(matches!(reply, NetworkReply::MessageSent { .. }));
    tokio::time::timeout(
        Duration::from_secs(10),
        node.wait_until(|m| {
            m.services[&local]
                .dep_cache
                .get(&result)
                .and_then(|cache| cache.get(&(remote, current))?.newest())
                .is_some_and(|entry| entry.1.is_some())
        }),
    )
    .await
    .expect("initial input must resume recomputation");

    let clock = HashMap::from([((remote, input), 1)]);
    node.with(|m| {
        assert_eq!(
            m.services[&local].dep_cache[&result][&(remote, current)]
                .retained
                .clone()
                .unwrap(),
            (
                Value::Int { val: 20 },
                Some(clock.clone()),
                Some(std::collections::HashSet::from([(remote, input)]))
            )
        );
        let vars = &m.services[&local].vars;
        assert_eq!(vars[&result].value, Value::Int { val: 21 });
        assert_eq!(vars[&result].vector_clock, clock);
        assert_eq!(vars[&downstream].value, Value::Int { val: 42 });
        assert_eq!(vars[&downstream].vector_clock, clock);
    });
    assert_update(&mut peer, 21, &[("remote", "input", 1)]).await;
}

/// Send `msg` from `from` to the node at `to`
async fn send(from: &mut NetworkActor, to: &Address, msg: MeerkatMessage) {
    let sent = from
        .handle_command(NetworkCommand::SendMessage {
            addr: to.clone(),
            msg,
        })
        .await;
    assert!(matches!(sent, NetworkReply::MessageSent { .. }));
}

/// A request for the code update `decls` of `service`, answered at `reply_to`
fn update_request(
    request_id: u64,
    service: &str,
    decls: &str,
    reply_to: &Address,
) -> MeerkatMessage {
    MeerkatMessage::UpdateServiceRequest {
        request_id,
        txn_id: None,
        service_name: service.to_string(),
        source: format!("update {service} {{ {decls} }}"),
        reply_to: reply_to.0.clone(),
    }
}

/// Send `node` a code update that adds `def` to `local`. The def reads
/// `remote.current`, so it has no first value, and the update no reply, until
/// the owner of `remote` answers the def's subscription
async fn request_update(
    from: &mut NetworkActor,
    reply_to: &Address,
    node: &Address,
    request_id: u64,
    def: &str,
) {
    let decls = format!("pub def {def} = remote.current;");
    send(
        from,
        node,
        update_request(request_id, "local", &decls, reply_to),
    )
    .await;
}

/// Serve what `node` receives until `peer` gets its next message
async fn serve_until_received(node: &mut TestNode, peer: &mut NetworkActor) -> MeerkatMessage {
    tokio::select! {
        msg = next_message(peer) => msg,
        _ = node.serve() => unreachable!(),
    }
}

/// Whether `msg` subscribes `def` to its input, as applying the update that
/// adds the def does
fn subscribes(msg: &MeerkatMessage, def: &str) -> bool {
    matches!(msg, MeerkatMessage::RequestUpdates { listener_def, .. } if listener_def == def)
}

/// Whether `msg` refuses the update request `id` because of its peer's limit
fn refuses(msg: &MeerkatMessage, id: u64) -> bool {
    matches!(
        msg,
        MeerkatMessage::UpdateServiceResponse { request_id, error: Some(error) }
            if *request_id == id && error == "Too many pending updates from this peer"
    )
}

/// A node holds a code update until its new defs have first values, and only
/// `MAX_PENDING_UPDATES_PER_PEER` of them for one peer: the peer's next update
/// is refused, another peer's is not, and one answered makes room for another
#[tokio::test]
async fn test_update_requests_held_for_first_values_are_limited_per_peer() {
    // `peer` owns `remote`: an applied update sends it the subscription of
    // the def it adds, which stays unanswered
    let (mut m, mut peer, address) = setup_gate_test_node().await;
    let (mut other, other_address) = listening().await;
    let node = Address::new(m.with(|m| m.local_reply_addr()));

    request_update(&mut peer, &address, &node, 0, "held0").await;
    let MeerkatMessage::RequestUpdates {
        listener_service,
        listener_def,
        reply_to,
        ..
    } = serve_until_received(&mut m, &mut peer).await
    else {
        panic!("an applied update subscribes its new def");
    };
    for id in 1..MAX_PENDING_UPDATES_PER_PEER as u64 {
        let def = format!("held{id}");
        request_update(&mut peer, &address, &node, id, &def).await;
        let applied = serve_until_received(&mut m, &mut peer).await;
        assert!(subscribes(&applied, &def), "{applied:?}");
    }

    request_update(&mut peer, &address, &node, 100, "refused").await;
    let refused = serve_until_received(&mut m, &mut peer).await;
    assert!(
        refuses(&refused, 100),
        "the peer has as many updates held as a node holds for one: {refused:?}"
    );

    request_update(&mut other, &other_address, &node, 101, "others").await;
    let applied = serve_until_received(&mut m, &mut peer).await;
    assert!(
        subscribes(&applied, "others"),
        "another peer's update is applied all the same: {applied:?}"
    );

    // The first def gets its input, so its update is answered
    let input = MeerkatMessage::Update {
        listener_service,
        listener_def,
        source_service: "remote".to_string(),
        member: "current".to_string(),
        value: NetValue::Int { val: 20 },
        clock: vec![ClockEntry {
            service: "remote".to_string(),
            member: "input".to_string(),
            counter: 1,
        }],
        sources: Some(vec![("remote".into(), "input".into())]),
    };
    send(&mut peer, &Address::new(reply_to), input).await;
    let answered = serve_until_received(&mut m, &mut peer).await;
    assert!(
        matches!(
            answered,
            MeerkatMessage::UpdateServiceResponse {
                request_id: 0,
                error: None
            }
        ),
        "an update is answered once its def has a value: {answered:?}"
    );
    request_update(&mut peer, &address, &node, 102, "again").await;
    let applied = serve_until_received(&mut m, &mut peer).await;
    assert!(
        subscribes(&applied, "again"),
        "with one answered, the peer's next update is applied: {applied:?}"
    );
}

/// What `select` makes of the first message `peer` gets that it takes
async fn received<T>(peer: &mut NetworkActor, select: impl Fn(MeerkatMessage) -> Option<T>) -> T {
    loop {
        if let Some(selected) = select(next_message(peer).await) {
            return selected;
        }
    }
}

/// An update a node is still applying counts toward its peer's limit. While
/// the node waits for the update's remote participant to commit it serves
/// other requests, and the peer's next update is refused before it has any
/// effect
#[tokio::test]
async fn test_update_being_applied_counts_toward_the_peer_limit() {
    let (mut m, mut peer, address) = setup_gate_test_node().await;
    let node = Address::new(m.with(|m| m.local_reply_addr()));
    // A second service, which the locks of an update to `local` do not cover
    let spare = m.with(|m| parse_string("service spare { var z = 0; }", &mut m.interner).unwrap());
    let Stmt::Service { name, decls } = spare[0].clone() else {
        panic!("expected a service")
    };
    m.create_service(name, decls).await.unwrap();
    let [local, spare, held, late] = m.syms(["local", "spare", "held", "late"]);

    // The peer is one update short of the limit
    for id in 1..MAX_PENDING_UPDATES_PER_PEER as u64 {
        let def = format!("held{id}");
        request_update(&mut peer, &address, &node, id, &def).await;
        let applied = serve_until_received(&mut m, &mut peer).await;
        assert!(subscribes(&applied, &def), "{applied:?}");
    }

    // One more reads `remote.current` in an initializer, under the update's
    // transaction. That makes `peer` a participant: once the update is
    // installed the node asks it to commit, and serves other requests until
    // it answers. The peer uses that wait to ask for another update
    let decls = "var seed = remote.current; pub def held = remote.current;";
    let update = update_request(100, "local", decls, &address);
    send(&mut peer, &node, update).await;
    let participant = async {
        let (request_id, reply_to) = received(&mut peer, |msg| match msg {
            MeerkatMessage::LookupRequest {
                request_id,
                reply_to,
                ..
            } => Some((request_id, reply_to)),
            _ => None,
        })
        .await;
        let value = MeerkatMessage::LookupResponse {
            request_id,
            value: NetValue::Int { val: 20 },
            clock: Some(Vec::new()),
            sources: Some(vec![("remote".into(), "input".into())]),
        };
        send(&mut peer, &Address::new(reply_to), value).await;
        let (request_id, reply_to) = received(&mut peer, |msg| match msg {
            MeerkatMessage::Commit {
                request_id,
                reply_to,
                ..
            } => Some((request_id, reply_to)),
            _ => None,
        })
        .await;
        let another = update_request(101, "spare", "pub def late = remote.current;", &address);
        send(&mut peer, &node, another).await;
        // Applied, it subscribes its def; refused, it is answered
        let outcome = received(&mut peer, |msg| {
            let answered = matches!(
                msg,
                MeerkatMessage::UpdateServiceResponse {
                    request_id: 101,
                    ..
                }
            );
            (answered || subscribes(&msg, "late")).then_some(msg)
        })
        .await;
        let committed = MeerkatMessage::CommitResponse {
            request_id,
            success: true,
            error: None,
        };
        send(&mut peer, &Address::new(reply_to), committed).await;
        outcome
    };
    // The update installs its defs before it commits its participant, so
    // serve until its transaction ends
    let serve = m.wait_until(|m| m.services[&local].defs.contains_key(&held) && m.txns.is_empty());
    let exchange = async { tokio::join!(participant, serve) };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .expect("the exchange must finish");

    assert!(
        refuses(&outcome, 101),
        "with the update being applied, the peer is at the limit: {outcome:?}"
    );
    m.with(|m| assert!(!m.services[&spare].defs.contains_key(&late)));
}

#[tokio::test]
async fn test_update_propagates_unchanged_value_with_new_clock() {
    let (mut node, mut peer, address) = setup_gate_test_node().await;
    subscribe(&mut node, &address);
    assert_update(&mut peer, 2, &[]).await;
    let [local, result, downstream, y] = node.syms(["local", "result", "downstream", "y"]);
    node.execute_action(local, &[set_int(y, 1)]).await.unwrap();
    let clock = HashMap::from([((local, y), 1)]);
    node.with(|m| {
        let vars = &m.services[&local].vars;
        assert_eq!(vars[&y].vector_clock, clock);
        assert!(vars[&result].vector_clock.is_empty());
    });
    let before = send_marker(&mut node, &address);

    update_service_code(&mut node, "update local { pub def result = y + 1; }")
        .await
        .unwrap();

    let after = send_marker(&mut node, &address);
    assert_eq!(
        after - before,
        2,
        "clock-only change must publish one result Update"
    );
    node.with(|m| {
        let vars = &m.services[&local].vars;
        assert_eq!(vars[&result].value, Value::Int { val: 2 });
        assert_eq!(vars[&result].vector_clock, clock);
        assert_eq!(vars[&downstream].value, Value::Int { val: 4 });
        assert_eq!(vars[&downstream].vector_clock, clock);
    });
    assert_update(&mut peer, 2, &[("local", "y", 1)]).await;
}

#[tokio::test]
async fn test_update_unchanged_result_still_initializes_subscription() {
    let (mut node, mut peer, address) = setup_gate_test_node().await;
    let [local, result] = node.syms(["local", "result"]);

    update_service_code(&mut node, "update local { pub def result = x + 1; }")
        .await
        .unwrap();

    node.with(|m| {
        let vars = &m.services[&local].vars;
        assert_eq!(vars[&result].value, Value::Int { val: 2 });
        assert!(vars[&result].vector_clock.is_empty());
    });
    let before = send_marker(&mut node, &address);
    subscribe(&mut node, &address);
    let after = send_marker(&mut node, &address);
    assert_eq!(
        after - before,
        2,
        "new subscriber must receive the unchanged current pair"
    );
    assert_update(&mut peer, 2, &[]).await;
}
