//! Bounds apply to completed local receipts, not just incoming messages.
use super::*;
use crate::runtime::limits::{MAX_NET_CLOCK_COUNTER, MAX_NET_CLOCK_ENTRIES};
use crate::runtime::testing::{parse_resolved, TestNode};

fn fill_history(versions: &mut CodeVersions) {
    for i in versions.history.len()..MAX_NET_CLOCK_ENTRIES {
        versions.history.insert(format!("extra/{i}"), 1);
    }
    codec::validate_code_versions(versions).unwrap();
}

#[tokio::test]
async fn initialization_rejects_oversized_completed_receipts_and_rolls_back() {
    for declaration in ["var", "pub def"] {
        let mut node = TestNode::new("service a { pub def g = 2; }").await;
        let [a, g, b] = node.syms(["a", "g", "b"]);
        let ast = node.with(|m| {
            fill_history(
                m.services
                    .get_mut(&a)
                    .unwrap()
                    .code_versions
                    .get_mut(&g)
                    .unwrap(),
            );
            parse_resolved(m, &format!("service b {{ {declaration} f = a.g; }}")).unwrap()
        });
        let Stmt::Service { name, decls } = ast[0].clone() else {
            unreachable!()
        };
        let error = node.create_service(name, decls).await.unwrap_err();
        assert!(error.to_string().contains("maximum count"), "{error}");
        node.with(|m| {
            assert!(!m.services.contains_key(&b));
            assert!(m.txns.is_empty());
            assert_eq!(m.services[&a].vars[&g].value, Value::Int { val: 2 });
        });
    }
}

#[tokio::test]
async fn history_union_rejects_capacity_overflow_without_mutating_the_transaction() {
    let mut node = TestNode::new("service a { var x = 1; }").await;
    node.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        let mut history = CodeVersions::default();
        fill_history(&mut history);
        m.record_code_history(&tid, &history).unwrap();
        let incoming = CodeVersions::from([("other/g".into(), 1)]);
        codec::validate_code_versions(&incoming).unwrap();
        assert!(m.record_code_history(&tid, &incoming).is_err());
        assert_eq!(m.txn(&tid).code_history, history);
        m.leave_and_remove_txn(&tid, execution);
    });
}

#[tokio::test]
async fn buffered_read_keeps_causal_history_without_adding_reactive_dependencies() {
    let mut node = TestNode::new("service a { var x = 1; }").await;
    let [a, x] = node.syms(["a", "x"]);
    node.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        let observed = CodeVersions::from([("peer/g".into(), 2)]);
        m.record_code_history(&tid, &observed).unwrap();
        let key = m.begin_write(a, x, &tid).unwrap();
        m.assign(key, Value::Int { val: 9 }, &tid);
        let Read::Done(entry) = m.begin_read(x, a, Some(&tid)).unwrap() else {
            panic!("buffered read")
        };
        assert_eq!(entry.0, Value::Int { val: 9 });
        assert_eq!(entry.3.history["peer/g"], 2);
        assert!(!entry.3.reads.contains_key("peer/g"));
        codec::validate_code_versions(&entry.3).unwrap();
        m.release_all_locks(&tid);
        m.leave_and_remove_txn(&tid, execution);
    });
}

#[tokio::test]
async fn buffered_read_of_a_lock_placeholder_returns_an_error_without_poisoning_the_manager() {
    let mut node = TestNode::new("service a { var x = 1; }").await;
    let [a, x, missing] = node.syms(["a", "x", "missing"]);
    node.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        // Peer write-lock requests allow placeholders for structural updates.
        let groups = HashMap::from([(
            "a".to_string(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::new(),
                writes: HashSet::from(["missing".to_string()]),
            },
        )]);
        m.lock_locally(&tid, &groups).unwrap();
        assert!(m.services[&a].vars.contains_key(&missing));
        assert!(!m.services[&a].code_versions.contains_key(&missing));
        let key = m.begin_write(a, missing, &tid).unwrap();
        m.assign(key, Value::Int { val: 9 }, &tid);
        assert!(matches!(
            m.begin_read(missing, a, Some(&tid)),
            Err(Blocked::Error(EvalError::VarNotFound(_)))
        ));
        m.release_all_locks(&tid);
        m.leave_and_remove_txn(&tid, execution);
    });
    // A separate handle access still works after rejecting the bad read.
    node.with(|m| {
        assert!(m.txns.is_empty());
        let Read::Done(entry) = m.begin_read(x, a, None).unwrap() else {
            panic!("local read")
        };
        assert_eq!(entry.0, Value::Int { val: 1 });
    });
}

