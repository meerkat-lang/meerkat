use meerkat_lib::runtime::{parser::parse_string, testing::TestNode, update, Node};

pub fn check_program(input: &str) -> Result<(), String> {
    let mut node = Node::new();
    let prog =
        parse_string(input, &mut node.interner).map_err(|e| format!("Parse error: {}", e))?;
    node.run_static_checks(&prog).map_err(|e| e.to_string())
}

pub async fn check_update(initial: &str, update: &str) -> Result<(), String> {
    let mut node = TestNode::start(initial, None).await?;
    let update_ast = node
        .with(|m| parse_string(update, &mut m.interner))
        .map_err(|e| format!("Parse error: {}", e))?;
    let mut txn = update::Transaction::new(update_ast);
    node.poll_update(&mut txn).await.map_err(|e| e.to_string())
}
