//! A def's value only ever comes from its expression. The type checker
//! rejects an assignment to a def, and the runtime refuses one too, because a
//! write can arrive in code this node never checked, such as an action
//! another node sends it (#293).

use meerkat_lib::net::ServiceNetId;
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};
use meerkat_lib::runtime::testing::TestNode;
use meerkat_lib::runtime::Symbol;

const CODE: &str = "service s { var x = 1; def d = x + 1; }";

/// `name = val`
fn assign(name: Symbol, val: i32) -> ActionStmt {
    ActionStmt::Assign {
        name,
        expr: Expr::Literal {
            val: Value::Int { val },
        },
    }
}

/// An unchecked assignment to a def fails, and the def keeps its value
#[tokio::test]
async fn runtime_refuses_an_unchecked_write_to_a_def() {
    let mut node = TestNode::new(CODE).await;
    let [s, d] = node.syms(["s", "d"]);
    let error = node
        .execute_action(s, &[assign(d, 10)])
        .await
        .expect_err("a write to a def must fail");
    assert!(
        error.to_string().contains("cannot assign to def 'd'"),
        "{error}"
    );
    assert_eq!(node.stored_value(s, d), Value::Int { val: 2 });
}

/// An action another node sends, assigning to the owner's def, fails at the
/// owner. A write to a var in the same position still commits
#[tokio::test]
async fn runtime_refuses_a_remote_write_to_a_def() {
    let (mut owner, address) = TestNode::listening(CODE).await;
    let (mut client, _) = TestNode::listening("service c { var y = 0; }").await;
    let [s, x, d] = owner.syms(["s", "x", "d"]);
    let [c, client_x, client_d] = client.syms(["c", "x", "d"]);
    let remote_do = |stmt: ActionStmt| {
        ActionStmt::Do(Expr::Literal {
            val: Value::ActionClosure {
                stmts: vec![stmt],
                env: vec![],
                service_net_id: ServiceNetId(format!("{}/s", address.0)),
            },
        })
    };

    let write_def = [remote_do(assign(client_d, 10))];
    let result = tokio::select! {
        result = client.execute_action(c, &write_def) => result,
        _ = owner.serve() => unreachable!(),
    };
    let error = result.expect_err("a remote write to a def must fail");
    assert!(
        error.to_string().contains("cannot assign to def 'd'"),
        "{error}"
    );
    owner.wait_until(|m| m.txns.is_empty()).await;
    assert_eq!(
        owner.stored_value(s, d),
        Value::Int { val: 2 },
        "the refused write leaves the def's value alone"
    );

    let write_var = [remote_do(assign(client_x, 5))];
    let result = tokio::select! {
        result = client.execute_action(c, &write_var) => result,
        _ = owner.serve() => unreachable!(),
    };
    result.expect("a remote write to a var commits");
    owner.wait_until(|m| m.txns.is_empty()).await;
    assert_eq!(owner.stored_value(s, x), Value::Int { val: 5 });
    assert_eq!(owner.stored_value(s, d), Value::Int { val: 6 });
}