#[tokio::test]
async fn commit_preflights_all_writes_before_installing_or_entering_committing() {
    let mut node = TestNode::new("service a { var x = 1; var y = 2; }").await;
    let [a, x, y] = node.syms(["a", "x", "y"]);
    node.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        for member in [x, y] {
            let key = m.begin_write(a, member, &tid).unwrap();
            m.assign(key, Value::Int { val: 9 }, &tid);
        }
        // Individually valid history, whose union with either prior receipt is
        // too large. Test the final installation guard independently of reads.
        let mut history = CodeVersions::default();
        fill_history(&mut history);
        m.txn_mut(&tid).code_history = history;
        assert!(m.commit_stamp(&tid, None).is_err());
        assert!(m.begin_commit_txn(&tid).is_err());
        assert!(m.install_writes(&tid, &VClock::new()).is_err());
        m.leave_txn(&tid, execution);
        assert!(m.begin_participant_commit(&tid, &VClock::new()).is_err());
        assert!(matches!(m.txns[&tid].state, TxnState::Active));
        assert_eq!(m.txn(&tid).written.len(), 2);
        assert_eq!(m.services[&a].vars[&x].value, Value::Int { val: 1 });
        assert_eq!(m.services[&a].vars[&y].value, Value::Int { val: 2 });
        m.release_all_locks(&tid);
        m.txns.remove(&tid);
    });
}

#[tokio::test]
async fn memoisation_rejects_an_oversized_completed_receipt() {
    let mut node = TestNode::new("service a { pub def g = 2; pub def f = g; }").await;
    let [a, g, f] = node.syms(["a", "g", "f"]);
    node.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        let mut input = m.services[&a].vars[&g].entry();
        fill_history(&mut input.3);
        assert!(m
            .memoise(
                &tid,
                (a, f),
                Value::Int { val: 2 },
                &HashMap::from([((a, g), input)])
            )
            .is_err());
        assert!(m.txn(&tid).computed.is_empty());
        m.leave_and_remove_txn(&tid, execution);
    });
}

#[test]
fn queue_order_requires_both_clocks_to_advance_monotonically() {
    let mut interner = Interner::new();
    let [a, x] = [interner.insert("a"), interner.insert("x")];
    let entry = |data, code| {
        (
            Value::Int { val: 0 },
            Some(VClock::from([((a, x), data)])),
            None,
            CodeVersions::from([("a/g".into(), code)]),
        )
    };
    assert!(strictly_ahead(&entry(1, 2), &entry(1, 1)));
    assert!(strictly_ahead(&entry(2, 1), &entry(1, 1)));
    assert!(!strictly_ahead(&entry(2, 1), &entry(1, 2)));
    assert!(!strictly_ahead(&entry(1, 2), &entry(2, 1)));
}

#[tokio::test]
async fn replacement_rejects_exhausted_data_clock_without_discarding_the_service() {
    let mut node = TestNode::new("service a { var x = 1; pub def g = x + 1; }").await;
    let [a, x, g] = node.syms(["a", "x", "g"]);
    let (ast, versions) = node.with(|m| {
        m.services
            .get_mut(&a)
            .unwrap()
            .vars
            .get_mut(&x)
            .unwrap()
            .vector_clock
            .insert((a, x), MAX_NET_CLOCK_COUNTER);
        (
            parse_resolved(m, "service a { var x = 2; pub def g = x + 5; }").unwrap(),
            m.services[&a].code_versions.clone(),
        )
    });
    let Stmt::Service { name, decls } = ast[0].clone() else {
        unreachable!()
    };
    let error = node.create_service(name, decls).await.unwrap_err();
    assert!(
        error.to_string().contains("clock counter exceeds"),
        "{error}"
    );
    node.with(|m| {
        assert!(m.txns.is_empty());
        assert_eq!(m.services[&a].code_versions, versions);
        assert_eq!(
            m.services[&a].vars[&x].vector_clock[&(a, x)],
            MAX_NET_CLOCK_COUNTER
        );
        assert_eq!(m.services[&a].vars[&x].value, Value::Int { val: 1 });
        assert_eq!(m.services[&a].vars[&g].value, Value::Int { val: 2 });
        assert!(m.begin_read(g, a, None).is_ok());
    });
}
