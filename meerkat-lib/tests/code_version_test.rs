//! Code-only replacements must not be undone by reordered propagation.
use meerkat_lib::net::{codec, Address};
use meerkat_lib::runtime::ast::Value;
use meerkat_lib::runtime::{parser::parse_string, testing::TestNode, update::Transaction};

#[tokio::test]
async fn delayed_old_code_value_cannot_undo_a_code_only_update() {
    let source = "service a { var x = 1; pub def g = x + 1; }
                  service b { pub def f = a.g * 10; }";
    let mut owner = TestNode::new(source).await;
    let mut consumer = TestNode::new(source).await;
    let [a, g] = owner.syms(["a", "g"]);
    let old = owner.with(|m| {
        let entry = m.services[&a].vars[&g].entry();
        (
            codec::encode_value(&entry.0, &m.interner).unwrap(),
            codec::encode_clock(entry.1.as_ref().unwrap(), &m.interner),
            codec::encode_sources(entry.2.as_ref().unwrap(), &m.interner),
            entry.3,
        )
    });
    let ast =
        owner.with(|m| parse_string("update a { pub def g = x + 2; }", &mut m.interner).unwrap());
    owner.poll_update(Transaction::new(ast)).await.unwrap();
    let new = owner.with(|m| {
        let entry = m.services[&a].vars[&g].entry();
        (
            codec::encode_value(&entry.0, &m.interner).unwrap(),
            codec::encode_clock(entry.1.as_ref().unwrap(), &m.interner),
            codec::encode_sources(entry.2.as_ref().unwrap(), &m.interner),
            entry.3,
        )
    });
    assert_eq!(
        serde_json::to_value(&old.1).unwrap(),
        serde_json::to_value(&new.1).unwrap()
    );
    let [a, b, g, f] = consumer.syms(["a", "b", "g", "f"]);
    consumer.with(|m| {
        m.services.remove(&a);
        m.remote_services
            .insert(a, Address::new("/ip4/127.0.0.1/tcp/1"));
        for (payload, expected) in [(new, 30), (old, 30)] {
            let clock = codec::clock_entry_to_vclock(payload.1, &mut m.interner).unwrap();
            let sources = codec::decode_sources(payload.2, &mut m.interner).unwrap();
            m.handle_update(
                m.services[&b].id.clone(),
                f,
                (a, g),
                payload.0,
                clock,
                Some(sources),
                payload.3,
            );
            assert_eq!(m.services[&b].vars[&f].value, Value::Int { val: expected });
        }
    });
}

// Each delivery is encoded with its owner's symbols, then decoded at the
// consumer. Direct injection controls the exact delivery order without sleeps.
#[derive(Clone)]
struct Delivery {
    value: meerkat_lib::net::ast::NetValue,
    clock: Vec<meerkat_lib::net::ClockEntry>,
    sources: Vec<(String, String)>,
    versions: meerkat_lib::runtime::txn::CodeVersions,
}
fn snapshot(node: &mut TestNode, member: &str) -> Delivery {
    snapshot_from(node, "a", member)
}
fn snapshot_from(node: &mut TestNode, service: &str, member: &str) -> Delivery {
    let [a, member] = node.syms([service, member]);
    node.with(|m| {
        let entry = m.services[&a].vars[&member].entry();
        Delivery {
            value: codec::encode_value(&entry.0, &m.interner).unwrap(),
            clock: codec::encode_clock(entry.1.as_ref().unwrap(), &m.interner),
            sources: codec::encode_sources(entry.2.as_ref().unwrap(), &m.interner),
            versions: entry.3,
        }
    })
}
fn deliver(node: &mut TestNode, member: &str, delivery: &Delivery, expected: i32) {
    deliver_to(node, ("b", "f"), ("a", member), delivery, expected);
}
fn deliver_to(
    node: &mut TestNode,
    target: (&str, &str),
    input: (&str, &str),
    delivery: &Delivery,
    expected: i32,
) {
    let [a, b, member, f] = node.syms([input.0, target.0, input.1, target.1]);
    node.with(|m| {
        let clock = codec::clock_entry_to_vclock(delivery.clock.clone(), &mut m.interner).unwrap();
        let sources = codec::decode_sources(delivery.sources.clone(), &mut m.interner).unwrap();
        // Exercise the actual JSON representation of version metadata too.
        let versions =
            serde_json::from_slice(&serde_json::to_vec(&delivery.versions).unwrap()).unwrap();
        m.handle_update(
            m.services[&b].id.clone(),
            f,
            (a, member),
            delivery.value.clone(),
            clock,
            Some(sources),
            versions,
        );
        assert_eq!(m.services[&b].vars[&f].value, Value::Int { val: expected });
    });
}
async fn pair(source: &str, inputs: &[&str], initial: i32) -> (TestNode, TestNode) {
    let mut owner = TestNode::new(source).await;
    let mut consumer = TestNode::new(source).await;
    let a = consumer.sym("a");
    consumer.with(|m| {
        m.services.remove(&a);
        m.remote_services
            .insert(a, Address::new("/ip4/127.0.0.1/tcp/1"));
    });
    for member in inputs {
        let delivery = snapshot(&mut owner, member);
        deliver(&mut consumer, member, &delivery, initial);
    }
    (owner, consumer)
}
async fn patch(node: &mut TestNode, code: &str) {
    let ast = node.with(|m| parse_string(code, &mut m.interner).unwrap());
    node.poll_update(Transaction::new(ast)).await.unwrap();
}

