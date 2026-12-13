//! A bounded queue for each delivered input of a def (#260).
use meerkat_lib::net::ast::NetValue;
use meerkat_lib::runtime::{
    ast::Value, limits::MAX_PENDING_PER_INPUT, manager::InputState, parser::parse_string,
    testing::TestNode, txn::VClock, Node, Symbol,
};
use std::collections::HashMap;

const LIMIT: u64 = MAX_PENDING_PER_INPUT as u64;

struct Diamond {
    node: TestNode,
    src: Symbol,
    sink: Symbol,
    z: Symbol,
    x: Symbol,
}

impl Diamond {
    async fn new() -> Self {
        let mut node = Node::new();
        node.unified_ast = parse_string(
            "service src { var x = 0; var y = 0;
                pub def a = 10 + x + y; pub def b = 20 + x + y; }
             service sink { pub def z = src.a + src.b; }",
            &mut node.interner,
        )
        .unwrap();
        node.static_checks().unwrap();
        let ast = node.unified_ast.clone();
        let runtime = node
            .on_runtime_startup(true, None, HashMap::new(), &ast)
            .await
            .unwrap();
        let mut node = TestNode::from_runtime(runtime);
        let [src, sink, z, x] = node.syms(["src", "sink", "z", "x"]);
        Self {
            node,
            src,
            sink,
            z,
            x,
        }
    }

    fn push(&mut self, arm: &str, x: u64) {
        self.push_at(arm, x, 0);
    }

    fn push_at(&mut self, arm: &str, x: u64, y: u64) {
        let value = if arm == "a" { 10 } else { 20 };
        let [arm, y_dim] = self.node.syms([arm, "y"]);
        let clock = VClock::from([((self.src, self.x), x), ((self.src, y_dim), y)]);
        let (src, sink, z) = (self.src, self.sink, self.z);
        self.node.with(|m| {
            m.handle_update(
                m.services[&sink].id.clone(),
                z,
                (src, arm),
                NetValue::Int {
                    val: value + (x + y) as i32,
                },
                clock.clone(),
                Some(clock.keys().copied().collect()),
            )
        });
    }

    fn edge(&mut self, arm: &str) -> InputState {
        let arm = self.node.sym(arm);
        let (src, sink, z) = (self.src, self.sink, self.z);
        self.node
            .with(|m| m.services[&sink].dep_cache[&z][&(src, arm)].clone())
    }

    async fn published(&mut self, version: u64) {
        let (sink, z) = (self.sink, self.z);
        let (value, clock, _) = self
            .node
            .run(|mut h| async move { h.lookup_with_clock(z, sink, None).await })
            .await
            .unwrap();
        assert_eq!(
            value,
            Value::Int {
                val: 30 + 2 * version as i32
            }
        );
        assert_eq!(clock.unwrap()[&(self.src, self.x)], version);
    }
}

#[tokio::test]
async fn overflow_keeps_the_last_result_and_resumes_from_an_older_buffered_pair() {
    let mut d = Diamond::new().await;
    d.push("a", 1);
    d.push("b", 1);
    d.published(1).await;

    for x in 2..=3 * LIMIT {
        d.push("a", x);
        assert!(d.edge("a").pending.len() <= MAX_PENDING_PER_INPUT);
    }
    assert_eq!(d.edge("a").pending.len(), MAX_PENDING_PER_INPUT);
    // Neither an evicted delivery arriving late nor a repeat displaces a newer pair.
    d.push("a", 2);
    d.push("a", 3 * LIMIT - 1);
    d.push("b", 2 * LIMIT);
    d.published(1).await;

    // The oldest surviving pair can still match while the fast arm keeps moving.
    d.push("b", 2 * LIMIT + 1);
    d.published(2 * LIMIT + 1).await;
    for x in 3 * LIMIT + 1..=3 * LIMIT + 12 {
        d.push("a", x);
        d.push("b", x - 5);
        d.published(x - 5).await;
    }
    d.push("b", 3 * LIMIT + 12);
    d.published(3 * LIMIT + 12).await;
    assert!(d.edge("a").pending.is_empty());
    assert!(d.edge("b").pending.is_empty());
}

#[tokio::test]
async fn a_late_delivery_can_match_before_eviction_from_a_full_input() {
    let mut d = Diamond::new().await;
    d.push("b", 1);
    for x in 2..=LIMIT + 1 {
        d.push("a", x);
    }
    assert_eq!(d.edge("a").pending.len(), MAX_PENDING_PER_INPUT);
    assert_eq!(d.edge("b").pending.len(), 1);
    d.push("a", 1);
    d.published(1).await;
    assert_eq!(d.edge("a").pending.len(), MAX_PENDING_PER_INPUT);
    d.push("b", 2);
    d.published(2).await;
}

#[tokio::test]
async fn a_repeat_is_recognized_even_after_clocks_cross() {
    let mut d = Diamond::new().await;
    d.push_at("a", 1, 0);
    d.push_at("a", 0, 1);
    d.push_at("a", 1, 0);
    assert_eq!(d.edge("a").pending.len(), 2);
}