#[tokio::test]
async fn retained_old_arm_waits_for_the_same_code_version_in_both_delivery_orders() {
    for order in [["g", "h"], ["h", "g"]] {
        let (mut owner, mut consumer) = pair(
            "service a { var x = 1; pub def g = x + 1; pub def h = g * 2; }
             service b { pub def f = a.g + a.h; }",
            &["g", "h"],
            6,
        )
        .await;
        let old_g = snapshot(&mut owner, "g");
        let old_h = snapshot(&mut owner, "h");
        patch(&mut owner, "update a { pub def g = x + 2; }").await;
        let first = snapshot(&mut owner, order[0]);
        let second = snapshot(&mut owner, order[1]);
        deliver(&mut consumer, order[0], &first, 6);
        deliver(&mut consumer, order[1], &second, 9);
        deliver(&mut consumer, "g", &old_g, 9);
        deliver(&mut consumer, "h", &old_h, 9);
    }
}

#[tokio::test]
async fn unchanged_producer_can_combine_with_a_new_code_version() {
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; pub def h = x + 10; }
         service b { pub def f = a.g + a.h; }",
        &["g", "h"],
        13,
    )
    .await;
    patch(&mut owner, "update a { pub def g = x + 2; }").await;
    let new = snapshot(&mut owner, "g");
    deliver(&mut consumer, "g", &new, 14);
}

#[tokio::test]
async fn a_patch_is_observed_whole_but_its_unchanged_sibling_can_survive_a_later_patch() {
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; pub def h = x + 2; }
         service b { pub def f = a.g + a.h; }",
        &["g", "h"],
        5,
    )
    .await;
    patch(
        &mut owner,
        "update a { pub def g = x + 2; pub def h = x + 3; }",
    )
    .await;
    let new_g = snapshot(&mut owner, "g");
    let new_h = snapshot(&mut owner, "h");
    deliver(&mut consumer, "g", &new_g, 5);
    deliver(&mut consumer, "h", &new_h, 7);
    patch(&mut owner, "update a { pub def h = x + 4; }").await;
    let later_h = snapshot(&mut owner, "h");
    deliver(&mut consumer, "h", &later_h, 8);
}

#[tokio::test]
async fn a_later_patch_retains_the_history_of_the_patch_it_replaces() {
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; pub def h = x + 2; }
         service b { pub def f = a.g + a.h; }",
        &["g", "h"],
        5,
    )
    .await;
    patch(
        &mut owner,
        "update a { pub def g = x + 2; pub def h = x + 3; }",
    )
    .await;
    let new_g = snapshot(&mut owner, "g");
    patch(&mut owner, "update a { pub def h = x + 4; }").await;
    let newest_h = snapshot(&mut owner, "h");
    // The first patch was never delivered. The second cannot make its g
    // half disappear from history just because only h was redeclared again.
    deliver(&mut consumer, "h", &newest_h, 5);
    deliver(&mut consumer, "g", &new_g, 8);
}

#[tokio::test]
async fn writes_keep_observed_code_history_within_and_between_client_transactions() {
    for separate_statements in [false, true] {
        let (mut owner, mut consumer) = pair(
            "service a { var x = 1; var saved = 0; pub def g = x + 1; pub def h = x + 2; }
             service b { pub def f = a.saved + a.h; }",
            &["saved", "h"],
            3,
        )
        .await;
        patch(
            &mut owner,
            "update a { pub def g = x + 2; pub def h = x + 3; }",
        )
        .await;
        let a = owner.sym("a");
        let stmts = owner.with(|m| {
            meerkat_lib::runtime::testing::parse_action(m, "a", &[], "let copy = g; saved = copy;")
                .unwrap()
        });
        if separate_statements {
            owner.execute_test_block(a, &stmts).await.unwrap();
        } else {
            owner.execute_action(a, &stmts).await.unwrap();
        }
        let saved = snapshot(&mut owner, "saved");
        let h = snapshot(&mut owner, "h");
        deliver(&mut consumer, "saved", &saved, 3);
        deliver(&mut consumer, "h", &h, 7);
    }
}

#[tokio::test]
async fn delayed_function_and_def_to_var_deliveries_keep_the_new_declaration() {
    for (source, replacement, initial, final_value) in [
        (
            "service a { pub def g = fn(x: int) => x + 1; } service b { pub def f = a.g(10); }",
            "update a { pub def g = fn(x: int) => x + 2; }",
            11,
            12,
        ),
        (
            "service a { pub def g = 1; } service b { pub def f = a.g * 10; }",
            "update a { var g = 2; }",
            10,
            20,
        ),
    ] {
        let (mut owner, mut consumer) = pair(source, &["g"], initial).await;
        let old = snapshot(&mut owner, "g");
        patch(&mut owner, replacement).await;
        let new = snapshot(&mut owner, "g");
        deliver(&mut consumer, "g", &new, final_value);
        deliver(&mut consumer, "g", &old, final_value);
    }
}

// Establish canonical service identities before evaluating action closures,
// as the CLI does. TestNode::listening alone uses local-only service names.
async fn network_node(source: &str) -> (TestNode, Address) {
    use meerkat_lib::runtime::{Manager, Node};
    let (net, address) = meerkat_lib::runtime::testing::listening().await;
    let mut node = Node::new();
    node.unified_ast = parse_string(source, &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let ast = node.resolved_local_program();
    let mut manager = Manager::new(node.interner);
    manager.local = true;
    manager.network = Some(net);
    manager.set_local_address(address.0.clone());
    manager.install_unified_ast(node.unified_ast);
    let mut node = TestNode::from_manager(manager);
    node.run(|mut handle| async move {
        for stmt in ast {
            handle.run_declaration(&stmt).await.unwrap();
        }
    })
    .await;
    (node, address)
}

#[tokio::test]
async fn transaction_code_history_survives_real_lookup_action_and_commit_messages() {
    let owner_source = "service a { var x = 1; var saved = 0; pub def g = x + 1; pub def copy = action { saved = g; }; }";
    let (mut owner, address) = network_node(owner_source).await;
    patch(&mut owner, "update a { pub def g = x + 2; }").await;
    let (mut client, _) = network_node("service a { pub def g = 0; pub def copy = action {}; } service b { var saved = 0; var via_action = 0; pub def local = 5; }").await;
    client.import("a", &address);
    let [a, b, saved, via_action, local] = client.syms(["a", "b", "saved", "via_action", "local"]);
    client.with(|m| {
        m.services.remove(&a);
    });
    patch(&mut client, "update b { pub def local = 6; }").await;
    let owner_g = snapshot(&mut owner, "g").versions;
    let client_local = client.with(|m| m.services[&b].vars[&local].code_versions.clone());
    for (code, destination) in [
        ("saved = a.g;", saved),
        ("do a.copy; via_action = local;", via_action),
    ] {
        let stmts = client
            .with(|m| meerkat_lib::runtime::testing::parse_action(m, "b", &[], code).unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                result = client.execute_action(b, &stmts) => result.unwrap(),
                _ = owner.serve() => unreachable!(),
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out: {code}"));
        client.with(|m| {
            let receipt = &m.services[&b].vars[&destination].code_versions;
            for (name, version) in &owner_g.reads {
                assert_eq!(receipt.history.get(name), Some(version));
            }
        });
    }
    let owner_saved = snapshot(&mut owner, "saved");
    assert!(matches!(
        owner_saved.value,
        meerkat_lib::net::ast::NetValue::Int { val: 3 }
    ));
    for (name, version) in client_local.reads {
        assert_eq!(
            owner_saved.versions.history.get(&name),
            Some(&version),
            "Commit must carry the caller's history back to the participant"
        );
    }
}

#[tokio::test]
async fn old_code_already_queued_cannot_regress_a_later_adopted_version() {
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; pub def h = x + 10; }
         service b { pub def f = a.g + a.h; }",
        &["g", "h"],
        13,
    )
    .await;
    let a = owner.sym("a");
    let stmts =
        owner.with(|m| meerkat_lib::runtime::testing::parse_action(m, "a", &[], "x = 2;").unwrap());
    owner.execute_action(a, &stmts).await.unwrap();
    let old_g = snapshot(&mut owner, "g");
    let h = snapshot(&mut owner, "h");
    patch(&mut owner, "update a { pub def g = x + 2; }").await;
    let new_g = snapshot(&mut owner, "g");
    deliver(&mut consumer, "g", &new_g, 13);
    deliver(&mut consumer, "g", &old_g, 13);
    // Both g versions were queued while h's retained data clock was behind.
    deliver(&mut consumer, "h", &h, 16);
}

#[tokio::test]
async fn repairing_a_failed_definition_retains_its_installed_patch_history() {
    let (mut owner, mut consumer) = pair(
        "service a { var zero = 0; pub def g = 1; pub def h = 2; }
         service b { pub def f = a.g + a.h; }",
        &["g", "h"],
        3,
    )
    .await;
    patch(
        &mut owner,
        "update a { pub def g = 10 / zero; pub def h = 3; }",
    )
    .await;
    patch(&mut owner, "update a { pub def g = 10; }").await;
    let g = snapshot(&mut owner, "g");
    let h = snapshot(&mut owner, "h");
    deliver(&mut consumer, "g", &g, 3);
    deliver(&mut consumer, "h", &h, 13);
}

#[tokio::test]
async fn retained_history_does_not_preserve_dependencies_the_new_code_dropped() {
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; } service b { pub def f = a.g * 10; }",
        &["g"],
        20,
    )
    .await;
    patch(&mut owner, "update a { var x = 2; pub def g = 7; }").await;
    let g = snapshot(&mut owner, "g");
    deliver(&mut consumer, "g", &g, 70);
    let [b, f] = consumer.syms(["b", "f"]);
    consumer.with(|m| {
        let receipt = &m.services[&b].vars[&f].code_versions;
        assert_eq!(receipt.history.get("a/x"), Some(&1));
        assert!(
            !receipt.reads.contains_key("a/x"),
            "retained history must not resurrect a discarded dependency"
        );
        for (name, version) in &receipt.reads {
            assert_eq!(receipt.history.get(name), Some(version));
        }
    });
}

#[tokio::test]
async fn remote_history_at_counter_limit_does_not_exhaust_local_patch_versions() {
    use meerkat_lib::runtime::limits::MAX_NET_CLOCK_COUNTER;

    let source = "service a { pub def g = 1; }
                  service b { pub def f = a.g * 10; }
                  service c { pub def z = 0; }";
    let mut owner = TestNode::new(source).await;
    let mut consumer = TestNode::new(source).await;
    let mut remote = snapshot(&mut owner, "g");
    remote
        .versions
        .history
        .insert("a/other".into(), MAX_NET_CLOCK_COUNTER);
    // handle_update performs the same receipt validation as a network Update.
    deliver(&mut consumer, "g", &remote, 10);
    let [b, f, c, z] = consumer.syms(["b", "f", "c", "z"]);
    consumer.with(|m| {
        assert_eq!(
            m.services[&b].vars[&f].code_versions.history.get("a/other"),
            Some(&MAX_NET_CLOCK_COUNTER),
            "the boundary must accept and retain this in-bounds remote history"
        );
    });

    // Replacing f carries the received history into its installed declaration.
    patch(&mut consumer, "update b { pub def f = 11; }").await;
    // This used to fail with 'clock counter exceeds', even in another service.
    patch(&mut consumer, "update c { pub def z = 1; }").await;
    patch(&mut consumer, "update b { pub def f = 12; }").await;
    consumer.with(|m| {
        let f_versions = &m.services[&b].code_versions[&f];
        assert_eq!(f_versions.reads.get("b/f"), Some(&3));
        assert_eq!(
            f_versions.history.get("a/other"),
            Some(&MAX_NET_CLOCK_COUNTER)
        );
        assert_eq!(m.services[&c].code_versions[&z].reads.get("c/z"), Some(&2));
        assert_eq!(m.services[&b].vars[&f].value, Value::Int { val: 12 });
        assert_eq!(m.services[&c].vars[&z].value, Value::Int { val: 1 });
    });
}

#[tokio::test]
async fn reordered_code_only_batches_select_the_older_complete_patch_first() {
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; pub def h = x + 2; }
         service b { pub def f = a.g + a.h; }",
        &["g", "h"],
        5,
    )
    .await;
    patch(
        &mut owner,
        "update a { pub def g = x + 2; pub def h = x + 3; }",
    )
    .await;
    let g1 = snapshot(&mut owner, "g");
    let h1 = snapshot(&mut owner, "h");
    patch(
        &mut owner,
        "update a { pub def g = x + 3; pub def h = x + 4; }",
    )
    .await;
    let g2 = snapshot(&mut owner, "g");
    let h2 = snapshot(&mut owner, "h");
    deliver(&mut consumer, "g", &g2, 5);
    deliver(&mut consumer, "g", &g1, 5);
    deliver(&mut consumer, "h", &h1, 7);
    deliver(&mut consumer, "h", &h2, 9);
    let [b, f] = consumer.syms(["b", "f"]);
    consumer.with(|m| {
        assert!(m.services[&b].dep_cache[&f]
            .values()
            .all(|s| s.pending.is_empty()))
    });
}

#[tokio::test]
async fn service_replacement_preserves_generations_and_notifies_dependents() {
    use meerkat_lib::runtime::{ast::Stmt, testing::parse_resolved};
    let mut node = TestNode::new(
        "service a { var x = 1; pub def g = x + 1; }
         service b { pub def f = a.g * 10; }",
    )
    .await;
    patch(&mut node, "update a { pub def g = x + 2; }").await;
    let before = snapshot(&mut node, "g").versions;
    let ast =
        node.with(|m| parse_resolved(m, "service a { var x = 1; pub def g = x + 5; }").unwrap());
    let Stmt::Service { name, decls } = ast[0].clone() else {
        unreachable!()
    };
    node.create_service(name, decls).await.unwrap();
    let after = snapshot(&mut node, "g").versions;
    for (name, generation) in before.reads {
        assert!(after.reads[&name] > generation);
    }
    let [b, f] = node.syms(["b", "f"]);
    node.with(|m| assert_eq!(m.services[&b].vars[&f].value, Value::Int { val: 60 }));
    patch(&mut node, "update a { pub def g = x + 6; }").await;
    node.with(|m| assert_eq!(m.services[&b].vars[&f].value, Value::Int { val: 70 }));
}

#[tokio::test]
async fn oversized_recomputation_receipt_does_not_replace_the_valid_cached_value() {
    use meerkat_lib::runtime::limits::MAX_NET_CLOCK_ENTRIES;
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; }
         service b { pub def f = a.g * 10; }",
        &["g"],
        20,
    )
    .await;
    patch(&mut owner, "update a { pub def g = x + 2; }").await;
    let valid = snapshot(&mut owner, "g");
    let mut oversized = valid.clone();
    for i in oversized.versions.history.len()..MAX_NET_CLOCK_ENTRIES {
        oversized.versions.history.insert(format!("extra/{i}"), 1);
    }
    assert_eq!(oversized.versions.history.len(), MAX_NET_CLOCK_ENTRIES);
    deliver(&mut consumer, "g", &oversized, 20);
    let [b, f] = consumer.syms(["b", "f"]);
    consumer.with(|m| {
        assert!(m.services[&b].vars[&f].code_versions.history.len() <= MAX_NET_CLOCK_ENTRIES)
    });
    // The rejected candidate is consumed without advancing retained history.
    // Its synthetic excess history is absent from `valid`; rejection cannot
    // poison that later representable candidate. An honest producer retaining
    // the excess history would still overflow the consumer's receipt capacity.
    deliver(&mut consumer, "g", &oversized, 20);
    deliver(&mut consumer, "g", &valid, 30);
}

#[tokio::test]
async fn replacement_after_data_writes_reaches_remote_consumers_without_another_write() {
    use meerkat_lib::runtime::{
        ast::Stmt,
        testing::{parse_action, parse_resolved},
    };
    let (mut owner, mut consumer) = pair(
        "service a { var x = 1; pub def g = x + 1; }
         service b { pub def f = a.g * 10; }",
        &["g"],
        20,
    )
    .await;
    let a = owner.sym("a");
    let action = owner.with(|m| parse_action(m, "a", &[], "x = 2;").unwrap());
    owner.execute_action(a, &action).await.unwrap();
    let old = snapshot(&mut owner, "g");
    deliver(&mut consumer, "g", &old, 30);
    let ast =
        owner.with(|m| parse_resolved(m, "service a { var x = 1; pub def g = x + 5; }").unwrap());
    let Stmt::Service { name, decls } = ast[0].clone() else {
        unreachable!()
    };
    owner.create_service(name, decls).await.unwrap();
    let replacement = snapshot(&mut owner, "g");
    deliver(&mut consumer, "g", &replacement, 60);
    deliver(&mut consumer, "g", &old, 60);
}

#[tokio::test]
async fn failed_recomputation_history_survives_removing_its_input() {
    let source = "service a { pub def g = 1; pub def h = 10; }
                  service b { pub def f = 10 / (a.g - 2); }
                  service c { pub def result = b.f + a.h; }";
    let mut owner = TestNode::new(source).await;
    let mut middle = TestNode::new(source).await;
    let mut consumer = TestNode::new(source).await;
    let [a, b] = consumer.syms(["a", "b"]);
    consumer.with(|m| {
        for service in [a, b] {
            m.services.remove(&service);
            m.remote_services
                .insert(service, Address::new("/ip4/127.0.0.1/tcp/1"));
        }
    });
    let old_f = snapshot_from(&mut middle, "b", "f");
    deliver_to(&mut consumer, ("c", "result"), ("b", "f"), &old_f, 0);
    deliver_to(
        &mut consumer,
        ("c", "result"),
        ("a", "h"),
        &snapshot(&mut owner, "h"),
        0,
    );
    patch(&mut owner, "update a { pub def g = 2; pub def h = 20; }").await;
    let g = snapshot(&mut owner, "g");
    deliver(&mut middle, "g", &g, -10);
    // The failed evaluation must not relabel the cached old value as new.
    assert_eq!(
        snapshot_from(&mut middle, "b", "f").versions,
        old_f.versions
    );
    patch(&mut middle, "update b { pub def f = 7; }").await;
    let repaired = snapshot_from(&mut middle, "b", "f");
    deliver_to(&mut consumer, ("c", "result"), ("b", "f"), &repaired, 0);
    assert_eq!(
        repaired.versions.history.get("a/h"),
        g.versions.history.get("a/h")
    );
    assert!(!repaired.versions.reads.contains_key("a/g"));
    deliver_to(
        &mut consumer,
        ("c", "result"),
        ("a", "h"),
        &snapshot(&mut owner, "h"),
        27,
    );
}
