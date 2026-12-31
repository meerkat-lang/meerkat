//! Real managers and real TCP dispatch, including recursive abort forwarding.
use super::*;
use crate::net::ast::NetValue;
use crate::net::network_layer::NetworkLayer;
use crate::net::{ClockEntry, NetworkCommand, NetworkReply};
use crate::runtime::driver::Runtime;
use crate::runtime::exec::ManagerHandle;
use crate::runtime::testing::{self, listening, parse_resolved, TestNode};
use crate::runtime::txn::VarLock;
use crate::runtime::{parser::parse_string, Node};
use futures::future::join_all;
use std::future::Future;

/// Start `operation` as a task of `node`'s own, returning the receiver of its
/// result. Unlike `TestNode::run`, this does not wait for it: it runs while
/// the node is served, as by `serving`
#[expect(
    clippy::async_yields_async,
    reason = "the task's receiver is the result, awaited while the node serves"
)]
async fn spawn<F, R>(
    node: &mut TestNode,
    operation: impl FnOnce(ManagerHandle) -> F + 'static,
) -> oneshot::Receiver<R>
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    node.run(|handle| async move {
        let (result, outcome) = oneshot::channel();
        tokio::task::spawn_local(async move {
            let _ = result.send(operation(handle).await);
        });
        outcome
    })
    .await
}

/// Await `until` while `node` serves
async fn serving<T>(node: &mut TestNode, until: impl Future<Output = T>) -> T {
    tokio::select! {
        output = until => output,
        () = node.serve() => unreachable!(),
    }
}

/// Serve `node` until `ready` holds, failing after 5s
async fn settle(node: &mut TestNode, ready: impl FnMut(&Manager) -> bool) {
    tokio::time::timeout(Duration::from_secs(5), node.wait_until(ready))
        .await
        .expect("the node did not settle");
}

/// Serve `nodes` together until none holds a transaction any longer, failing
/// after 5s: cleanup, such as forwarding an abort, runs in tasks of its own
/// that may outlast the operation that started it
async fn settle_txns(mut nodes: Vec<&mut TestNode>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !nodes
            .iter_mut()
            .all(|node| node.with(|m| m.txns.is_empty()))
        {
            tokio::select! {
                _ = join_all(nodes.iter_mut().map(|node| node.serve())) => unreachable!(),
                () = tokio::time::sleep(Duration::from_millis(1)) => {}
            }
        }
    })
    .await
    .expect("a transaction leaked");
}

/// Serve `node` until it has dispatched every event queued in its inbox so
/// far: a sentinel reply queued behind them reaches its registration
async fn drain(node: &mut TestNode) {
    let request_id = Manager::next_request_id();
    let (mailbox, _wait) = mpsc::unbounded_channel();
    node.with(|m| {
        let pending = Pending {
            tid: None,
            mailbox,
            msg_id: None,
        };
        m.pending_replies.insert(request_id, pending)
    });
    node.inbox()
        .send(reply_event(terminal(request_id)))
        .unwrap();
    settle(node, |m| !m.pending_replies.contains_key(&request_id)).await;
}

/// `r.<member>` as a scripted owner sends it: the value, and a clock at
/// `counter` on that member's dimension
fn wire_int(
    interner: &mut Interner,
    member: &str,
    val: i32,
    counter: u64,
) -> (NetValue, Vec<ClockEntry>) {
    let key = (interner.insert("r"), interner.insert(member));
    (
        codec::encode_value(&Value::Int { val }, interner).unwrap(),
        codec::encode_clock(&VClock::from([(key, counter)]), interner),
    )
}

/// The `Update` a scripted owner of `r` sends `listener` for a newer `r.s`
fn delivery(
    interner: &mut Interner,
    listener: (&str, &str),
    val: i32,
    counter: u64,
) -> NetworkEvent {
    let (value, clock) = wire_int(interner, "s", val, counter);
    NetworkEvent::MessageReceived {
        peer: "owner".into(),
        msg: MeerkatMessage::Update {
            code_versions: Default::default(),
            listener_service: listener.0.into(),
            listener_def: listener.1.into(),
            source_service: "r".into(),
            member: "s".into(),
            value,
            clock,
            sources: Some(vec![("r".into(), "s".into())]),
        },
    }
}

/// A runtime running `source`, listening, not yet driven
async fn runtime_with(source: &str) -> (Runtime, Address) {
    let (net, addr) = listening().await;
    let mut node = Node::new();
    node.unified_ast = parse_string(source, &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let ast = node.resolved_local_program();
    let runtime = node
        .on_runtime_startup(true, Some(net), HashMap::new(), &ast)
        .await
        .unwrap();
    (runtime, addr)
}

/// A node running service `name`, with vars `x` and `y`, listening
async fn test_node(name: &str) -> (TestNode, Address) {
    TestNode::listening(&format!("service {name} {{ var x = 0; var y = 0; }}")).await
}

/// Whether an execution of `tid` is running on `m`
fn executing(m: &Manager, tid: &TxnId) -> bool {
    m.txns
        .get(tid)
        .is_some_and(|entry| entry.active_execs() > 0)
}

/// `x = n`, for `x` the symbol `x`
fn assign(x: Symbol, n: i32) -> ActionStmt {
    ActionStmt::Assign {
        name: x,
        expr: Expr::Literal {
            val: Value::Int { val: n },
        },
    }
}

const PEERS: [&str; 4] = ["a", "b", "c", "d"];

struct Cluster {
    origin: TestNode,
    peers: Vec<TestNode>,
    addresses: Vec<Address>,
}

impl Cluster {
    async fn new() -> Self {
        let (origin, _) = test_node("s").await;
        let mut peers = Vec::new();
        let mut addresses = Vec::new();
        for name in PEERS {
            let (peer, addr) = test_node(name).await;
            peers.push(peer);
            addresses.push(addr);
        }
        // Alias a,b,c,d to the one local service on the corresponding node.
        for (own, peer) in peers.iter_mut().enumerate() {
            for (alias, addr) in PEERS.into_iter().zip(&addresses) {
                if alias != PEERS[own] {
                    peer.import(alias, addr);
                }
            }
        }
        Self {
            origin,
            peers,
            addresses,
        }
    }

    fn call(&self, index: usize, stmts: Vec<ActionStmt>) -> ActionStmt {
        remote_do(&self.addresses[index], PEERS[index], stmts)
    }

    fn write(&mut self, n: i32) -> ActionStmt {
        assign(self.origin.sym("x"), n)
    }

    fn read_a(&mut self) -> ActionStmt {
        let [service, member] = self.origin.syms(["a", "y"]);
        ActionStmt::Expr(Expr::ServiceAccess { service, member })
    }

    async fn run(&mut self, stmts: &[ActionStmt]) -> Result<(), EvalError> {
        let s = self.origin.sym("s");
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(5), self.origin.execute_action(s, stmts)) => result.expect("whole operation exceeded 5s (reply timeout is 15s)"),
            _ = join_all(self.peers.iter_mut().map(TestNode::serve)) => unreachable!(),
        }
    }

    /// Every node settles with no transaction or lock left, and with `x`
    /// committed as `10` on the peers at `written`, and nothing else written
    async fn assert_committed(&mut self, written: &[usize]) {
        settle_txns(
            std::iter::once(&mut self.origin)
                .chain(&mut self.peers)
                .collect(),
        )
        .await;
        let nodes = std::iter::once((None, &mut self.origin))
            .chain(self.peers.iter_mut().enumerate().map(|(i, p)| (Some(i), p)));
        for (index, node) in nodes {
            node.with(|m| {
                let s = *m.services.keys().next().unwrap();
                let x = m.interner.insert("x");
                for (member, value) in &m.services[&s].vars {
                    assert!(matches!(value.lock, VarLock::Unlocked), "lock leaked");
                    let wrote = *member == x && index.is_some_and(|i| written.contains(&i));
                    let expected = if wrote { 10 } else { 0 };
                    assert_eq!(value.value, Value::Int { val: expected }, "{index:?}");
                }
            });
        }
    }

    async fn assert_clean(&mut self) {
        settle_txns(
            std::iter::once(&mut self.origin)
                .chain(&mut self.peers)
                .collect(),
        )
        .await;
        for node in std::iter::once(&mut self.origin).chain(&mut self.peers) {
            let (s, x) = node.with(|m| {
                assert!(m.txns.is_empty(), "pending transaction leaked");
                let s = *m.services.keys().next().unwrap();
                for value in m.services[&s].vars.values() {
                    assert!(
                        matches!(value.lock, VarLock::Unlocked),
                        "lock leaked: {:?}",
                        value.lock
                    );
                    assert_eq!(
                        value.value,
                        Value::Int { val: 0 },
                        "failed transaction published a write"
                    );
                }
                (s, m.interner.insert("x"))
            });
            node.execute_action(s, &[assign(x, 7)]).await.unwrap();
        }
    }
}

/// Read-backs along cycles of participants are served and commit: `a` calls
/// `b`, which calls back into `a` while `a` waits for it, directly, through
/// `c`, after an earlier read of `a`, or with `d` joining on two paths. The
/// commit's cycles are broken by Option A (#302)
#[tokio::test]
async fn real_network_readback_cycles() {
    // All statements are encoded at the origin and decoded by each actual node.
    for shape in ["direct", "action", "long", "earlier", "forwarded"] {
        let mut c = Cluster::new().await;
        let write = c.write(10);
        let read = c.read_a();
        let back = if shape == "action" {
            c.call(0, vec![write.clone()])
        } else {
            read.clone()
        };
        let mut body = vec![write.clone()];
        if shape == "forwarded" {
            body.push(c.call(3, vec![write.clone()]));
        }
        body.push(if matches!(shape, "long" | "earlier") {
            c.call(2, vec![back])
        } else {
            back
        });
        let call = c.call(0, vec![write.clone(), c.call(1, body)]);
        let mut stmts = vec![];
        if shape == "forwarded" {
            stmts.push(c.call(3, vec![read.clone()]));
        }
        if shape == "earlier" {
            stmts.push(c.call(1, vec![read]));
        }
        stmts.push(call);
        c.run(&stmts)
            .await
            .unwrap_or_else(|e| panic!("{shape}: {e}"));
        let written: &[usize] = if shape == "forwarded" {
            &[0, 1, 3]
        } else {
            &[0, 1]
        };
        c.assert_committed(written).await;
    }
}

/// A callback that fails inside a read-back leaves the outer execution's
/// transaction to it: the failure's own cause reaches the originator, rather
/// than an abort the failure caused, and every node cleans up
#[tokio::test]
async fn failed_read_back_keeps_its_cause_and_cleans_up() {
    let mut c = Cluster::new().await;
    let write = c.write(10);
    let fail = ActionStmt::Assert(
        Expr::Literal {
            val: Value::Bool { val: false },
        },
        "intentional failure".into(),
    );
    let back = c.call(0, vec![write.clone(), fail]);
    let stmts = vec![c.call(0, vec![write, c.call(1, vec![back])])];
    let error = c.run(&stmts).await.unwrap_err();
    assert!(
        error.to_string().contains("intentional failure"),
        "the callback's cause was lost: {error}"
    );
    c.assert_clean().await;
}

/// `a` calls `b`, which writes back into `a` with `x = x + 1`; `a` then
/// waits for a lock a younger transaction holds. When that holder aborts,
/// `a` resumes after the callback rather than running it again: the
/// callback's write survives, and its effect commits exactly once
#[tokio::test]
async fn read_back_write_survives_a_later_lock_wait() {
    let (mut a, a_address) = test_node("a").await;
    let (mut b, b_address) = test_node("b").await;
    let [a_svc, x, y] = a.syms(["a", "x", "y"]);
    let younger = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    a.execute_action_participant(a_svc, &[assign(y, 5)], &[], younger.clone())
        .await
        .unwrap();
    let increment = ActionStmt::Assign {
        name: x,
        expr: Expr::Binop {
            op: crate::ast::BinOp::Add,
            expr1: Box::new(Expr::Variable { name: x }),
            expr2: Box::new(Expr::Literal {
                val: Value::Int { val: 1 },
            }),
        },
    };
    let back = remote_do(&a_address, "a", vec![increment]);
    let stmts = vec![remote_do(&b_address, "b", vec![back]), assign(y, 1)];
    let run = a.run(move |mut h| async move {
        let mut other = h.fork();
        let release = async move {
            let waiting = |m: &Manager| m.txns.keys().any(|t| *t != younger && m.waits_for_lock(t));
            while !other.with(|m| waiting(m)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            other.abort_participant(&younger).await.unwrap();
        };
        tokio::join!(h.execute_action(a_svc, &stmts), release).0
    });
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = run => result,
            () = b.serve() => unreachable!(),
        }
    })
    .await
    .expect("the transaction did not finish");
    result.unwrap();
    settle_txns(vec![&mut a, &mut b]).await;
    assert_eq!(a.stored_value(a_svc, x), Value::Int { val: 1 });
    assert_eq!(a.stored_value(a_svc, y), Value::Int { val: 1 });
}

/// Run `stmts` on `origin` in one transaction while `peers` serve
async fn run_with<const N: usize>(
    origin: &mut TestNode,
    service: &str,
    stmts: &[ActionStmt],
    peers: [&mut TestNode; N],
) -> Result<(), EvalError> {
    let svc = origin.sym(service);
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(5), origin.execute_action(svc, stmts)) => result.expect("whole operation exceeded 5s (reply timeout is 15s)"),
        _ = join_all(peers.into_iter().map(TestNode::serve)) => unreachable!(),
    }
}

/// `do` an action with `stmts` on `service` at `address`
fn remote_do(address: &Address, service: &str, stmts: Vec<ActionStmt>) -> ActionStmt {
    ActionStmt::Do(Expr::Literal {
        val: Value::ActionClosure {
            stmts,
            env: vec![],
            service_net_id: ServiceNetId(format!("{}/{service}", address.0)),
        },
    })
}

/// A node whose services' code is `source`, except that `remote`, at
/// `address`, is imported: its declaration is in `source` only for the
/// static checks and initialization
async fn node_importing(source: &str, remote: &str, address: &Address) -> (TestNode, Address) {
    let (mut node, own) = TestNode::listening(source).await;
    let symbol = node.sym(remote);
    node.with(|m| m.services.remove(&symbol));
    node.import(remote, address);
    (node, own)
}

fn parse_action(node: &mut TestNode, service: &str, body: &str) -> Vec<ActionStmt> {
    parse_action_using(node, service, &[], body)
}

/// `parse_action`, for a part of an action whose earlier part binds `locals`
fn parse_action_using(
    node: &mut TestNode,
    service: &str,
    locals: &[&str],
    body: &str,
) -> Vec<ActionStmt> {
    node.with(|m| testing::parse_action(m, service, locals, body))
        .unwrap()
}

/// With compute-on-read, reading a peer's def over a member of the reader is
/// a read-back into the reader's suspended transaction: it is served, and
/// sees the reader's buffered write. The transaction then commits across the
/// cycle it made, and both nodes clean up
#[tokio::test]
async fn def_over_the_reader_is_served_as_a_read_back() {
    let (mut a, a_address) = TestNode::listening("service a { var x = 0; }").await;
    let (mut b, b_address) = node_importing(
        "service a { var x = 0; } service e { pub def d = a.x + 1; }",
        "a",
        &a_address,
    )
    .await;
    a.import("e", &b_address);
    let stmts = parse_action(&mut a, "a", "x = 5; assert(e.d == 6);");
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
    settle_txns(vec![&mut a, &mut b]).await;
    let [a_svc, x] = a.syms(["a", "x"]);
    a.with(|a| {
        assert_eq!(a.services[&a_svc].vars[&x].value, Value::Int { val: 5 });
        assert!(matches!(
            a.services[&a_svc].vars[&x].lock,
            VarLock::Unlocked
        ));
    });
    let write = parse_action(&mut a, "a", "x = 1;");
    run_with(&mut a, "a", &write, [&mut b]).await.unwrap();
}

/// A def a read-back memoises while a composed action runs is forgotten when
/// the action returns: the action may write what the def was computed from
/// after the read-back, as `b` writes `y` here after `a` computed `d = b.y`
#[tokio::test]
async fn read_back_memo_is_forgotten_when_the_action_returns() {
    let (mut b, b_address) = TestNode::listening("service b { var y = 0; }").await;
    let (mut a, a_address) = node_importing(
        "service b { var y = 0; } service a { pub def d = b.y; }",
        "b",
        &b_address,
    )
    .await;
    let back = remote_do(
        &a_address,
        "a",
        parse_action(&mut a, "a", "assert(d == 0);"),
    );
    let mut body = vec![back];
    body.extend(parse_action(&mut a, "b", "y = 1;"));
    let mut stmts = vec![remote_do(&b_address, "b", body)];
    stmts.extend(parse_action(&mut a, "a", "assert(d == 1);"));
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
}

/// Each read-back into a suspended execution forgets the defs an earlier
/// one memoised: between them, here, the caller wrote what `a.d` reads
#[tokio::test]
async fn repeated_read_back_sees_an_intervening_write() {
    let (mut b, b_address) = TestNode::listening("service b { var y = 0; }").await;
    let (mut a, a_address) = node_importing(
        "service b { var y = 0; } service a { pub def d = b.y; }",
        "b",
        &b_address,
    )
    .await;
    let first = remote_do(
        &a_address,
        "a",
        parse_action(&mut a, "a", "assert(d == 0);"),
    );
    let mut body = vec![first];
    body.extend(parse_action(&mut a, "b", "y = 1;"));
    body.push(remote_do(
        &a_address,
        "a",
        parse_action(&mut a, "a", "assert(d == 1);"),
    ));
    let stmts = vec![remote_do(&b_address, "b", body)];
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
}

/// A def cycle across nodes, which only a transaction's own write can make,
/// is reported as one rather than recursing: `a.x` calls `a.f`, which the
/// transaction set to read `b.y`, which `b` computes from `a.x`. The
/// read-back of `a.x` finds it being computed under the transaction
#[tokio::test]
async fn cross_node_def_cycle_is_reported() {
    let (mut a, a_address) =
        TestNode::listening("service a { var f = fn (n: int) => n; pub def x = f(0); }").await;
    let (mut b, b_address) = node_importing(
        "service a { var f = fn (n: int) => n; pub def x = f(0); } service b { pub def y = a.x; }",
        "a",
        &a_address,
    )
    .await;
    a.import("b", &b_address);
    let stmts = parse_action(&mut a, "a", "f = fn (n: int) => b.y; assert(x == 0);");
    let error = run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap_err();
    assert!(error.to_string().contains("Cyclic definition"), "{error}");
    settle_txns(vec![&mut a, &mut b]).await;
}

/// A remote def read under a transaction is computed by its owner from the
/// transaction's view, so it reflects a write a composed action made earlier
/// in the transaction, and the history of what it was computed from reaches
/// the reader's commit stamp
#[tokio::test]
async fn remote_def_reflects_the_transaction_and_carries_its_history() {
    let (mut a, _) = TestNode::listening("service a { var x = 0; }").await;
    let (mut b, b_address) =
        TestNode::listening("service e { var u = 0; pub def d = u + 1; }").await;
    let e = b.sym("e");
    let write = parse_action(&mut b, "e", "u = 4;");
    b.execute_action(e, &write).await.unwrap();
    a.import("e", &b_address);
    let [a_svc, x, e, u] = a.syms(["a", "x", "e", "u"]);

    let stmts = parse_action(&mut a, "a", "x = e.d + 1;");
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
    a.with(|a| {
        let state = &a.services[&a_svc].vars[&x];
        assert_eq!(state.value, Value::Int { val: 6 });
        assert_eq!(state.vector_clock.get(&(e, u)), Some(&1));
    });

    let mut stmts = vec![remote_do(
        &b_address,
        "e",
        parse_action_using(&mut a, "e", &["u"], "u = 9;"),
    )];
    stmts.extend(parse_action(&mut a, "a", "x = e.d;"));
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
    assert_eq!(a.stored_value(a_svc, x), Value::Int { val: 10 });
}

/// A remote def's owner pairs it with what its evaluation read, so the
/// reader's commit stamp leaves out an input of a branch not taken, as it
/// would for a local def (#304)
#[tokio::test]
async fn remote_def_brings_only_what_it_read_into_the_stamp() {
    let (mut b, b_address) = TestNode::listening(
        "service e { var flag = true; var x = 1; var y = 0; pub def d = if flag then x else y; }",
    )
    .await;
    let e = b.sym("e");
    for body in ["x = 3;", "y = 2;"] {
        let write = parse_action(&mut b, "e", body);
        b.execute_action(e, &write).await.unwrap();
    }
    let (mut a, _) = TestNode::listening("service a { var x = 0; }").await;
    a.import("e", &b_address);
    let stmts = parse_action(&mut a, "a", "x = e.d;");
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
    let [a_svc, x, e, y] = a.syms(["a", "x", "e", "y"]);
    a.with(|a| {
        let state = &a.services[&a_svc].vars[&x];
        assert_eq!(state.value, Value::Int { val: 3 });
        assert_eq!(state.vector_clock.get(&(e, x)), Some(&1));
        assert_eq!(state.vector_clock.get(&(e, y)), None);
    });
}

/// The race a computed def's pair once had: `seed` memoises `a`, and while
/// `b`'s initialization waits on `r.r`, a delivery advances `mid.y`, which `b`
/// then reads directly. `a`'s pair must not hold an older sample of `mid.y`,
/// or `b`'s batch check fails, though `a` does not read `mid.y` while `flag`
/// is true. Reported by review of #305; the owner of `r` is scripted
#[tokio::test]
async fn delivery_during_initialization_does_not_fail_its_batch() {
    let (mut owner, owner_address) = listening().await;
    let (mut m, _) = node_importing(
        "service r { var s = 1; var r = 10; } service mid { pub def y = r.s; }",
        "r",
        &owner_address,
    )
    .await;
    let [r, s, mid, y, a, b] = m.syms(["r", "s", "mid", "y", "a", "b"]);
    m.with(|m| {
        let state = m.services.get_mut(&mid).unwrap().vars.get_mut(&y).unwrap();
        state.vector_clock = VClock::from([((r, s), 1)]);
    });
    let updates = m.inbox();
    let script = async {
        let mut interner = Interner::new();
        loop {
            match receive(&mut owner).await {
                MeerkatMessage::LookupRequest {
                    request_id,
                    member,
                    reply_to,
                    ..
                } => {
                    if member == "r" {
                        // Enqueued before the reply is even sent
                        updates
                            .send(delivery(&mut interner, ("mid", "y"), 2, 2))
                            .unwrap();
                    }
                    let (val, counter) = if member == "r" { (10, 1) } else { (2, 2) };
                    let (value, clock) = wire_int(&mut interner, &member, val, counter);
                    let reply = MeerkatMessage::LookupResponse {
                        code_versions: Default::default(),
                        request_id,
                        value,
                        clock: Some(clock),
                        sources: Some(vec![("r".into(), member)]),
                    };
                    send(&mut owner, &reply_to, reply).await;
                }
                MeerkatMessage::Commit {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let reply = MeerkatMessage::CommitResponse {
                        request_id,
                        success: true,
                        error: None,
                    };
                    send(&mut owner, &reply_to, reply).await;
                }
                MeerkatMessage::Abort {
                    request_id,
                    reply_to,
                    ..
                } => {
                    send(
                        &mut owner,
                        &reply_to,
                        MeerkatMessage::AbortResponse {
                            request_id,
                            error: None,
                        },
                    )
                    .await;
                }
                MeerkatMessage::RequestUpdates { .. } => {}
                other => panic!("unexpected message: {other:?}"),
            }
        }
    };
    let source = "service n { var flag = true; var x = 0; pub def a = if flag then x else mid.y;
                  pub def seed = a; pub def b = r.r + a + mid.y; }";
    let ast = m.with(|m| parse_resolved(m, source)).unwrap();
    let Stmt::Service { name: n, decls } = ast[0].clone() else {
        unreachable!()
    };
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(5), m.create_service(n, decls)) => result.unwrap().unwrap(),
        _ = script => unreachable!(),
    }
    assert_eq!(m.stored_value(mid, y), Value::Int { val: 2 });
    assert_eq!(m.stored_value(n, b), Value::Int { val: 12 });
    m.with(|m| {
        let sources = m.services[&n].vars[&a].sources.as_ref().unwrap();
        assert!(!sources.contains(&(r, s)));
    });
}

/// A def memoised on the originator and computed from a remote def is
/// forgotten when a composed action may write its inputs, two levels down
/// (§3b), and the owner recomputes the remote def for the new request (§3c).
/// The transaction's own buffered write survives the clearing
#[tokio::test]
async fn composed_action_refreshes_memoised_defs() {
    let (mut b, b_address) =
        TestNode::listening("service e { var u = 0; pub def d = u + 1; }").await;
    let (mut a, _) = node_importing(
        "service e { var u = 0; pub def d = u + 1; }
         service a { var x = 0; var keep = 0; pub def w = e.d + 1; pub def z = w + 1; }",
        "e",
        &b_address,
    )
    .await;
    let mut stmts = parse_action(&mut a, "a", "let z0 = z; keep = 3;");
    stmts.push(remote_do(
        &b_address,
        "e",
        parse_action(&mut a, "e", "u = 9;"),
    ));
    stmts.extend(parse_action_using(
        &mut a,
        "a",
        &["z0"],
        "x = z * 100 + z0; assert(keep == 3);",
    ));
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
    let [a_svc, x] = a.syms(["a", "x"]);
    assert_eq!(a.stored_value(a_svc, x), Value::Int { val: 1203 });
}

/// A write made two hops away, `client -> mid -> rc`, reaches a def on the
/// client over `rc` that the client memoised before the composed action
#[tokio::test]
async fn nested_composed_write_refreshes_a_memoised_def() {
    let (mut c, c_address) = TestNode::listening("service rc { var r = 0; }").await;
    let (mut b, b_address) = TestNode::listening("service mid { var y = 0; }").await;
    let (mut a, _) = node_importing(
        "service rc { var r = 0; } service a { var x = 0; pub def w = rc.r + 1; }",
        "rc",
        &c_address,
    )
    .await;
    let write_rc = remote_do(&c_address, "rc", parse_action(&mut a, "rc", "r = 7;"));
    let mut stmts = parse_action(&mut a, "a", "let w0 = w;");
    stmts.push(remote_do(&b_address, "mid", vec![write_rc]));
    stmts.extend(parse_action_using(&mut a, "a", &["w0"], "x = w * 10 + w0;"));
    run_with(&mut a, "a", &stmts, [&mut b, &mut c])
        .await
        .unwrap();
    let [a_svc, x] = a.syms(["a", "x"]);
    assert_eq!(a.stored_value(a_svc, x), Value::Int { val: 81 });
}

/// A participant's def over a second participant's var, read before and
/// after a composed action writes that var, reflects the write: the
/// participant forgets what it memoised when the transaction returns (§3c)
#[tokio::test]
async fn participant_forgets_memoised_defs_when_the_transaction_returns() {
    let (mut c, c_address) = TestNode::listening("service c { var w = 0; }").await;
    let (mut b, b_address) = node_importing(
        "service c { var w = 0; } service b { pub def y = c.w + 1; }",
        "c",
        &c_address,
    )
    .await;
    let (mut a, _) = TestNode::listening("service a { var x = 0; }").await;
    a.import("b", &b_address);
    let mut stmts = parse_action(&mut a, "a", "let y0 = b.y;");
    stmts.push(remote_do(
        &c_address,
        "c",
        parse_action_using(&mut a, "c", &["w"], "w = 5;"),
    ));
    stmts.extend(parse_action_using(
        &mut a,
        "a",
        &["y0"],
        "x = b.y * 10 + y0;",
    ));
    run_with(&mut a, "a", &stmts, [&mut b, &mut c])
        .await
        .unwrap();
    let [a_svc, x] = a.syms(["a", "x"]);
    assert_eq!(a.stored_value(a_svc, x), Value::Int { val: 61 });
}

/// One snapshot under a concurrent delivery: `t = a + r.r + b`, with `a` and
/// `b` defs over the same remote `r.s`. While the transaction waits on `r.r`,
/// a delivery of a newer `r.s` reaches `b` by propagation. The transaction
/// still combines `a` and `b` from its own snapshot of `r.s`, which its read
/// lock keeps stable on the owner, here a scripted peer
#[tokio::test]
async fn delivery_during_a_computation_does_not_split_its_snapshot() {
    let (mut owner, owner_address) = listening().await;
    let (mut a, _) = node_importing(
        "service r { var s = 1; var r = 10; }
         service q { pub def a = r.s; pub def b = r.s; pub def t = a + r.r + b; }",
        "r",
        &owner_address,
    )
    .await;
    let [q, b, t] = a.syms(["q", "b", "t"]);
    let tid = a.with(|a| TxnId::new(a.node_id));
    let _execution = a.with(|a| a.enter_txn(&tid));
    let updates = a.inbox();
    let script = async {
        let mut interner = Interner::new();
        for member in ["s", "r", "s"] {
            let MeerkatMessage::LookupRequest {
                request_id,
                member: asked,
                reply_to,
                ..
            } = receive(&mut owner).await
            else {
                panic!("expected a lookup")
            };
            assert_eq!(asked, member);
            if member == "r" {
                // A newer `r.s` committed elsewhere reaches `b` first: enqueued
                // before the reply is even sent
                updates
                    .send(delivery(&mut interner, ("q", "b"), 100, 2))
                    .unwrap();
            }
            let (value, clock) = if member == "s" {
                wire_int(&mut interner, "s", 1, 1)
            } else {
                wire_int(&mut interner, "r", 10, 1)
            };
            send(
                &mut owner,
                &reply_to,
                MeerkatMessage::LookupResponse {
                    code_versions: Default::default(),
                    request_id,
                    value,
                    clock: Some(clock),
                    sources: Some(vec![("r".into(), member.into())]),
                },
            )
            .await;
        }
        std::future::pending::<()>().await;
    };
    let value = tokio::select! {
        value = a.lookup(t, q, Some(&tid)) => value.unwrap(),
        _ = script => unreachable!(),
    };
    assert_eq!(value, Value::Int { val: 12 });
    assert_eq!(
        a.stored_value(q, b),
        Value::Int { val: 100 },
        "the delivery must have arrived during the computation"
    );
}

/// A lookup of `s.x`, request `request_id`, answered at `h`'s node
fn silent_lookup(h: &mut ManagerHandle, request_id: u64) -> MeerkatMessage {
    MeerkatMessage::LookupRequest {
        request_id,
        service: "s".into(),
        member: "x".into(),
        reply_to: h.with(|m| m.local_reply_addr()),
        txn_id: None,
    }
}

/// Send request `request_id` to `address`, a peer that never answers, so
/// only events the test injects reply, and wait for the reply
async fn await_silent(
    h: &mut ManagerHandle,
    address: &Address,
    request_id: u64,
) -> Result<MeerkatMessage, EvalError> {
    let request = silent_lookup(h, request_id);
    h.rpc(
        address.clone(),
        request,
        request_id,
        "timed out".into(),
        None,
    )
    .await
}

/// Register request `request_id` to `address`, a peer that never answers,
/// without waiting for it yet
fn register_silent(node: &mut TestNode, address: &Address, request_id: u64) -> ReplyWait {
    let reply_to = node.with(|m| m.local_reply_addr());
    let request = MeerkatMessage::LookupRequest {
        request_id,
        service: "s".into(),
        member: "x".into(),
        reply_to,
        txn_id: None,
    };
    node.with(|m| {
        m.send_request(
            address.clone(),
            request,
            request_id,
            "timed out".into(),
            None,
        )
    })
    .unwrap()
}

fn reply_event(msg: MeerkatMessage) -> NetworkEvent {
    NetworkEvent::MessageReceived {
        peer: "peer".into(),
        msg,
    }
}

fn terminal(request_id: u64) -> MeerkatMessage {
    MeerkatMessage::LookupError {
        request_id,
        error: format!("terminal reply to {request_id}"),
    }
}

/// `WaitParked` keepalives reach a waiting request through the runtime loop,
/// each leaving its mailbox registered; the terminal reply then reaches the
/// waiter and removes it (#307)
#[tokio::test]
async fn keepalives_leave_a_request_registered_and_its_reply_reaches_the_waiter() {
    let (mut node, _) = test_node("a").await;
    let (_silent, address) = listening().await;
    let id = Manager::next_request_id();
    let wait = register_silent(&mut node, &address, id);
    let queue = node.inbox();
    for _ in 0..3 {
        let keepalive = MeerkatMessage::WaitParked { request_id: id };
        queue.send(reply_event(keepalive)).unwrap();
    }
    drain(&mut node).await;
    assert!(
        node.with(|m| m.pending_replies.contains_key(&id)),
        "a keepalive unregistered its request"
    );
    queue.send(reply_event(terminal(id))).unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        node.run(|mut h| async move { h.reply(wait).await }),
    )
    .await
    .expect("the reply was lost")
    .unwrap();
    assert!(
        matches!(reply, MeerkatMessage::LookupError { request_id, .. } if request_id == id),
        "{reply:?}"
    );
    assert!(node.with(|m| m.pending_replies.is_empty()));
}

/// While A waits on its request to B, the runtime loop serves a lock request
/// whose lock group cascades to C, in a task of its own, which waits on C.
/// B's keepalive and terminal reply for the outer request arrive during that
/// inner wait, and the outer request returns B's reply at once, without
/// waiting for the inner one, which then finishes on its own (#307)
#[tokio::test]
async fn outer_request_resumes_while_a_nested_request_still_waits() {
    let (mut node, _) = test_node("a").await;
    let (_b, b_address) = listening().await;
    let (mut c, c_address) = listening().await;
    node.import("c", &c_address);
    let queue = node.inbox();
    let outer_id = Manager::next_request_id();
    let txn_id = node.with(|m| TxnId::new(m.node_id));
    let group = LockGroup {
        service_level_lock: false,
        reads: HashSet::new(),
        writes: HashSet::from(["x".into()]),
    };
    let callback = MeerkatMessage::LockRequest {
        request_id: Manager::next_request_id(),
        txn_id: txn_id.clone(),
        services: HashMap::from([("c".into(), group)]),
        reply_to: b_address.0.clone(),
    };
    queue.send(reply_event(callback)).unwrap();
    let script = async {
        let MeerkatMessage::LockRequest { request_id, .. } = receive(&mut c).await else {
            panic!("expected the cascaded lock request")
        };
        assert_ne!(request_id, outer_id);
        // During the inner wait: the outer request's keepalive and reply
        let keepalive = MeerkatMessage::WaitParked {
            request_id: outer_id,
        };
        for msg in [keepalive, terminal(outer_id)] {
            queue.send(reply_event(msg)).unwrap();
        }
        request_id
    };
    let address = b_address.clone();
    let outer =
        node.run(move |mut h| async move { await_silent(&mut h, &address, outer_id).await });
    let (outer, inner_id) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(outer, script)
    })
    .await
    .expect("the outer request's reply was lost");
    let outer = outer.unwrap();
    let MeerkatMessage::LookupError { request_id, .. } = outer else {
        panic!("expected the outer request's reply, got {outer:?}")
    };
    assert_eq!(request_id, outer_id);
    node.with(|m| {
        assert!(!m.pending_replies.contains_key(&outer_id));
        assert!(
            m.pending_replies.contains_key(&inner_id),
            "the nested request no longer waits"
        );
        assert!(executing(m, &txn_id));
    });
    let inner_reply = MeerkatMessage::LockResponse {
        request_id: inner_id,
        txn_id: txn_id.clone(),
        success: true,
        error: None,
    };
    queue.send(reply_event(inner_reply)).unwrap();
    settle(&mut node, |m| {
        m.pending_replies.is_empty() && !executing(m, &txn_id)
    })
    .await;
    assert!(
        node.with(|m| m.txns.contains_key(&txn_id)),
        "the callback's cascaded lock request ran"
    );
}

/// A keepalive extends only its own request's deadline, by the reply timeout
/// from when it arrives: keepalives for another request do not. Timing out
/// removes the registration, and late or duplicate replies afterwards leave
/// no state
#[tokio::test(start_paused = true)]
async fn keepalives_extend_only_their_own_request_and_timeout_cleans_up() {
    let (mut node, _) = test_node("a").await;
    let (_silent, address) = listening().await;
    let queue = node.inbox();
    let (id, other) = (Manager::next_request_id(), Manager::next_request_id());
    let start = tokio::time::Instant::now();
    let feeder = async {
        for second in 1..=30 {
            tokio::time::sleep_until(start + Duration::from_secs(second)).await;
            // Another request's keepalive every second, and our own once
            let mut msgs = vec![MeerkatMessage::WaitParked { request_id: other }];
            if second == 10 {
                msgs.push(MeerkatMessage::WaitParked { request_id: id });
            }
            for msg in msgs {
                queue.send(reply_event(msg)).unwrap();
            }
        }
    };
    let waiter = node.run(move |mut h| async move {
        let result = await_silent(&mut h, &address, id).await;
        (result, start.elapsed())
    });
    let ((result, elapsed), ()) = tokio::join!(waiter, feeder);
    assert!(
        matches!(&result, Err(EvalError::LocalDispatchFailed(msg)) if msg == "timed out"),
        "{result:?}"
    );
    let deadline = Duration::from_secs(10) + REPLY_TIMEOUT;
    assert!(
        elapsed >= deadline && elapsed < deadline + Duration::from_secs(1),
        "timed out after {elapsed:?}, expected {deadline:?} after our only keepalive"
    );
    assert!(node.with(|m| m.pending_replies.is_empty()));

    for msg in [
        terminal(id),
        terminal(id),
        MeerkatMessage::WaitParked { request_id: id },
    ] {
        queue.send(reply_event(msg)).unwrap();
    }
    drain(&mut node).await;
    assert!(node.with(|m| m.pending_replies.is_empty()));
}

/// A request whose deadline has passed times out at once and removes its
/// registration. A callback queued meanwhile is served by the runtime loop
/// in a task of its own, neither delaying the timeout nor lost to it
#[tokio::test]
async fn expired_request_times_out_at_once_and_a_queued_callback_is_still_served() {
    let (mut node, _) = test_node("a").await;
    let (_silent, address) = listening().await;
    let (mut peer, peer_address) = listening().await;
    let id = Manager::next_request_id();
    let mut wait = register_silent(&mut node, &address, id);
    wait.deadline = TimerInstant::now() - Duration::from_millis(1);
    let callback_id = Manager::next_request_id();
    let callback = MeerkatMessage::LockRequest {
        request_id: callback_id,
        txn_id: node.with(|m| TxnId::new(m.node_id)),
        services: HashMap::new(),
        reply_to: peer_address.0.clone(),
    };
    node.inbox().send(reply_event(callback)).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        node.run(|mut h| async move { h.reply(wait).await }),
    )
    .await
    .expect("an expired request returns at once");
    assert!(
        matches!(&result, Err(EvalError::LocalDispatchFailed(msg)) if msg == "timed out"),
        "{result:?}"
    );
    assert!(!node.with(|m| m.pending_replies.contains_key(&id)));
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        serving(&mut node, receive_reply(&mut peer)),
    )
    .await
    .expect("the queued callback was not served");
    assert!(
        matches!(reply, MeerkatMessage::LockResponse { request_id, .. } if request_id == callback_id),
        "{reply:?}"
    );
}

#[test]
fn registration_lifecycle() {
    let mut manager = Manager::default();
    let tid = TxnId::new(1);
    let execution = manager.enter_txn(&tid);
    assert_eq!(manager.txns[&tid].active_execs(), 1);
    assert!(executing(&manager, &tid));
    {
        let execution = manager.enter_txn(&tid);
        assert_eq!(manager.txns[&tid].active_execs(), 2);
        // An abort while it runs marks it, and leaves it to its executions
        assert!(matches!(manager.abort_txn(&tid), Ok(None)));
        assert_eq!(manager.txns[&tid].state, TxnState::Aborted);
        assert!(manager.finish_txn(&tid, Ok(())).is_err());
        drop(execution);
    }
    assert_eq!(manager.txns[&tid].active_execs(), 1);
    assert!(executing(&manager, &tid));
    assert!(manager.finish_txn(&tid, Ok(())).is_err());
    manager.leave_and_remove_txn(&tid, execution);
    assert!(!manager.txns.contains_key(&tid));
    assert!(!executing(&manager, &tid));
    let execution = manager.enter_txn(&tid);
    assert!(manager.finish_txn(&tid, Ok(())).is_ok());
    manager.leave_and_remove_txn(&tid, execution);
}

/// A nested lock request that dies leaves its transaction to the outer
/// execution, whose outcome the failure reaches through its reply: the
/// entry stays active, with every reservation it held, and what the request
/// took is released with the rest when the transaction ends
#[tokio::test]
async fn failed_nested_lock_request_preserves_outer_reservations() {
    {
        for (outer_reads, nested_writes) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let (mut node, _) = test_node("s").await;
            let declarations = node
                .with(|m| {
                    parse_string(
                        "service s { var y = 0; def z = y; def x = z; var prior = 0; }
                         service held { var v = 0; } service freshlock { var v = 0; }",
                        &mut m.interner,
                    )
                })
                .unwrap();
            // x -> z -> y forces acquisition of the overlapping lock and a
            // new lock before encountering contention, regardless of map order.
            node.with(|m| m.unified_ast = declarations.clone());
            for stmt in declarations {
                let Stmt::Service { name, decls } = stmt else {
                    unreachable!()
                };
                node.create_service(name, decls).await.unwrap();
            }
            let [s, x, y, z, prior, held, fresh] =
                node.syms(["s", "x", "y", "z", "prior", "held", "freshlock"]);
            let tid = node.with(|m| TxnId::new(m.node_id));
            let foreign = TxnId {
                timestamp: 0,
                node_id: 1,
                iteration: 0,
            };
            let execution = node.with(|m| {
                let execution = m.enter_txn(&tid);
                if outer_reads {
                    m.lock(&tid, Want::Read(s, x)).unwrap();
                } else {
                    m.lock(&tid, Want::Write(s, x, false)).unwrap();
                }
                m.lock(&tid, Want::Service(held)).unwrap();
                m.acquire_write_lock(s, y, &foreign, false).unwrap();
                execution
            });
            let member_group = |member: &str| LockGroup {
                service_level_lock: false,
                reads: HashSet::new(),
                writes: HashSet::from([member.into()]),
            };
            // A previous successful nested request added this reservation to
            // the shared entry. A subsequent failure must not release it.
            node.handle_lock_request(
                tid.clone(),
                HashMap::from([("s".into(), member_group("prior"))]),
            )
            .await
            .unwrap();
            let service_group = LockGroup {
                service_level_lock: true,
                reads: HashSet::new(),
                writes: HashSet::new(),
            };
            let mut overlapping = member_group("x");
            if !nested_writes {
                overlapping.reads = std::mem::take(&mut overlapping.writes);
            }
            let result = node
                .handle_lock_request(
                    tid.clone(),
                    HashMap::from([
                        ("s".into(), overlapping),
                        ("held".into(), service_group.clone()),
                        ("freshlock".into(), service_group),
                    ]),
                )
                .await;
            assert!(
                matches!(result, Err(EvalError::WaitDieAbort(_))),
                "{result:?}"
            );
            node.with(|m| {
                if outer_reads && !nested_writes {
                    assert!(matches!(&m.services[&s].vars[&x].lock,
                        VarLock::ReadLocked(owners) if owners.contains(&tid)));
                } else {
                    assert!(
                        matches!(&m.services[&s].vars[&x].lock,
                        VarLock::WriteLocked(owner) if owner == &tid),
                        "nested failure released the outer reservation"
                    );
                }
                assert!(matches!(&m.services[&s].vars[&prior].lock,
                    VarLock::WriteLocked(owner) if owner == &tid));
                assert_eq!(m.services[&held].service_lock.as_ref(), Some(&tid));
                assert!(matches!(&m.services[&s].vars[&y].lock,
                    VarLock::WriteLocked(owner) if owner == &foreign));
                assert_eq!(m.txns[&tid].state, TxnState::Active);
                assert_eq!(m.txns[&tid].active_execs(), 1);
                assert!(executing(m, &tid));
                m.finish_txn(&tid, Ok(())).unwrap();
                m.release_all_locks(&tid);
                m.leave_and_remove_txn(&tid, execution);
                assert!(!m.txns.contains_key(&tid));
                assert!(!executing(m, &tid));
                for member in [x, prior, z] {
                    assert!(matches!(
                        m.services[&s].vars[&member].lock,
                        VarLock::Unlocked
                    ));
                }
                assert!(m.services[&held].service_lock.is_none());
                assert!(m.services[&fresh].service_lock.is_none());
            });
        }
    }
}

/// While one of a transaction's lock requests waits, another for the same
/// transaction, arriving from the network, is served; the first completes
/// once the lock it waits for is released
#[tokio::test]
async fn nested_wait_allows_later_network_lock_request() {
    let (mut node, address) = test_node("s").await;
    let (mut peer, reply_to) = listening().await;
    let [s, x, y] = node.syms(["s", "x", "y"]);
    let tid = node.with(|m| TxnId::new(m.node_id));
    let foreign = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    let execution = node.with(|m| {
        let execution = m.enter_txn(&tid);
        let _foreign = m.enter_txn(&foreign);
        m.lock(&foreign, Want::Write(s, x, false)).unwrap();
        execution
    });
    let group = |member: &str| {
        HashMap::from([(
            "s".into(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::new(),
                writes: HashSet::from([member.into()]),
            },
        )])
    };
    let waiting = {
        let tid = tid.clone();
        let group = group("x");
        spawn(&mut node, move |mut h| async move {
            h.handle_lock_request(tid, group).await
        })
        .await
    };
    settle(&mut node, |m| m.waits_for_lock(&tid)).await;
    assert!(!node.with(|m| m.refuses_work(&tid)));

    // Exercise the dispatcher, whose abort guard is bypassed by direct calls
    // to handle_lock_request
    send(
        &mut peer,
        &address.0,
        MeerkatMessage::LockRequest {
            request_id: 9000,
            txn_id: tid.clone(),
            services: group("y"),
            reply_to: reply_to.0,
        },
    )
    .await;
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        serving(&mut node, receive_reply(&mut peer)),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            reply,
            MeerkatMessage::LockResponse {
                request_id: 9000,
                success: true,
                ..
            }
        ),
        "{reply:?}"
    );
    node.with(|m| {
        assert!(m.services[&s].vars[&y].lock.is_held_by(&tid));
        assert_eq!(m.txns[&tid].active_execs(), 2);
        assert!(m
            .txn(&tid)
            .locked
            .contains(&(m.service_net_id_for_name(s), y)));
        m.release_all_locks(&foreign);
        m.txns.remove(&foreign);
    });
    serving(&mut node, waiting).await.unwrap().unwrap();
    node.with(|m| {
        assert!(m.services[&s].vars[&x].lock.is_held_by(&tid));
        assert_eq!(m.txns[&tid].active_execs(), 1);
        m.finish_txn(&tid, Ok(())).unwrap();
        m.release_all_locks(&tid);
        m.leave_and_remove_txn(&tid, execution);
        assert!(!m.txns.contains_key(&tid));
        assert!(!executing(m, &tid));
        assert!(matches!(m.services[&s].vars[&y].lock, VarLock::Unlocked));
    });
}

/// A lock request that waits at an idle participant keeps the work the
/// transaction did there before, and what it took itself, until an abort
/// ends the wait and releases all of it
#[tokio::test]
async fn idle_participant_wait_preserves_prior_work() {
    let mut manager = TestNode::new(
        "service s { var x = 0; var y = 0; def z = y; }
         service held { var v = 0; } service freshlock { var v = 0; }",
    )
    .await;
    let [s, x, y, z, held, fresh] = manager.syms(["s", "x", "y", "z", "held", "freshlock"]);
    let tid = manager.with(|m| TxnId::new(m.node_id));
    let foreign = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    manager
        .execute_action_participant(s, &[assign(x, 7)], &[], tid.clone())
        .await
        .unwrap();
    let (prior_locked, prior_service_locked, prior_participants, prior_written, prior_read_cache) =
        manager.with(|m| {
            m.lock(&tid, Want::Service(held)).unwrap();
            let pending = m.txn_mut(&tid);
            // A previous composed operation owns these participants; waiting
            // locally must not abort them or discard their buffered work.
            pending.participants.insert(Address::new("remote:1234"));
            let prior = (
                pending.locked.clone(),
                pending.service_locked.clone(),
                pending.participants.clone(),
                pending.written.clone(),
                pending.read_cache.clone(),
            );
            m.acquire_write_lock(s, y, &foreign, false).unwrap();
            prior
        });
    let services = HashMap::from([
        (
            "freshlock".into(),
            LockGroup {
                service_level_lock: true,
                reads: HashSet::new(),
                writes: HashSet::new(),
            },
        ),
        (
            "s".into(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::from(["z".into()]),
                writes: HashSet::new(),
            },
        ),
    ]);
    let request = {
        let tid = tid.clone();
        spawn(&mut manager, move |mut h| async move {
            h.handle_lock_request(tid, services).await
        })
        .await
    };
    settle(&mut manager, |m| m.waits_for_lock(&tid)).await;
    manager.with(|m| {
        assert!(m.services[&s].vars[&x].lock.is_held_by(&tid));
        assert_eq!(m.services[&held].service_lock.as_ref(), Some(&tid));
        // What the waiting request took before it waited stays held
        assert_eq!(m.services[&fresh].service_lock.as_ref(), Some(&tid));
        assert!(m.services[&s].vars[&z].lock.is_held_by(&tid));
        assert!(m.services[&s].vars[&y].lock.is_held_by(&foreign));
        let pending = m.txn(&tid);
        assert!(pending.locked.is_superset(&prior_locked));
        assert!(pending.service_locked.is_superset(&prior_service_locked));
        assert_eq!(pending.participants, prior_participants);
        assert_eq!(pending.written, prior_written);
        assert_eq!(pending.read_cache, prior_read_cache);
        assert!(executing(m, &tid));
    });
    // The abort ends the wait; the request then fails its transaction. The
    // made-up prior participant never acknowledges the abort forwarded to it
    manager
        .abort_participant(&tid)
        .await
        .expect_err("remote:1234 cannot be reached");
    let aborted = serving(&mut manager, request).await.unwrap();
    assert!(
        matches!(aborted, Err(EvalError::RunningTransaction(_))),
        "{aborted:?}"
    );
    settle(&mut manager, |m| m.txns.is_empty()).await;
    manager.with(|m| {
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert!(matches!(m.services[&s].vars[&z].lock, VarLock::Unlocked));
        assert!(m.services[&held].service_lock.is_none());
        assert!(m.services[&fresh].service_lock.is_none());
    });
}

async fn receive(net: &mut NetworkActor) -> MeerkatMessage {
    loop {
        match net.try_recv_event() {
            Some(NetworkEvent::MessageReceived { msg, .. }) => return msg,
            Some(NetworkEvent::SendFailed { error, .. }) => {
                panic!("network send failed: {error:?}")
            }
            _ => (),
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The next message `net` receives other than a `WaitParked` keepalive,
/// which a node sends every `KEEPALIVE_INTERVAL` for a request it is still
/// serving, such as an abort it is forwarding
async fn receive_reply(net: &mut NetworkActor) -> MeerkatMessage {
    loop {
        match receive(net).await {
            MeerkatMessage::WaitParked { .. } => {}
            reply => return reply,
        }
    }
}

async fn send(net: &mut NetworkActor, to: &str, msg: MeerkatMessage) {
    let result = net
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(to),
            msg,
        })
        .await;
    assert!(!matches!(result, NetworkReply::Failure(_)), "{result:?}");
}

/// A protocol probe deliberately replies success after requesting abort. The
/// abort wakes the originator waiting on this participant's reply at once, so
/// the late success is ignored, and an unrelated request is served meanwhile.
/// In the late-abort case it probes the boundary after local commit, which
/// this change deliberately leaves under the existing #191 behavior: the abort
/// is refused at once and the commit goes on. Returns the transaction ID
/// The transaction, and, for an early abort, the participant's success to
/// send once the originator has failed, too late
async fn abort_then_success(
    peer: &mut NetworkActor,
    late: bool,
) -> (TxnId, Option<(String, MeerkatMessage)>) {
    let MeerkatMessage::ActionRequest {
        request_id,
        reply_to,
        txn_id: Some(tid),
        ..
    } = receive(peer).await
    else {
        panic!("expected action")
    };
    let address = peer_address(peer).await;
    let success = MeerkatMessage::ActionResponse {
        code_history: Default::default(),
        request_id,
        success: true,
        error: None,
        history: vec![],
        writes: vec![],
    };
    let abort = MeerkatMessage::Abort {
        request_id: 9002,
        txn_id: tid.clone(),
        reply_to: address.clone(),
    };
    if late {
        send(peer, &reply_to, success).await;
        let MeerkatMessage::Commit { request_id, .. } = receive(peer).await else {
            panic!("expected commit")
        };
        send(peer, &reply_to, abort).await;
        // Refused at once, while the commit waits on this participant
        let reply = receive(peer).await;
        assert!(
            matches!(
                reply,
                MeerkatMessage::AbortResponse {
                    request_id: 9002,
                    error: Some(_),
                    ..
                }
            ),
            "{reply:?}"
        );
        send(
            peer,
            &reply_to,
            MeerkatMessage::CommitResponse {
                request_id,
                success: true,
                error: None,
            },
        )
        .await;
    } else {
        // Served while the originator waits, not deferred
        send(
            peer,
            &reply_to,
            MeerkatMessage::LookupRequest {
                request_id: 9001,
                service: "s".into(),
                member: "y".into(),
                reply_to: address,
                txn_id: Some(TxnId::new(999)),
            },
        )
        .await;
        send(peer, &reply_to, abort).await;
        // Each travels on its own stream, so the unrelated read arrives in
        // any order with the abort forwarded to this participant once. The
        // acknowledgement comes only once that forwarded abort is answered
        let (mut read, mut acknowledged, mut forwarded) = (false, false, false);
        while !(read && acknowledged && forwarded) {
            match receive_reply(peer).await {
                MeerkatMessage::LookupResponse {
                    request_id: 9001, ..
                } => read = true,
                MeerkatMessage::AbortResponse {
                    request_id: 9002,
                    error: None,
                } => {
                    assert!(forwarded, "acknowledged before its forwarding");
                    acknowledged = true;
                }
                MeerkatMessage::Abort {
                    request_id,
                    reply_to,
                    txn_id,
                } => {
                    assert_eq!(txn_id, tid);
                    assert!(!forwarded, "the abort was forwarded twice");
                    forwarded = true;
                    send(
                        peer,
                        &reply_to,
                        MeerkatMessage::AbortResponse {
                            request_id,
                            error: None,
                        },
                    )
                    .await;
                }
                other => panic!("unexpected message: {other:?}"),
            }
        }
        // Too late, once the originator has stopped waiting for it
        return (tid, Some((reply_to, success)));
    }
    (tid, None)
}

/// Send `msg` from `probe` to the node at `to`, and await the reply while
/// `nodes` serve
async fn ask<const N: usize>(
    probe: &mut NetworkActor,
    to: &Address,
    msg: MeerkatMessage,
    nodes: [&mut TestNode; N],
) -> MeerkatMessage {
    send(probe, &to.0, msg).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            reply = receive_reply(probe) => reply,
            _ = join_all(nodes.into_iter().map(TestNode::serve)) => unreachable!(),
        }
    })
    .await
    .expect("no reply")
}

/// The next message `peer` receives other than an `Abort`, setting aside
/// each `Abort` it receives first in `aborts`
async fn receive_besides_aborts(
    peer: &mut NetworkActor,
    aborts: &mut Vec<MeerkatMessage>,
) -> MeerkatMessage {
    loop {
        match receive_reply(peer).await {
            abort @ MeerkatMessage::Abort { .. } => aborts.push(abort),
            msg => return msg,
        }
    }
}

async fn peer_address(peer: &mut NetworkActor) -> String {
    let NetworkReply::LocalAddresses { addrs } =
        peer.handle_command(NetworkCommand::GetLocalAddresses).await
    else {
        panic!("local addresses")
    };
    format!("{}/p2p/{}", addrs[0].0, peer.local_peer_id())
}

/// An abort reaching an originator while it waits on a participant wakes it
/// at once, failing it however the participant replies later; one reaching
/// it while it commits is acknowledged without undoing the commit
#[tokio::test]
async fn abort_wakes_a_waiting_originator_but_cannot_undo_its_commit() {
    for late in [false, true] {
        let (mut origin, _) = test_node("s").await;
        let (mut peer, address) = listening().await;
        let [s, x] = origin.syms(["s", "x"]);
        let stmts = vec![assign(x, 10), remote_do(&address, "a", vec![])];
        let outcome = spawn(&mut origin, move |mut h| async move {
            h.execute_action(s, &stmts).await
        })
        .await;
        let (result, (tid, too_late)) = tokio::time::timeout(
            Duration::from_secs(5),
            serving(&mut origin, async {
                tokio::join!(outcome, abort_then_success(&mut peer, late))
            }),
        )
        .await
        .expect("protocol probe timed out");
        // The originator failed before the participant's success arrived
        if let Some((reply_to, success)) = too_late {
            send(&mut peer, &reply_to, success).await;
        }
        let result = result.unwrap();
        assert_eq!(result.is_ok(), late, "{result:?}");
        if !late {
            assert!(
                matches!(&result, Err(EvalError::RunningTransaction(m)) if m.contains("abort")),
                "{result:?}"
            );
        }
        // Its abort forwarding finishes on its own
        settle(&mut origin, |m| !m.txns.contains_key(&tid)).await;
        origin.with(|m| {
            assert_eq!(
                m.services[&s].vars[&x].value,
                Value::Int {
                    val: if late { 10 } else { 0 }
                }
            );
            assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        });
        if !late {
            // Discard the unrelated read's snapshot as the other originator would.
            let tids: Vec<_> = origin.with(|m| m.txns.keys().cloned().collect());
            for tid in tids {
                origin.abort_participant(&tid).await.unwrap();
            }
        }
        assert!(origin.with(|m| m.txns.is_empty()));
        // A keepalive already in flight can arrive after the response.
        // No second abort or reply to the late success should follow.
        let more = tokio::time::timeout(
            Duration::from_millis(200),
            serving(&mut origin, receive_reply(&mut peer)),
        )
        .await;
        assert!(more.is_err(), "{more:?}");
    }
}

/// An execution its transaction's abort reaches never retries: a wait-die
/// outcome reports the abort. The entry stays `Aborted` while the execution
/// runs, until it leaves, and the ID can then start afresh
#[test]
fn aborted_execution_never_retries() {
    let mut manager = Manager::default();
    let tid = TxnId::new(1);
    let execution = manager.enter_txn(&tid);
    assert!(matches!(manager.abort_txn(&tid), Ok(None)));
    assert!(matches!(
        manager.finish_txn::<()>(&tid, Err(EvalError::WaitDieAbort("conflict".into()))),
        Err(EvalError::RunningTransaction(_))
    ));
    assert!(executing(&manager, &tid));
    assert_eq!(manager.txns[&tid].state, TxnState::Aborted);
    manager.leave_and_remove_txn(&tid, execution);
    assert!(!manager.txns.contains_key(&tid));
    let execution = manager.enter_txn(&tid);
    assert!(manager.finish_txn(&tid, Ok(())).is_ok());
    manager.leave_and_remove_txn(&tid, execution);
}

#[tokio::test]
async fn cycle_between_idle_participants_during_abort() {
    let mut c = Cluster::new().await;
    let read_a = c.read_a();
    let [service, member] = c.origin.syms(["b", "y"]);
    let read_b = ActionStmt::Expr(Expr::ServiceAccess { service, member });
    let stmts = vec![
        c.call(0, vec![read_b]),
        c.call(1, vec![read_a]),
        ActionStmt::Assert(
            Expr::Literal {
                val: Value::Bool { val: false },
            },
            "intentional failure".into(),
        ),
    ];
    assert!(matches!(
        c.run(&stmts).await,
        Err(EvalError::AssertionError(_))
    ));
    c.assert_clean().await;
}

/// Each kind of request a participant serves, a read, a lock request and an
/// action, waits for a lock a younger transaction holds as an execution of
/// its transaction. Its transaction's abort ends the wait with an error, and
/// the entry goes once the request has left
#[tokio::test]
async fn abort_ends_each_kind_of_waiting_request() {
    let (mut node, _) = test_node("s").await;
    let [s, x] = node.syms(["s", "x"]);
    let holder = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    node.with(|m| {
        let _holder = m.enter_txn(&holder);
        m.lock(&holder, Want::Write(s, x, false)).unwrap();
    });
    for kind in 0..3 {
        let tid = node.with(|m| TxnId::new(m.node_id));
        let request = {
            let tid = tid.clone();
            spawn(&mut node, move |mut h| async move {
                match kind {
                    0 => h.remote_read_participant(s, x, tid).await.map(|_| ()),
                    1 => {
                        let reads = LockGroup {
                            service_level_lock: false,
                            reads: HashSet::from(["x".into()]),
                            writes: HashSet::new(),
                        };
                        let services = HashMap::from([("s".into(), reads)]);
                        h.handle_lock_request(tid, services).await
                    }
                    _ => {
                        h.execute_action_participant(s, &[assign(x, 1)], &[], tid)
                            .await
                    }
                }
            })
            .await
        };
        settle(&mut node, |m| m.waits_for_lock(&tid)).await;
        node.with(|m| assert!(executing(m, &tid)));
        node.abort_participant(&tid).await.unwrap();
        let result = serving(&mut node, request).await.unwrap();
        assert!(
            matches!(result, Err(EvalError::RunningTransaction(_))),
            "{kind}: {result:?}"
        );
        settle(&mut node, |m| !m.txns.contains_key(&tid)).await;
    }
    node.with(|m| assert!(m.services[&s].vars[&x].lock.is_held_by(&holder)));
}

/// Abort, from its originator, a participant whose execution waits on a real
/// child waiting for a lock. While the child's node is not yet served, the
/// participant has released its own locks and woken its execution, but its
/// entry stays `Aborted` until the child acknowledges the abort it forwards,
/// so a racing lock request, read or `Commit` is refused. The child's abort
/// then ends its wait, the participant acknowledges its own, and no lock
/// release is needed for any of it to finish
#[tokio::test]
async fn abort_cleanup_waits_for_the_child_while_it_waits() {
    let (mut origin, origin_address) = test_node("s").await;
    let (mut a, a_address) = test_node("a").await;
    let (mut b, b_address) = test_node("b").await;
    let (mut probe, probe_address) = listening().await;
    let write = assign(origin.sym("x"), 10);
    let inner = remote_do(&b_address, "b", vec![write.clone()]);
    let stmts = vec![remote_do(&a_address, "a", vec![write, inner])];
    let [b_svc, x] = b.syms(["b", "x"]);
    let holder = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    let holder_execution = b.with(|m| {
        let execution = m.enter_txn(&holder);
        let key = m.begin_write(b_svc, x, &holder).unwrap();
        m.assign(key, Value::Int { val: 1 }, &holder);
        execution
    });
    let s = origin.sym("s");
    let outcome = spawn(&mut origin, move |mut h| async move {
        h.execute_action(s, &stmts).await
    })
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = b.wait_until(|m| !m.waiters.is_empty()) => {}
            () = origin.serve() => unreachable!(),
            () = a.serve() => unreachable!(),
        }
    })
    .await
    .expect("the child did not wait");
    let tid = b.with(|m| m.waiters.values().next().unwrap()[0].tid.clone());
    // From here until the probes are answered, `b` is not served
    let reply_to = probe_address.0.clone();
    let abort = MeerkatMessage::Abort {
        request_id: 9002,
        txn_id: tid.clone(),
        reply_to: reply_to.clone(),
    };
    // As if from the originator, above `a`
    let origin_peer = origin_address.0.rsplit('/').next().unwrap().to_string();
    let from_origin = NetworkEvent::MessageReceived {
        peer: origin_peer,
        msg: abort,
    };
    a.inbox().send(from_origin).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = a.wait_until(|m| m.txns[&tid].state == TxnState::Aborted) => {}
            () = origin.serve() => unreachable!(),
        }
    })
    .await
    .expect("the abort did not reach the participant");
    a.with(|m| {
        let entry = &m.txns[&tid];
        assert_eq!(entry.state, TxnState::Aborted);
        assert!(
            entry.active_execs() > 0,
            "cleanup finished before the child's"
        );
        for var in m.services.values().flat_map(|s| s.vars.values()) {
            assert!(matches!(var.lock, VarLock::Unlocked));
        }
    });
    // A lock request for the aborted transaction is refused
    let lock = MeerkatMessage::LockRequest {
        request_id: 9003,
        txn_id: tid.clone(),
        services: HashMap::from([(
            "a".into(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::from(["x".into()]),
                writes: HashSet::new(),
            },
        )]),
        reply_to: reply_to.clone(),
    };
    let reply = ask(&mut probe, &a_address, lock, [&mut origin, &mut a]).await;
    assert!(
        matches!(
            reply,
            MeerkatMessage::LockResponse {
                request_id: 9003,
                success: false,
                ..
            }
        ),
        "{reply:?}"
    );
    // So is a read: the execution forwarding the abort keeps the entry
    // `Aborted` while `b` still waits
    let read = MeerkatMessage::LookupRequest {
        request_id: 9004,
        service: "a".into(),
        member: "x".into(),
        reply_to: reply_to.clone(),
        txn_id: Some(tid.clone()),
    };
    let reply = ask(&mut probe, &a_address, read, [&mut origin, &mut a]).await;
    assert!(
        matches!(
            &reply,
            MeerkatMessage::LookupError {
                request_id: 9004,
                error
            } if error.contains("aborting")
        ),
        "the abort did not leave the forwarding execution active: {reply:?}"
    );
    // A racing commit is refused, not answered as for an absent transaction
    let commit = MeerkatMessage::Commit {
        code_history: Default::default(),
        request_id: 9005,
        txn_id: tid.clone(),
        reply_to,
        clock: Vec::new(),
    };
    let reply = ask(&mut probe, &a_address, commit, [&mut origin, &mut a]).await;
    assert!(
        matches!(
            reply,
            MeerkatMessage::CommitResponse {
                request_id: 9005,
                success: false,
                ..
            }
        ),
        "{reply:?}"
    );
    b.with(|m| assert!(!m.waiters.is_empty(), "the child's wait ended"));
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = outcome => result.unwrap(),
            () = origin.serve() => unreachable!(),
            () = a.serve() => unreachable!(),
            () = b.serve() => unreachable!(),
        }
    })
    .await
    .expect("the originator did not finish");
    assert!(
        matches!(result, Err(EvalError::RunningTransaction(_))),
        "{result:?}"
    );
    // The abort `a` forwards ends `b`'s wait, and `a` then finishes
    // forwarding
    for node in [&mut b, &mut a] {
        settle(node, |m| !m.txns.contains_key(&tid)).await;
    }
    let reply = tokio::time::timeout(Duration::from_secs(5), receive_reply(&mut probe))
        .await
        .expect("the abort was not acknowledged");
    assert!(
        matches!(
            reply,
            MeerkatMessage::AbortResponse {
                request_id: 9002,
                error: None,
                ..
            }
        ),
        "{reply:?}"
    );
    // Nothing remains to grant once the holder releases
    b.with(|m| {
        assert!(m.waiters.is_empty());
        m.release_all_locks(&holder);
        m.leave_and_remove_txn(&holder, holder_execution);
    });
    for node in [&mut a, &mut b] {
        drain(node).await;
        node.with(|m| {
            assert!(m.txns.is_empty());
            for service in m.services.values() {
                for var in service.vars.values() {
                    assert!(matches!(var.lock, VarLock::Unlocked));
                    assert_eq!(var.value, Value::Int { val: 0 });
                }
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
enum Entry {
    Initialization,
    Replacement,
    Update,
    Locks,
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Rejection,
    AbortThenSuccess,
    AbortThenWaitDie,
    Success,
}

/// Probe the extra entry points without needing compute-on-read. The peer
/// attempts a real network callback during a lookup or cascading lock wait.
#[tokio::test]
async fn initialization_update_and_lock_request_lifetimes() {
    for entry in [
        Entry::Initialization,
        Entry::Replacement,
        Entry::Update,
        Entry::Locks,
    ] {
        for outcome in [
            Outcome::Rejection,
            Outcome::AbortThenSuccess,
            Outcome::AbortThenWaitDie,
            Outcome::Success,
        ] {
            let (mut manager, _) = test_node("s").await;
            let (mut peer, address) = listening().await;
            let (mut dependency, dependency_address) = test_node("t").await;
            manager.import("t", &dependency_address);
            let held = manager
                .with(|m| parse_string("service held { var x = 0; }", &mut m.interner))
                .unwrap();
            let Stmt::Service { name, decls } = held[0].clone() else {
                unreachable!()
            };
            manager.create_service(name, decls).await.unwrap();
            manager.import("r", &address);
            let [s, x] = manager.syms(["s", "x"]);
            let (updates, init, old_listeners, tid) = manager.with(|m| {
                // Imported code for static checks; the service instance lives
                // only on the peer, so evaluation and eager locks still use the
                // wire.
                let imported = parse_string("service r { var x = 0; }", &mut m.interner).unwrap();
                m.unified_ast.extend(imported);
                let updates = parse_string("update s { var x = r.x; }", &mut m.interner).unwrap();
                let init = parse_resolved(m, "service fresh { var x = r.x; }").unwrap();
                if matches!(entry, Entry::Replacement) && !matches!(outcome, Outcome::Success) {
                    m.services.get_mut(&s).unwrap().listeners.insert(
                        x,
                        HashSet::from([(ServiceNetId("existing-subscriber".into()), x)]),
                    );
                }
                let old_listeners = m.services[&s].listeners.clone();
                (updates, init, old_listeners, TxnId::new(m.node_id))
            });
            let Stmt::Service { name: fresh, decls } = init[0].clone() else {
                unreachable!()
            };
            let driver_tid = tid.clone();
            let driver = spawn(&mut manager, move |mut h| async move {
                let tid = driver_tid;
                match entry {
                    Entry::Initialization => h.create_service(fresh, decls).await,
                    Entry::Replacement => h.create_service(s, decls).await,
                    Entry::Update => {
                        crate::runtime::update::Transaction::new_with_id(tid.clone(), updates)
                            .apply(&mut h)
                            .await
                            .map(|_| ())
                    }
                    Entry::Locks => {
                        let group = LockGroup {
                            service_level_lock: false,
                            reads: HashSet::new(),
                            writes: HashSet::from(["x".into()]),
                        };
                        let result = h
                            .handle_lock_request(
                                tid.clone(),
                                HashMap::from([("s".into(), group.clone()), ("r".into(), group)]),
                            )
                            .await;
                        if result.is_ok() {
                            h.with(|m| {
                                assert!(!executing(m, &tid));
                                assert!(m.txns.contains_key(&tid));
                            });
                        }
                        // Its originator, as this test stands in for one,
                        // aborts it: a failed participant leaves its own
                        // participants to that abort
                        h.abort_participant(&tid).await.unwrap();
                        result
                    }
                }
            })
            .await;
            let probe = async {
                // Aborts this node is sent, set aside until it looks for one:
                // each message travels on its own stream, so one forwarded at
                // once can overtake the replies before it
                let mut aborts = Vec::new();
                let request = receive_reply(&mut peer).await;
                let (request_id, tid, reply_to, lock) = match request {
                    MeerkatMessage::LookupRequest {
                        request_id,
                        txn_id: Some(tid),
                        reply_to,
                        ..
                    } => (request_id, tid, reply_to, false),
                    MeerkatMessage::LockRequest {
                        request_id,
                        txn_id,
                        reply_to,
                        ..
                    } => (request_id, txn_id, reply_to, true),
                    other => panic!("{entry:?}: unexpected request {other:?}"),
                };
                let address = peer_address(&mut peer).await;
                // An acyclic dependency can lock back into the running node.
                // Its reservation must join the outer owner's commit/abort,
                // even though this member was not touched by the outer call.
                send(
                    &mut peer,
                    &reply_to,
                    MeerkatMessage::LockRequest {
                        request_id: 9000,
                        txn_id: tid.clone(),
                        services: HashMap::from([
                            (
                                "s".into(),
                                LockGroup {
                                    service_level_lock: true,
                                    reads: HashSet::new(),
                                    writes: HashSet::new(),
                                },
                            ),
                            (
                                "held".into(),
                                LockGroup {
                                    service_level_lock: false,
                                    reads: HashSet::from(["x".into()]),
                                    writes: HashSet::new(),
                                },
                            ),
                            (
                                "t".into(),
                                LockGroup {
                                    service_level_lock: false,
                                    reads: HashSet::from(["x".into()]),
                                    writes: HashSet::new(),
                                },
                            ),
                        ]),
                        reply_to: address.clone(),
                    },
                )
                .await;
                assert!(matches!(
                    receive_reply(&mut peer).await,
                    MeerkatMessage::LockResponse {
                        request_id: 9000,
                        success: true,
                        ..
                    }
                ));
                send(
                    &mut peer,
                    &reply_to,
                    MeerkatMessage::LookupRequest {
                        request_id: 9001,
                        service: "s".into(),
                        member: "x".into(),
                        reply_to: address.clone(),
                        txn_id: Some(tid.clone()),
                    },
                )
                .await;
                // A read-back into the suspended execution is served: it
                // reads what the transaction sees, where a replacement being
                // built has no `x` yet
                let callback_reply = receive_reply(&mut peer).await;
                let served = match &callback_reply {
                    MeerkatMessage::LookupResponse {
                        request_id: 9001, ..
                    } => true,
                    MeerkatMessage::LookupError {
                        request_id: 9001,
                        error,
                    } => matches!(entry, Entry::Replacement) && error.contains("not found"),
                    _ => false,
                };
                assert!(
                    served,
                    "{entry:?}/{outcome:?}: callback was not served: {callback_reply:?}"
                );
                if matches!(
                    outcome,
                    Outcome::AbortThenSuccess | Outcome::AbortThenWaitDie
                ) {
                    send(
                        &mut peer,
                        &reply_to,
                        MeerkatMessage::Abort {
                            request_id: 9002,
                            txn_id: tid.clone(),
                            reply_to: address.clone(),
                        },
                    )
                    .await;
                    // Forwarded to this participant at once, waking the
                    // request this node has yet to answer, which reports the
                    // abort. Acknowledged once the forwarded abort is
                    let forwarded = receive_reply(&mut peer).await;
                    assert!(
                        matches!(&forwarded, MeerkatMessage::Abort { txn_id, .. } if *txn_id == tid),
                        "{entry:?}/{outcome:?}: {forwarded:?}"
                    );
                    aborts.push(forwarded);
                    // A doomed transaction rejects further lock requests.
                    send(
                        &mut peer,
                        &reply_to,
                        MeerkatMessage::LockRequest {
                            request_id: 9004,
                            txn_id: tid.clone(),
                            services: HashMap::from([(
                                "held".into(),
                                LockGroup {
                                    service_level_lock: false,
                                    reads: HashSet::from(["x".into()]),
                                    writes: HashSet::new(),
                                },
                            )]),
                            reply_to: address.clone(),
                        },
                    )
                    .await;
                    assert!(matches!(
                        receive_besides_aborts(&mut peer, &mut aborts).await,
                        MeerkatMessage::LockResponse {
                            request_id: 9004,
                            success: false,
                            ..
                        }
                    ));
                }
                let error = match outcome {
                    Outcome::Rejection => Some("scripted rejection".to_string()),
                    Outcome::AbortThenWaitDie => {
                        Some(EvalError::WaitDieAbort("test contention".into()).to_string())
                    }
                    _ => None,
                };
                let reply = if lock {
                    MeerkatMessage::LockResponse {
                        request_id,
                        txn_id: tid.clone(),
                        success: error.is_none(),
                        error,
                    }
                } else if let Some(error) = error {
                    MeerkatMessage::LookupError { request_id, error }
                } else {
                    MeerkatMessage::LookupResponse {
                        code_versions: Default::default(),
                        request_id,
                        value: NetValue::Int { val: 10 },
                        clock: Some(vec![]),
                        sources: Some(vec![]),
                    }
                };
                // After an abort, too late: it is no longer awaited
                send(&mut peer, &reply_to, reply).await;
                let cleanup = match aborts.pop() {
                    Some(abort) => abort,
                    None => receive_reply(&mut peer).await,
                };
                assert!(aborts.is_empty(), "the abort was forwarded twice");
                match cleanup {
                    MeerkatMessage::Abort {
                        request_id,
                        reply_to,
                        ..
                    } => {
                        // Cleanup remains registered as aborting: a lock
                        // request arriving during abort forwarding is refused.
                        send(
                            &mut peer,
                            &reply_to,
                            MeerkatMessage::LockRequest {
                                request_id: 9005,
                                txn_id: tid.clone(),
                                services: HashMap::from([(
                                    "held".into(),
                                    LockGroup {
                                        service_level_lock: false,
                                        reads: HashSet::from(["x".into()]),
                                        writes: HashSet::new(),
                                    },
                                )]),
                                reply_to: address,
                            },
                        )
                        .await;
                        assert!(matches!(
                            receive_reply(&mut peer).await,
                            MeerkatMessage::LockResponse {
                                request_id: 9005,
                                success: false,
                                ..
                            }
                        ));
                        send(
                            &mut peer,
                            &reply_to,
                            MeerkatMessage::AbortResponse {
                                request_id,
                                error: None,
                            },
                        )
                        .await;
                        if matches!(
                            outcome,
                            Outcome::AbortThenSuccess | Outcome::AbortThenWaitDie
                        ) {
                            assert!(matches!(
                                receive_reply(&mut peer).await,
                                MeerkatMessage::AbortResponse {
                                    request_id: 9002,
                                    error: None,
                                    ..
                                }
                            ));
                        }
                    }
                    MeerkatMessage::Commit {
                        request_id,
                        reply_to,
                        ..
                    } => {
                        assert!(matches!(outcome, Outcome::Success));
                        // A late abort is acknowledged without undoing the
                        // commit
                        send(
                            &mut peer,
                            &reply_to,
                            MeerkatMessage::Abort {
                                request_id: 9003,
                                txn_id: tid.clone(),
                                reply_to: address,
                            },
                        )
                        .await;
                        send(
                            &mut peer,
                            &reply_to,
                            MeerkatMessage::CommitResponse {
                                request_id,
                                success: true,
                                error: None,
                            },
                        )
                        .await;
                    }
                    other => panic!("{entry:?}: expected cleanup, got {other:?}"),
                }
                tid
            };
            let (result, observed_tid) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    (result, tid) = async { tokio::join!(driver, probe) } => (result.unwrap(), tid),
                    _ = manager.serve() => unreachable!(),
                    _ = dependency.serve() => unreachable!(),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{entry:?}/{outcome:?}: timed out"));
            // Its cleanup finishes on its own, the dependency acknowledging
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    () = manager.wait_until(|m| m.txns.is_empty()) => {}
                    _ = dependency.serve() => unreachable!(),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{entry:?}/{outcome:?}: cleanup timed out"));
            match outcome {
                Outcome::Success => result.unwrap(),
                Outcome::Rejection => assert!(
                    result
                        .as_ref()
                        .is_err_and(|e| e.to_string().contains("scripted rejection")),
                    "{entry:?}/{outcome:?}: {result:?}"
                ),
                Outcome::AbortThenSuccess | Outcome::AbortThenWaitDie => assert!(
                    matches!(result, Err(EvalError::RunningTransaction(_))),
                    "{entry:?}/{outcome:?}: {result:?}"
                ),
            }
            let expected = if matches!(
                (entry, outcome),
                (Entry::Update | Entry::Replacement, Outcome::Success)
            ) {
                10
            } else {
                0
            };
            let unlocked = |m: &Manager| {
                for service in m.services.values() {
                    assert!(service.service_lock.is_none());
                    assert!(service
                        .vars
                        .values()
                        .all(|v| matches!(v.lock, VarLock::Unlocked)));
                }
            };
            let y = manager.sym("y");
            manager.with(|m| {
                assert!(!executing(m, &observed_tid));
                assert!(m.txns.is_empty());
                if matches!(entry, Entry::Initialization) {
                    assert_eq!(
                        m.services.contains_key(&fresh),
                        matches!(outcome, Outcome::Success)
                    );
                }
                assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: expected });
                if matches!(entry, Entry::Replacement) && !matches!(outcome, Outcome::Success) {
                    assert_eq!(m.services[&s].listeners, old_listeners);
                    assert!(m.services[&s].vars.contains_key(&y));
                }
                unlocked(m);
            });
            dependency.with(|m| {
                assert!(m.txns.is_empty());
                unlocked(m);
            });
            if matches!(outcome, Outcome::Success) && !matches!(entry, Entry::Locks) {
                let reply = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::select! {
                        reply = receive_reply(&mut peer) => reply,
                        _ = manager.serve() => unreachable!(),
                    }
                })
                .await
                .unwrap();
                assert!(matches!(
                    reply,
                    MeerkatMessage::AbortResponse {
                        request_id: 9003,
                        ..
                    }
                ));
            }
        }
    }
}

#[tokio::test]
async fn failed_update_cleans_up_existing_and_initializer_participants() {
    for source in [
        "update s { var x: bool = 1; }",
        "update s { var x = a.y; var y = 1 / 0; }",
    ] {
        let mut c = Cluster::new().await;
        c.origin.import("a", &c.addresses[0]);
        let (tid, update) = c.origin.with(|m| {
            let mut imported =
                parse_string("service a { var x = 0; var y = 0; }", &mut m.interner).unwrap();
            imported.append(&mut m.unified_ast);
            m.unified_ast = imported;
            let update = parse_string(source, &mut m.interner).unwrap();
            (TxnId::new(m.node_id), update)
        });
        let driver = async {
            c.origin
                .handle_lock_request(
                    tid.clone(),
                    HashMap::from([(
                        "a".into(),
                        LockGroup {
                            service_level_lock: false,
                            reads: HashSet::from(["x".into()]),
                            writes: HashSet::new(),
                        },
                    )]),
                )
                .await
                .unwrap();
            assert!(c.origin.with(|m| m.txns.contains_key(&tid)));
            c.origin
                .apply_update(crate::runtime::update::Transaction::new_with_id(
                    tid.clone(),
                    update,
                ))
                .await
        };
        let result = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(5), driver) => result.unwrap(),
            _ = join_all(c.peers.iter_mut().map(TestNode::serve)) => unreachable!(),
        };
        let error = result.unwrap_err().to_string();
        let expected = if source.contains("bool") {
            "Static check failed"
        } else {
            "Division by zero"
        };
        assert!(error.contains(expected), "{source}: {error}");
        assert!(!c.origin.with(|m| executing(m, &tid)));
        c.assert_clean().await;
    }
}

#[tokio::test]
async fn dropping_execution_unregisters_but_does_not_release_locks() {
    let (mut node, _) = test_node("s").await;
    let [s, x] = node.syms(["s", "x"]);
    let tid = node.with(|m| TxnId::new(m.node_id));
    let execution = node.with(|m| {
        let execution = m.enter_txn(&tid);
        let key = m.begin_write(s, x, &tid).unwrap();
        m.assign(key, Value::Int { val: 10 }, &tid);
        execution
    });
    let future = async move {
        let _execution = execution;
        std::future::pending::<()>().await;
    };
    assert!(tokio::time::timeout(Duration::from_millis(1), future)
        .await
        .is_err());
    node.with(|m| {
        assert!(!executing(m, &tid));
        let value = &m.services[&s].vars[&x];
        assert!(matches!(&value.lock, VarLock::WriteLocked(holder) if holder == &tid));
        assert_eq!(value.value, Value::Int { val: 0 });
    });
}

#[tokio::test]
async fn update_aborts_before_retry_but_not_after_installation() {
    let (mut manager, _) = test_node("s").await;
    let (mut peer, address) = listening().await;
    manager.import("r", &address);
    let (updates, tid) = manager.with(|m| {
        let imported = parse_string("service r { var x = 0; }", &mut m.interner).unwrap();
        m.unified_ast.extend(imported);
        let updates = parse_string(
            "update s { var x = 7; } update r { var x = 1; }",
            &mut m.interner,
        )
        .unwrap();
        (updates, TxnId::new(m.node_id))
    });
    let probe = async {
        for attempt in 0..=1 {
            let MeerkatMessage::LockRequest {
                request_id,
                txn_id,
                reply_to,
                ..
            } = receive(&mut peer).await
            else {
                panic!("expected lock attempt")
            };
            assert_eq!(txn_id.iteration, attempt);
            let error = (attempt == 0)
                .then(|| EvalError::WaitDieAbort("test contention".into()).to_string());
            send(
                &mut peer,
                &reply_to,
                MeerkatMessage::LockResponse {
                    request_id,
                    txn_id: txn_id.clone(),
                    success: error.is_none(),
                    error,
                },
            )
            .await;
            if attempt == 0 {
                let MeerkatMessage::Abort {
                    request_id,
                    txn_id: aborted,
                    reply_to,
                } = receive(&mut peer).await
                else {
                    panic!("must abort abandoned attempt before retrying")
                };
                assert_eq!(aborted, txn_id);
                // A participant can forward our abort back to us. This old
                // attempt has already been discarded; its callback must not
                // suppress the retry or trigger a second round of aborts.
                let address = peer_address(&mut peer).await;
                send(
                    &mut peer,
                    &reply_to,
                    MeerkatMessage::Abort {
                        request_id: 9010,
                        txn_id: txn_id.clone(),
                        reply_to: address.clone(),
                    },
                )
                .await;
                assert!(matches!(
                    receive(&mut peer).await,
                    MeerkatMessage::AbortResponse {
                        request_id: 9010,
                        error: None,
                    }
                ));
                // No new reservations may arrive during abort cleanup.
                send(
                    &mut peer,
                    &reply_to,
                    MeerkatMessage::LockRequest {
                        request_id: 9011,
                        txn_id: txn_id.clone(),
                        services: HashMap::from([(
                            "s".into(),
                            LockGroup {
                                service_level_lock: true,
                                reads: HashSet::new(),
                                writes: HashSet::new(),
                            },
                        )]),
                        reply_to: address,
                    },
                )
                .await;
                assert!(matches!(
                    receive(&mut peer).await,
                    MeerkatMessage::LockResponse {
                        request_id: 9011,
                        success: false,
                        ..
                    }
                ));
                send(
                    &mut peer,
                    &reply_to,
                    MeerkatMessage::AbortResponse {
                        request_id,
                        error: None,
                    },
                )
                .await;
            }
        }
        let MeerkatMessage::UpdateServiceRequest {
            request_id,
            txn_id: Some(tid),
            reply_to,
            ..
        } = receive(&mut peer).await
        else {
            panic!("expected update forwarding after installation")
        };
        assert_eq!(tid.iteration, 1);
        send(
            &mut peer,
            &reply_to,
            MeerkatMessage::UpdateServiceResponse {
                request_id,
                error: Some("test remote update failure".into()),
            },
        )
        .await;
        let MeerkatMessage::Commit {
            request_id,
            txn_id,
            reply_to,
            ..
        } = receive(&mut peer).await
        else {
            panic!("post-installation failure must not abort")
        };
        assert_eq!(txn_id, tid);
        send(
            &mut peer,
            &reply_to,
            MeerkatMessage::CommitResponse {
                request_id,
                success: true,
                error: None,
            },
        )
        .await;
        tid
    };
    let update = crate::runtime::update::Transaction::new_with_id(tid.clone(), updates);
    let (result, retried) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(manager.apply_update(update), probe)
    })
    .await
    .expect("retry/update forwarding timed out");
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("test remote update failure"));
    let [s, x] = manager.syms(["s", "x"]);
    manager.with(|m| {
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 7 });
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert!(!executing(m, &tid));
        assert!(!executing(m, &retried));
        assert!(m.txns.is_empty());
    });
}

/// Hold an applied code update from `peer`, answered at `reply_to`, whose
/// new def `missing.x` never gets a value, until `deadline`
fn hold_update(manager: &mut Manager, request_id: u64, reply_to: String, deadline: TimerInstant) {
    let missing = (
        manager.interner.insert("missing"),
        manager.interner.insert("x"),
    );
    let stage = AdmissionStage::Completing {
        defs: vec![missing],
        deadline,
    };
    let admission = Admission {
        reply: UpdateReply::Peer(reply_to),
        stage,
    };
    manager
        .admitted_updates
        .insert(("peer".into(), request_id), admission);
}

/// An otherwise idle runtime wakes at each keepalive and at the held update's
/// exact deadline, without another network event or command to notice it.
/// The update here is the node's own, so its outcome shows when it was
/// answered
#[tokio::test(start_paused = true)]
async fn runtime_maintenance_wakes_for_idle_held_update_deadline() {
    let mut manager = Manager::default();
    let start = TimerInstant::now();
    let missing = (
        manager.interner.insert("missing"),
        manager.interner.insert("x"),
    );
    let (reply, outcome) = oneshot::channel();
    let admission = Admission {
        reply: UpdateReply::Local(reply),
        stage: AdmissionStage::Completing {
            defs: vec![missing],
            deadline: start + Duration::from_secs(12),
        },
    };
    manager
        .admitted_updates
        .insert((String::new(), 1), admission);
    let mut node = TestNode::from_manager(manager);
    let (answered, result) = node
        .run(|_| async move {
            let result = outcome.await.unwrap();
            (TimerInstant::now(), result)
        })
        .await;
    assert_eq!(answered, start + Duration::from_secs(12));
    assert!(
        matches!(&result, Err(EvalError::RuntimeError(m))
            if m.contains("has not received consistent inputs yet")),
        "{result:?}"
    );
    node.with(|m| {
        assert!(m.admitted_updates.is_empty());
        // Keepalives came at each whole interval up to the deadline, each on
        // time
        let sent = Duration::from_secs(12).as_nanos() / KEEPALIVE_INTERVAL.as_nanos();
        let sent = u32::try_from(sent).unwrap();
        assert_eq!(m.keepalive_due, start + (sent + 1) * KEEPALIVE_INTERVAL);
    });
}

/// An idle node arms no maintenance timer. A peer's update still being
/// applied arms it and is kept alive like a held one, so the peer's wait
/// survives a long application
#[tokio::test]
async fn keepalives_cover_updates_being_applied() {
    let (mut node, _) = test_node("s").await;
    let (mut peer, address) = listening().await;
    node.with(|m| {
        assert!(m.maintenance_due().is_none());
        let admission = Admission {
            reply: UpdateReply::Peer(address.0.clone()),
            stage: AdmissionStage::Applying,
        };
        m.admitted_updates.insert(("peer".into(), 7), admission);
        assert!(m.maintenance_due().is_some());
        m.keepalive_waiters();
    });
    let keepalive = tokio::time::timeout(Duration::from_secs(5), receive(&mut peer))
        .await
        .expect("no keepalive");
    assert!(matches!(
        keepalive,
        MeerkatMessage::WaitParked { request_id: 7 }
    ));
}

/// Whether the installed declarations of `service` declare `member`
fn declares(m: &Manager, service: Symbol, member: Symbol) -> bool {
    matches!(
        service_declarations(m.unified_ast()).get(&service),
        Some(Stmt::Service { decls, .. }) if decls.iter().any(|decl| decl.name() == member)
    )
}

/// A peer's request for the code update `source` to service `b`
fn update_b(request_id: u64, source: &str, reply_to: &Address) -> MeerkatMessage {
    MeerkatMessage::UpdateServiceRequest {
        request_id,
        txn_id: None,
        service_name: "b".into(),
        source: source.into(),
        reply_to: reply_to.0.clone(),
    }
}

/// As the owner of `r`, answer the read of `r.<member>` that `reply_to`
/// asked for under `request_id` with `val`
async fn answer_read(
    owner: &mut NetworkActor,
    (request_id, reply_to): (u64, &str),
    member: &str,
    val: i32,
) {
    let (value, clock) = wire_int(&mut Interner::new(), member, val, 1);
    let reply = MeerkatMessage::LookupResponse {
        code_versions: Default::default(),
        request_id,
        value,
        clock: Some(clock),
        sources: Some(vec![("r".into(), member.into())]),
    };
    send(owner, reply_to, reply).await;
}

/// As the owner of `r`, answer the read of `r.v` that `reply_to` asked for
/// under `request_id` with 2, then other reads with 10, and commit what reads
/// them, until dropped. The first `Commit` is answered only after
/// `on_commit` runs
async fn answer_v_and_commit(
    owner: &mut NetworkActor,
    request_id: u64,
    reply_to: &str,
    on_commit: impl AsyncFnOnce(&mut NetworkActor),
) {
    answer_read(owner, (request_id, reply_to), "v", 2).await;
    let mut on_commit = Some(on_commit);
    loop {
        match receive_reply(owner).await {
            MeerkatMessage::LookupRequest {
                request_id,
                member,
                reply_to,
                ..
            } => answer_read(owner, (request_id, &reply_to), &member, 10).await,
            // Subscriptions go unanswered
            MeerkatMessage::RequestUpdates { .. } => {}
            MeerkatMessage::Commit {
                request_id,
                reply_to,
                ..
            } => {
                if let Some(on_commit) = on_commit.take() {
                    on_commit(owner).await;
                }
                let reply = MeerkatMessage::CommitResponse {
                    request_id,
                    success: true,
                    error: None,
                };
                send(owner, &reply_to, reply).await;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
}

/// The RPC pump applies a peer's code update while another update's
/// initializer waits on a remote read. Each commits its declarations into
/// those installed when it commits, so the first does not erase the
/// second's: neither its declaration nor its service's defs
#[tokio::test]
async fn update_applied_during_another_keeps_its_declarations() {
    let (mut owner, owner_address) = listening().await;
    let (mut node, address) = node_importing(
        "service r { var v = 1; } service a { var x = 0; } service b { var y = 0; }",
        "r",
        &owner_address,
    )
    .await;
    let [a, z, b, w] = node.syms(["a", "z", "b", "w"]);
    let update = node
        .with(|m| parse_string("update a { var z = r.v; }", &mut m.interner))
        .unwrap();
    let update = crate::runtime::update::Transaction::new(update);
    let script = async {
        let MeerkatMessage::LookupRequest {
            request_id,
            reply_to,
            ..
        } = receive(&mut owner).await
        else {
            panic!("expected the initializer's read of `r.v`");
        };
        let request = update_b(9920, "service b { pub def w = y + 1; }", &owner_address);
        send(&mut owner, &address.0, request).await;
        let reply = receive_reply(&mut owner).await;
        assert!(
            matches!(
                reply,
                MeerkatMessage::UpdateServiceResponse {
                    request_id: 9920,
                    error: None
                }
            ),
            "{reply:?}"
        );
        answer_v_and_commit(&mut owner, request_id, &reply_to, async |_| {}).await;
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = node.apply_update(update) => result,
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_ok(), "{result:?}");
    node.with(|m| {
        assert!(declares(m, a, z));
        assert!(declares(m, b, w));
        assert!(m.services[&b].defs.contains_key(&w));
        assert_eq!(m.services[&a].vars[&z].value, Value::Int { val: 2 });
        assert_eq!(m.services[&b].vars[&w].value, Value::Int { val: 1 });
    });
}

/// Create service `c`, declared by `source`, on `node`, which imports `r`
/// from the scripted `owner`. While an initializer reads `r.v`, or while
/// the creation commits (`at_commit`), the owner asks for each code update
/// to `b` in `updates`. The creation's result and the owner's replies to the
/// updates
async fn create_c_during_updates(
    node: &mut TestNode,
    address: &Address,
    (owner, owner_address): (&mut NetworkActor, &Address),
    source: &str,
    (updates, at_commit): (&[&str], bool),
) -> (Result<(), EvalError>, Vec<MeerkatMessage>) {
    let c = node.sym("c");
    let program = node.with(|m| parse_resolved(m, source)).unwrap();
    let Some(Stmt::Service { decls, .. }) = program.into_iter().next() else {
        unreachable!()
    };
    let mut replies = Vec::new();
    let script = async {
        let MeerkatMessage::LookupRequest {
            request_id,
            reply_to,
            ..
        } = receive(owner).await
        else {
            panic!("expected the initializer's read of `r.v`");
        };
        let mut ask = async |owner: &mut NetworkActor| {
            for (id, update) in (9921..).zip(updates) {
                send(owner, &address.0, update_b(id, update, owner_address)).await;
                replies.push(receive_reply(owner).await);
            }
        };
        if at_commit {
            answer_v_and_commit(owner, request_id, &reply_to, ask).await;
        } else {
            ask(owner).await;
            answer_v_and_commit(owner, request_id, &reply_to, async |_| {}).await;
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = node.create_service(c, decls) => result,
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    (result, replies)
}

/// A code update the RPC pump applies while a service initializes sees only
/// the services installed, so one reading the new service is refused. The
/// new service's declaration is installed once it commits, alongside the
/// declarations an update installed meanwhile
#[tokio::test]
async fn update_applied_during_service_creation_sees_only_installed_services() {
    let (mut owner, owner_address) = listening().await;
    let (mut node, address) = node_importing(
        "service r { var v = 1; } service b { var y = 0; }",
        "r",
        &owner_address,
    )
    .await;
    let (result, replies) = create_c_during_updates(
        &mut node,
        &address,
        (&mut owner, &owner_address),
        "service c { var x = r.v; }",
        (
            &[
                "service b { pub def w = c.x; }",
                "service b { pub def w = y + 1; }",
            ],
            false,
        ),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(
        matches!(
            &replies[..],
            [
                MeerkatMessage::UpdateServiceResponse {
                    request_id: 9921,
                    error: Some(error)
                },
                MeerkatMessage::UpdateServiceResponse {
                    request_id: 9922,
                    error: None
                },
            ] if error.contains("Unknown identifier 'c'")
        ),
        "{replies:?}"
    );
    let [b, c, w, x] = node.syms(["b", "c", "w", "x"]);
    node.with(|m| {
        assert!(declares(m, c, x));
        assert!(declares(m, b, w));
        assert_eq!(m.services[&c].vars[&x].value, Value::Int { val: 2 });
        assert_eq!(m.services[&b].vars[&w].value, Value::Int { val: 1 });
    });
}

/// A code update applied while a service initializes or commits, which
/// cannot see the service, may change the type of a member the service's
/// declarations use without initialization reading it. Checked against the
/// declarations installed once it has committed, the service is refused and
/// discarded; the update stays
#[tokio::test]
async fn service_creation_is_refused_when_an_update_meanwhile_breaks_its_types() {
    for at_commit in [false, true] {
        let (mut owner, owner_address) = listening().await;
        let (mut node, address) = node_importing(
            "service r { var v = 1; } service b { var y = 0; }",
            "r",
            &owner_address,
        )
        .await;
        let (result, replies) = create_c_during_updates(
            &mut node,
            &address,
            (&mut owner, &owner_address),
            "service c { pub def f = fn () => b.y + 1; var z = r.v; }",
            (&["service b { var y = true; }"], at_commit),
        )
        .await;
        assert!(
            matches!(
                &replies[..],
                [MeerkatMessage::UpdateServiceResponse { error: None, .. }]
            ),
            "{replies:?}"
        );
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("Static check failed on service 'c'"),
            "{error}"
        );
        let [b, c, y] = node.syms(["b", "c", "y"]);
        node.with(|m| {
            assert!(!m.services.contains_key(&c));
            assert!(!local_service_names(m.unified_ast()).contains(&c));
            assert_eq!(m.services[&b].vars[&y].value, Value::Bool { val: true });
            assert!(m.txns.is_empty());
        });
    }
}

/// A code update applied while a service initializes may change what a
/// function the service applies reads. The service's graphs follow the
/// declarations installed once it has committed, so its def tracks what the
/// function reads now. (While it commits, the read lock initialization took
/// on the function refuses such an update.)
#[tokio::test]
async fn service_created_during_an_update_follows_what_its_functions_read_now() {
    let (mut owner, owner_address) = listening().await;
    let (mut node, address) = node_importing(
        "service r { var v = 1; } \
         service b { var y = 1; var other = 2; pub def f = fn () => y; }",
        "r",
        &owner_address,
    )
    .await;
    let (result, replies) = create_c_during_updates(
        &mut node,
        &address,
        (&mut owner, &owner_address),
        "service c { var z = r.v; pub def result = b.f(); }",
        (&["service b { pub def f = fn () => other; }"], false),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(
        matches!(
            &replies[..],
            [MeerkatMessage::UpdateServiceResponse { error: None, .. }]
        ),
        "{replies:?}"
    );
    let [b, c, other, def] = node.syms(["b", "c", "other", "result"]);
    assert_eq!(node.stored_value(c, def), Value::Int { val: 2 });
    node.execute_action(b, &[assign(other, 3)]).await.unwrap();
    assert_eq!(node.stored_value(c, def), Value::Int { val: 3 });
}

/// A code update applied while a service initializes may make a local
/// function the service applies read a remote member. The pair
/// initialization read stays the def's incorporated input, seeded for the
/// graphs the service is published with, so a local change recomputes the
/// def without waiting for the owner's first delivery
#[tokio::test]
async fn service_created_during_an_update_keeps_the_remote_pairs_it_read() {
    let (mut owner, owner_address) = listening().await;
    let (mut node, address) = node_importing(
        "service r { var v = 1; var w = 10; } service a { var x = 1; } \
         service b { var y = 0; pub def f = fn () => y; }",
        "r",
        &owner_address,
    )
    .await;
    let (result, replies) = create_c_during_updates(
        &mut node,
        &address,
        (&mut owner, &owner_address),
        "service c { var z = r.v; pub def result = b.f() + a.x; }",
        (&["service b { pub def f = fn () => r.w; }"], false),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(
        matches!(
            &replies[..],
            [MeerkatMessage::UpdateServiceResponse { error: None, .. }]
        ),
        "{replies:?}"
    );
    let [a, c, x, def] = node.syms(["a", "c", "x", "result"]);
    assert_eq!(node.stored_value(c, def), Value::Int { val: 11 });
    node.execute_action(a, &[assign(x, 5)]).await.unwrap();
    assert_eq!(node.stored_value(c, def), Value::Int { val: 15 });
}

/// A service that a failed creation set aside to replace is restored up to
/// date: here a code update applied while the replacement initialized
/// changed a member the old instance's def reads
#[tokio::test]
async fn service_restored_after_a_failed_replacement_is_recomputed() {
    let (mut owner, owner_address) = listening().await;
    let (mut node, address) = node_importing(
        "service r { var v = 1; } service b { var y = 0; } \
         service c { pub def d = b.y + 1; }",
        "r",
        &owner_address,
    )
    .await;
    let [c, d] = node.syms(["c", "d"]);
    let program = node
        .with(|m| parse_resolved(m, "service c { var z = r.v; pub def d = 0; }"))
        .unwrap();
    let Some(Stmt::Service { decls, .. }) = program.into_iter().next() else {
        unreachable!()
    };
    let script = async {
        let MeerkatMessage::LookupRequest {
            request_id,
            reply_to,
            ..
        } = receive(&mut owner).await
        else {
            panic!("expected the initializer's read of `r.v`");
        };
        let request = update_b(9923, "service b { var y = 5; }", &owner_address);
        send(&mut owner, &address.0, request).await;
        let reply = receive_reply(&mut owner).await;
        assert!(
            matches!(
                reply,
                MeerkatMessage::UpdateServiceResponse {
                    request_id: 9923,
                    error: None
                }
            ),
            "{reply:?}"
        );
        let error = MeerkatMessage::LookupError {
            request_id,
            error: "refused".into(),
        };
        send(&mut owner, &reply_to, error).await;
        loop {
            match receive_reply(&mut owner).await {
                MeerkatMessage::Abort {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let reply = MeerkatMessage::AbortResponse {
                        request_id,
                        error: None,
                    };
                    send(&mut owner, &reply_to, reply).await;
                }
                other => panic!("unexpected message: {other:?}"),
            }
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = node.create_service(c, decls) => result,
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(node.stored_value(c, d), Value::Int { val: 6 });
    node.with(|m| {
        assert!(m.services[&c].initializing.is_none());
        assert!(m.txns.is_empty());
    });
}

/// Request IDs are counters local to each peer, so two peers can send code
/// updates under the same one: each is admitted, held and answered on its
/// own. A peer repeating an ID still pending is refused, leaving the update
/// admitted under it alone
#[tokio::test]
async fn updates_from_two_peers_under_one_request_id_are_admitted_apart() {
    let (_owner, owner_address) = listening().await;
    let (mut node, _) = node_importing(
        "service r { var v = 1; } service s { var x = 0; }",
        "r",
        &owner_address,
    )
    .await;
    let (mut first, first_address) = listening().await;
    let (mut second, second_address) = listening().await;
    let queue = node.inbox();
    // Each new def waits for a first value of `r.v` its owner never sends
    let request = |peer: &str, def: &str, reply_to: &Address| NetworkEvent::MessageReceived {
        peer: peer.into(),
        msg: MeerkatMessage::UpdateServiceRequest {
            request_id: 1,
            txn_id: None,
            service_name: "s".into(),
            source: format!("service s {{ pub def {def} = r.v; }}"),
            reply_to: reply_to.0.clone(),
        },
    };
    queue.send(request("first", "d", &first_address)).unwrap();
    queue.send(request("second", "e", &second_address)).unwrap();
    queue.send(request("first", "f", &first_address)).unwrap();
    let refusal = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            reply = receive_reply(&mut first) => reply,
            _ = node.serve() => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(
            &refusal,
            MeerkatMessage::UpdateServiceResponse {
                request_id: 1,
                error: Some(error)
            } if error.contains("already pending")
        ),
        "{refusal:?}"
    );
    // Admitted at once, each is applied in a task of its own, then held
    settle(&mut node, |m| {
        m.admitted_updates
            .values()
            .all(|admission| matches!(admission.stage, AdmissionStage::Completing { .. }))
    })
    .await;
    let [s, d, e, f] = node.syms(["s", "d", "e", "f"]);
    node.with(|m| {
        let admitted: Vec<_> = m.admitted_updates.keys().cloned().collect();
        assert_eq!(admitted, [("first".into(), 1), ("second".into(), 1)]);
        assert!(m.services[&s].defs.contains_key(&d));
        assert!(m.services[&s].defs.contains_key(&e));
        assert!(!m.services[&s].defs.contains_key(&f));
        m.finish_held_updates();
        assert!(m.admitted_updates.is_empty());
    });
    for peer in [&mut first, &mut second] {
        let reply = tokio::time::timeout(Duration::from_secs(5), receive_reply(peer))
            .await
            .unwrap();
        assert!(
            matches!(
                &reply,
                MeerkatMessage::UpdateServiceResponse {
                    request_id: 1,
                    error: Some(error)
                } if error.contains("has not received consistent inputs yet")
            ),
            "{reply:?}"
        );
    }
}

/// Maintenance runs in the runtime loop while tasks wait on RPCs: a held
/// update times out while a callback's nested lock request and an unrelated
/// request both still wait for their replies
#[tokio::test]
async fn runtime_maintenance_runs_during_rpc_wait() {
    let (mut node, _) = test_node("s").await;
    let (_silent, address) = listening().await;
    let (mut child, child_address) = listening().await;
    node.import("c", &child_address);
    let queue = node.inbox();
    let tid = node.with(|m| TxnId::new(m.node_id));
    queue
        .send(reply_event(MeerkatMessage::LockRequest {
            request_id: Manager::next_request_id(),
            txn_id: tid.clone(),
            services: HashMap::from([(
                "c".into(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::new(),
                    writes: HashSet::from(["x".into()]),
                },
            )]),
            reply_to: address.0.clone(),
        }))
        .unwrap();
    let deadline = TimerInstant::now() + Duration::from_secs(2);
    node.with(|m| hold_update(m, 1, child_address.0.clone(), deadline));
    let id = Manager::next_request_id();
    let script = async {
        let MeerkatMessage::LockRequest { request_id, .. } = receive_reply(&mut child).await else {
            panic!("nested request")
        };
        assert!(
            TimerInstant::now() < deadline,
            "nested RPC started after expiry"
        );
        // Releasing the RPCs requires observing the timeout, so a completion
        // pass after LockResponse cannot satisfy this handshake.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match receive(&mut child).await {
                    MeerkatMessage::WaitParked { request_id: 1 } => {}
                    MeerkatMessage::UpdateServiceResponse {
                        request_id: 1,
                        error,
                    } => {
                        assert!(error.is_some());
                        break;
                    }
                    msg => panic!("unexpected update response: {msg:?}"),
                }
            }
        })
        .await
        .expect("held update did not expire during the nested RPC");
        queue.send(reply_event(terminal(id))).unwrap();
        queue
            .send(reply_event(MeerkatMessage::LockResponse {
                request_id,
                txn_id: tid,
                success: true,
                error: None,
            }))
            .unwrap();
    };
    let waiter = node.run(move |mut h| async move { await_silent(&mut h, &address, id).await });
    let (reply, ()) = tokio::join!(waiter, script);
    let reply = reply.unwrap();
    assert!(matches!(
        reply,
        MeerkatMessage::LookupError { request_id, .. } if request_id == id
    ));
    assert!(node.with(|m| m.admitted_updates.is_empty()));
}

/// A reply already routed to its waiter wins over the network's closure,
/// which the runtime remembers: later requests fail at once, whether the
/// closure was handled before the routed reply was taken or after. Local
/// commands still run
#[tokio::test]
async fn runtime_remembers_network_closure_without_stopping_local_commands() {
    use crate::runtime::driver::Command;
    for drain_first in [false, true] {
        let (net, _) = listening().await;
        let (_remote, address) = listening().await;
        let mut manager = Manager {
            network: Some(net),
            ..Manager::default()
        };
        let (sender, receiver) = mpsc::unbounded_channel();
        manager.network.as_mut().unwrap().event_rx = receiver;
        drop(sender);
        let mut runtime = Runtime::new(manager);
        let (tx, mailbox) = mpsc::unbounded_channel();
        tx.send(Ok(terminal(9991))).unwrap();
        let wait = ReplyWait {
            request_id: 9991,
            tid: None,
            shutdown_deadline: None,
            mailbox,
            deadline: TimerInstant::now() + Duration::from_secs(60),
            timeout_msg: "unexpected timeout".into(),
        };
        if drain_first {
            let mut h = runtime.fork();
            runtime
                .serve_until(async move {
                    while !h.with(|m| m.network_closed) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await;
        }
        let mut h = runtime.fork();
        let reply = runtime
            .serve_until(async move { h.reply(wait).await })
            .await;
        assert!(matches!(
            reply.unwrap(),
            MeerkatMessage::LookupError {
                request_id: 9991,
                ..
            }
        ));
        for id in [9992, 9993] {
            let (mut h, address) = (runtime.fork(), address.clone());
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                runtime.serve_until(async move { await_silent(&mut h, &address, id).await }),
            )
            .await
            .expect("forgot network closure");
            assert!(
                matches!(&result, Err(EvalError::LocalDispatchFailed(message))
                if message == "The network layer shut down"),
                "{result:?}"
            );
        }
        assert!(runtime.with(|m| m.network_closed && m.pending_replies.is_empty()));
        let handle = runtime.handle();
        let result = handle
            .submit(
                0,
                Command::Statements {
                    service: Symbol::empty(),
                    statements: vec![],
                },
            )
            .unwrap();
        handle.stop().unwrap();
        runtime.run().await;
        assert!(result.await.unwrap().is_ok());
    }
}

/// A reply queued ahead of many commands reaches its waiter, though the
/// runtime loop starts a task for each of those commands: a busy inbox does
/// not starve a waiting task, and every command still finishes
#[tokio::test]
async fn reply_queued_ahead_of_many_commands_reaches_its_waiter() {
    use crate::runtime::driver::Command;
    let (mut node, _) = test_node("s").await;
    let (_remote, address) = listening().await;
    let id = Manager::next_request_id();
    let wait = register_silent(&mut node, &address, id);
    node.inbox().send(reply_event(terminal(id))).unwrap();
    let handle = node.handle();
    let mut results: Vec<_> = (0..1000)
        .map(|_| {
            let statements = Command::Statements {
                service: Symbol::empty(),
                statements: vec![],
            };
            handle.submit(0, statements).unwrap()
        })
        .collect();
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        node.run(|mut h| async move { h.reply(wait).await }),
    )
    .await
    .expect("the waiter starved")
    .unwrap();
    assert!(matches!(
        reply,
        MeerkatMessage::LookupError { request_id, .. } if request_id == id
    ));
    // It resumed while the backlog was still running
    assert!(
        matches!(
            results.last_mut().unwrap().try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "the waiter resumed only after the backlog"
    );
    let results = tokio::time::timeout(
        Duration::from_secs(5),
        serving(&mut node, join_all(results)),
    )
    .await
    .expect("the commands did not finish");
    assert!(results.into_iter().all(|result| result.unwrap().is_ok()));
}

/// Shutdown's absolute deadline applies even while keepalives keep the RPC's
/// ordinary inactivity deadline moving, and the request that times out
/// removes its registration
#[tokio::test]
async fn shutdown_deadline_bounds_rpc_keepalives_and_preserves_cleanup() {
    let (mut node, _) = test_node("a").await;
    let (_silent, address) = listening().await;
    let queue = node.inbox();
    tokio::time::pause();
    let start = TimerInstant::now();
    node.with(|m| m.shutdown_deadline = Some(start + REPLY_TIMEOUT));
    let id = Manager::next_request_id();
    let send = async {
        for _ in 0..4 {
            tokio::time::sleep(KEEPALIVE_INTERVAL).await;
            queue
                .send(reply_event(MeerkatMessage::WaitParked { request_id: id }))
                .unwrap();
        }
    };
    let wait = node.run(move |mut h| async move {
        let result = await_silent(&mut h, &address, id).await;
        let cleaned = h.with(|m| m.pending_replies.is_empty());
        (result, TimerInstant::now(), cleaned)
    });
    let ((result, at, cleaned), ()) = tokio::join!(wait, send);
    assert!(result.is_err());
    assert!(at >= start + REPLY_TIMEOUT);
    assert!(at < start + REPLY_TIMEOUT + Duration::from_millis(10));
    assert!(cleaned);
}

/// A reply already received wins even after the shutdown deadline: a node
/// shutting down must not turn an acknowledged commit into a failure. Without
/// one, the expired deadline ends the wait at once, keepalive or not.
#[tokio::test]
async fn received_reply_wins_over_an_expired_shutdown_deadline() {
    let (tx, mailbox) = mpsc::unbounded_channel();
    tx.send(Ok(MeerkatMessage::CommitResponse {
        request_id: 1,
        success: true,
        error: None,
    }))
    .unwrap();
    let mut wait = ReplyWait {
        request_id: 1,
        tid: None,
        mailbox,
        deadline: TimerInstant::now() + REPLY_TIMEOUT,
        timeout_msg: "timed out".into(),
        shutdown_deadline: Some(TimerInstant::now() - Duration::from_millis(1)),
    };
    assert!(matches!(
        wait.reply().await,
        Ok(MeerkatMessage::CommitResponse { success: true, .. })
    ));
    tx.send(Ok(MeerkatMessage::WaitParked { request_id: 1 }))
        .unwrap();
    assert!(matches!(
        wait.reply().await,
        Err(EvalError::LocalDispatchFailed(message)) if message == "The node is shutting down"
    ));
}

/// A held code update whose own deadline lies beyond the shutdown deadline is
/// still answered before the network closes, as at its own deadline: here,
/// with the error that it committed without its first values.
#[tokio::test]
async fn shutdown_answers_held_updates_before_closing() {
    let (mut runtime, _) = runtime_with("service s { var x = 0; var y = 0; }").await;
    let (mut peer, address) = listening().await;
    runtime.with(|m| {
        hold_update(
            m,
            31,
            address.0.clone(),
            TimerInstant::now() + 10 * REPLY_TIMEOUT,
        )
    });
    runtime.handle().stop().unwrap();
    tokio::time::pause();
    let mut run = Box::pin(runtime.run());
    assert!(futures::poll!(run.as_mut()).is_pending());
    tokio::time::advance(REPLY_TIMEOUT).await;
    tokio::time::resume();
    run.await;
    let reply = tokio::time::timeout(Duration::from_secs(2), receive_reply(&mut peer))
        .await
        .expect("the held update went unanswered");
    assert!(
        matches!(&reply, MeerkatMessage::UpdateServiceResponse { request_id: 31, error: Some(error) }
            if error.contains("has not received consistent inputs yet")),
        "{reply:?}"
    );
}

/// A nested lock request that fails, here when a remote owner refuses it,
/// leaves its transaction to the outer execution: a callback's locks stay,
/// and so do the locks and participants the failed request added. The
/// transaction's abort releases them all, reaching every participant
#[tokio::test]
async fn failed_nested_request_preserves_callback_acquisitions() {
    let (mut node, address) = TestNode::listening(
        "service s { var x = 0; var y = 0; var z = 0; } service held { var x = 0; }",
    )
    .await;
    let (mut dependency, dependency_addr) = test_node("dependency").await;
    let (mut peer, peer_addr) = listening().await;
    node.import("dependency", &dependency_addr);
    node.import("r", &peer_addr);
    let [s, x, y, z, held] = node.syms(["s", "x", "y", "z", "held"]);
    let tid = node.with(|m| TxnId::new(m.node_id));
    let execution = node.with(|m| {
        let execution = m.enter_txn(&tid);
        let key = m.begin_write(s, x, &tid).unwrap();
        m.assign(key, Value::Int { val: 1 }, &tid);
        execution
    });
    let group = |service: &str, member: &str| {
        HashMap::from([(
            service.into(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::from([member.into()]),
                writes: HashSet::new(),
            },
        )])
    };
    let mut callback = group("s", "y");
    callback.extend(group("dependency", "x"));
    callback.insert(
        "held".into(),
        LockGroup {
            service_level_lock: true,
            reads: HashSet::new(),
            writes: HashSet::new(),
        },
    );
    let mut request = group("r", "x");
    request.extend(group("s", "z"));
    let script = async {
        let MeerkatMessage::LockRequest {
            request_id, txn_id, ..
        } = receive(&mut peer).await
        else {
            panic!("expected remote lock request");
        };
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LockRequest {
                request_id: 9900,
                txn_id: txn_id.clone(),
                services: callback,
                reply_to: peer_addr.0.clone(),
            },
        )
        .await;
        assert!(matches!(
            receive_reply(&mut peer).await,
            MeerkatMessage::LockResponse {
                request_id: 9900,
                success: true,
                ..
            }
        ));
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LockResponse {
                request_id,
                txn_id,
                success: false,
                error: Some("scripted rejection".into()),
            },
        )
        .await;
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = node.handle_lock_request(tid.clone(), request) => result,
            _ = script => unreachable!(),
            _ = dependency.serve() => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_err());
    node.with(|m| {
        assert!(m.services[&s].vars[&x].lock.is_held_by(&tid));
        assert!(
            m.services[&s].vars[&y].lock.is_held_by(&tid),
            "successful callback's lock was released by another request's failure"
        );
        assert!(m.services[&s].vars[&z].lock.is_held_by(&tid));
        assert_eq!(m.services[&held].service_lock.as_ref(), Some(&tid));
        assert_eq!(m.txns[&tid].state, TxnState::Active);
        assert_eq!(
            m.txn(&tid).participants,
            HashSet::from([dependency_addr.clone(), Address::new(&peer_addr.0)])
        );
    });
    assert!(dependency.with(|m| m.txns.contains_key(&tid)));
    drop(execution);
    let answer_aborts = async {
        loop {
            if let MeerkatMessage::Abort {
                request_id,
                reply_to,
                ..
            } = receive(&mut peer).await
            {
                let response = MeerkatMessage::AbortResponse {
                    request_id,
                    error: None,
                };
                send(&mut peer, &reply_to, response).await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            r = node.abort_participant(&tid) => r.unwrap(),
            _ = dependency.serve() => unreachable!(),
            _ = answer_aborts => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(dependency.with(|m| m.txns.is_empty()));
    node.with(|m| {
        assert!(m.txns.is_empty());
        for member in [x, y, z] {
            assert!(matches!(
                m.services[&s].vars[&member].lock,
                VarLock::Unlocked
            ));
        }
        assert!(m.services[&held].service_lock.is_none());
    });
}

/// A callback can be granted a lock that the request it interrupted acquired.
/// If that request then fails, the lock stays for the transaction's owner
#[tokio::test]
async fn failed_request_keeps_a_lock_a_callback_reused() {
    let (mut node, address) = TestNode::listening("service s { var z = 0; }").await;
    let (mut peer, peer_addr) = listening().await;
    node.import("r", &peer_addr);
    let [s, z] = node.syms(["s", "z"]);
    let tid = node.with(|m| TxnId::new(m.node_id));
    let execution = node.with(|m| m.enter_txn(&tid));
    let group = |service: &str, member: &str| {
        HashMap::from([(
            service.into(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::from([member.into()]),
                writes: HashSet::new(),
            },
        )])
    };
    let mut request = group("r", "x");
    request.extend(group("s", "z"));
    let script = async {
        let MeerkatMessage::LockRequest {
            request_id, txn_id, ..
        } = receive(&mut peer).await
        else {
            panic!("expected remote lock request");
        };
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LockRequest {
                request_id: 9905,
                txn_id: txn_id.clone(),
                services: group("s", "z"),
                reply_to: peer_addr.0.clone(),
            },
        )
        .await;
        assert!(matches!(
            receive_reply(&mut peer).await,
            MeerkatMessage::LockResponse {
                request_id: 9905,
                success: true,
                ..
            }
        ));
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LockResponse {
                request_id,
                txn_id,
                success: false,
                error: Some("scripted rejection".into()),
            },
        )
        .await;
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = node.handle_lock_request(tid.clone(), request) => result,
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_err());
    node.with(|m| {
        assert!(
            m.services[&s].vars[&z].lock.is_held_by(&tid),
            "the callback was granted `s.z`, but the failed request released it"
        );
        m.release_all_locks(&tid);
        m.leave_and_remove_txn(&tid, execution);
        assert!(m.txns.is_empty());
        assert!(matches!(m.services[&s].vars[&z].lock, VarLock::Unlocked));
    });
}

/// A lock request dropped while it waits, as when its task is dropped with
/// the runtime, leaves no execution registered
#[tokio::test]
async fn dropped_lock_request_leaves_no_active_execution() {
    let (mut node, _) = test_node("s").await;
    let (_peer, peer_addr) = listening().await;
    node.import("r", &peer_addr);
    let tid = node.with(|m| TxnId::new(m.node_id));
    let services = HashMap::from([(
        "r".into(),
        LockGroup {
            service_level_lock: false,
            reads: HashSet::from(["x".into()]),
            writes: HashSet::new(),
        },
    )]);
    let executing = node
        .run(|mut h| async move {
            let mut request = Box::pin(h.handle_lock_request(tid.clone(), services));
            assert!(futures::poll!(request.as_mut()).is_pending());
            drop(request);
            h.with(|m| executing(m, &tid))
        })
        .await;
    assert!(
        !executing,
        "dropped execution is still registered as active"
    );
}

/// An update under the ID of a transaction executing here is refused before
/// it reads or installs anything, so the outer execution keeps its locks and
/// buffered writes, and no value read from those writes is installed
#[tokio::test]
async fn nested_update_is_refused_and_preserves_outer_state() {
    for source in [
        "service t { var y = s.x; }",
        "service t { var y = 1; }",
        "service s { var x = 2; }",
        "service s { var fresh = 3; }",
        "service t { var y = 1 / 0; }",
    ] {
        let (mut node, _) =
            TestNode::listening("service s { var x = 0; } service t { var y = 0; }").await;
        let [s, x, t, y, fresh] = node.syms(["s", "x", "t", "y", "fresh"]);
        let tid = node.with(|m| TxnId::new(m.node_id));
        let (execution, sid, update) = node.with(|m| {
            let execution = m.enter_txn(&tid);
            let key = m.begin_write(s, x, &tid).unwrap();
            m.assign(key, Value::Int { val: 1 }, &tid);
            m.acquire_service_lock(s, &tid).unwrap();
            let sid = m.service_net_id_for_name(s);
            m.txn_mut(&tid).service_locked.insert(sid.clone());
            let update = parse_string(source, &mut m.interner).unwrap();
            (execution, sid, update)
        });
        let result = node
            .apply_update(crate::runtime::update::Transaction::new_with_id(
                tid.clone(),
                update,
            ))
            .await;
        assert!(
            matches!(result, Err(EvalError::RunningTransaction(_))),
            "{source}: {result:?}"
        );
        node.with(|m| {
            assert_eq!(m.services[&t].vars[&y].value, Value::Int { val: 0 });
            assert!(!m.services[&s].vars.contains_key(&fresh));
            assert!(m.services[&s].vars[&x].lock.is_held_by(&tid));
            assert_eq!(m.services[&s].service_lock.as_ref(), Some(&tid));
            assert_eq!(m.txns[&tid].state, TxnState::Active);
            assert_eq!(m.txns[&tid].active_execs(), 1);
            assert_eq!(
                m.txn(&tid).written[&(sid, x)],
                BufferedWrite::Set(Value::Int { val: 1 })
            );
            m.release_all_locks(&tid);
            m.leave_and_remove_txn(&tid, execution);
            assert!(m.txns.is_empty());
        });
    }
}

/// A commit has already selected its participants. Requests arriving in its
/// RPC pump must not add work that will miss that decision.
#[tokio::test]
async fn committing_transaction_refuses_callbacks() {
    let (mut manager, address) = test_node("s").await;
    let (mut peer, peer_addr) = listening().await;
    let [s, x, y] = manager.syms(["s", "x", "y"]);
    let tid = manager.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        let key = m.begin_write(s, x, &tid).unwrap();
        m.assign(key, Value::Int { val: 1 }, &tid);
        m.txn_mut(&tid).participants.insert(peer_addr.clone());
        drop(execution);
        tid
    });
    let script = async {
        let MeerkatMessage::Commit {
            request_id, txn_id, ..
        } = receive(&mut peer).await
        else {
            panic!("expected commit");
        };
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LockRequest {
                request_id: 9901,
                txn_id: txn_id.clone(),
                reply_to: peer_addr.0.clone(),
                services: HashMap::from([(
                    "s".into(),
                    LockGroup {
                        service_level_lock: false,
                        reads: HashSet::new(),
                        writes: HashSet::from(["y".into()]),
                    },
                )]),
            },
        )
        .await;
        assert!(matches!(
            receive(&mut peer).await,
            MeerkatMessage::LockResponse {
                request_id: 9901,
                success: false,
                ..
            }
        ));
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::UpdateServiceRequest {
                request_id: 9902,
                txn_id: Some(txn_id.clone()),
                service_name: "s".into(),
                source: "service s { var y = 2; }".into(),
                reply_to: peer_addr.0.clone(),
            },
        )
        .await;
        assert!(matches!(
            receive(&mut peer).await,
            MeerkatMessage::UpdateServiceResponse {
                request_id: 9902,
                error: Some(_),
                ..
            }
        ));
        // Deferred until after the commit, these would start a new
        // participant under the committed ID
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LookupRequest {
                request_id: 9903,
                service: "s".into(),
                member: "y".into(),
                reply_to: peer_addr.0.clone(),
                txn_id: Some(txn_id.clone()),
            },
        )
        .await;
        assert!(matches!(
            receive(&mut peer).await,
            MeerkatMessage::LookupError {
                request_id: 9903,
                ..
            }
        ));
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::ActionRequest {
                request_id: 9904,
                service: "s".into(),
                stmts: Vec::new(),
                env: Vec::new(),
                reply_to: peer_addr.0.clone(),
                txn_id: Some(txn_id),
            },
        )
        .await;
        assert!(matches!(
            receive(&mut peer).await,
            MeerkatMessage::ActionResponse {
                request_id: 9904,
                success: false,
                ..
            }
        ));
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::CommitResponse {
                request_id,
                success: true,
                error: None,
            },
        )
        .await;
        std::future::pending::<()>().await;
    };
    let clock = VClock::from([((s, x), 1)]);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = manager.commit_participant(&tid, &clock) => result.unwrap(),
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    manager.with(|m| {
        assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 1 });
        assert_eq!(m.services[&s].vars[&y].value, Value::Int { val: 0 });
        assert!(m.txns.is_empty());
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert!(matches!(m.services[&s].vars[&y].lock, VarLock::Unlocked));
    });
}

/// A peer's abort of an idle participant with a participant of its own is
/// forwarded once by the runtime, its requester kept alive meanwhile, and
/// acknowledged once that forwarding is.
/// Until then, the entry stays `Aborted`, with the forwarding as its only
/// execution: a racing `Commit` is refused, and a repeated `Abort` is
/// acknowledged at once without forwarding again. The entry is then removed
#[tokio::test]
async fn abort_forwarding_keeps_the_entry_aborted_until_acknowledged() {
    let (mut node, address) = test_node("s").await;
    let (mut below, below_addr) = listening().await;
    let (mut above, above_addr) = listening().await;
    let tid = node.with(|m| {
        let tid = TxnId::new(m.node_id);
        let execution = m.enter_txn(&tid);
        m.txn_mut(&tid).participants.insert(below_addr.clone());
        drop(execution);
        tid
    });
    let abort = |request_id| MeerkatMessage::Abort {
        request_id,
        txn_id: tid.clone(),
        reply_to: above_addr.0.clone(),
    };
    send(&mut above, &address.0, abort(9020)).await;
    let forwarded = tokio::time::timeout(
        Duration::from_secs(5),
        serving(&mut node, receive(&mut below)),
    )
    .await
    .expect("the abort was not forwarded");
    let MeerkatMessage::Abort {
        request_id,
        reply_to,
        txn_id,
    } = forwarded
    else {
        panic!("expected the forwarded abort, got {forwarded:?}")
    };
    assert_eq!(txn_id, tid);
    node.with(|m| {
        assert_eq!(m.txns[&tid].state, TxnState::Aborted);
        assert_eq!(m.txns[&tid].active_execs(), 1);
        // Kept alive while it forwards
        assert!(m.served.contains(&(above_addr.0.clone(), 9020)));
    });
    let commit = MeerkatMessage::Commit {
        code_history: Default::default(),
        request_id: 9021,
        txn_id: tid.clone(),
        reply_to: above_addr.0.clone(),
        clock: Vec::new(),
    };
    let reply = ask(&mut above, &address, commit, [&mut node]).await;
    assert!(
        matches!(
            reply,
            MeerkatMessage::CommitResponse {
                request_id: 9021,
                success: false,
                ..
            }
        ),
        "{reply:?}"
    );
    let reply = ask(&mut above, &address, abort(9022), [&mut node]).await;
    assert!(
        matches!(
            reply,
            MeerkatMessage::AbortResponse {
                request_id: 9022,
                error: None,
                ..
            }
        ),
        "{reply:?}"
    );
    send(
        &mut below,
        &reply_to,
        MeerkatMessage::AbortResponse {
            request_id,
            error: None,
        },
    )
    .await;
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        serving(&mut node, receive_reply(&mut above)),
    )
    .await
    .expect("the abort was not acknowledged");
    assert!(
        matches!(
            reply,
            MeerkatMessage::AbortResponse {
                request_id: 9020,
                error: None,
                ..
            }
        ),
        "{reply:?}"
    );
    settle(&mut node, |m| m.txns.is_empty() && m.served.is_empty()).await;
    let more = tokio::time::timeout(
        Duration::from_millis(200),
        serving(&mut node, receive(&mut below)),
    )
    .await;
    assert!(more.is_err(), "the abort was forwarded again: {more:?}");
}

#[tokio::test]
async fn non_active_participant_refuses_reads_and_actions() {
    for state in [TxnState::Committing, TxnState::Aborted] {
        let (mut manager, _) = test_node("s").await;
        let [s, x] = manager.syms(["s", "x"]);
        let tid = manager.with(|m| {
            let tid = TxnId::new(m.node_id);
            let execution = m.enter_txn(&tid);
            m.txns.get_mut(&tid).unwrap().state = state;
            drop(execution);
            tid
        });

        assert!(matches!(
            manager.remote_read_participant(s, x, tid.clone()).await,
            Err(EvalError::RunningTransaction(_))
        ));
        assert!(matches!(
            manager
                .execute_action_participant(s, &[assign(x, 7)], &[], tid.clone())
                .await,
            Err(EvalError::RunningTransaction(_))
        ));
        manager.with(|m| {
            assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
            assert_eq!(m.txns[&tid].state, state);
            assert_eq!(m.txns[&tid].active_execs(), 0);
            assert!(m.txn(&tid).written.is_empty());
        });
    }
}

/// The owner of `r`, whose `y` reads `s.x`, locks `s.x` at the updating node
/// when locking `r.y`: once for the update's lock group and again, under the
/// same ID, when applying the forwarded code. By then the updating node is
/// committing and must grant the lock it already holds, as before #350. Once
/// commit recipients are fixed, neither reuse nor new reservations may join.
#[tokio::test]
async fn forwarded_update_closes_lock_admission_before_committing_participants() {
    let (mut manager, address) = TestNode::listening("service s { var x = 0; }").await;
    let (mut peer, peer_addr) = listening().await;
    let (mut late, late_addr) = test_node("late").await;
    manager.import("late", &late_addr);
    let [s, x] = manager.syms(["s", "x"]);
    manager.import("r", &peer_addr);
    let update = manager.with(|m| {
        let mut declared = parse_resolved(m, "service r { pub def y = s.x; }").unwrap();
        declared.append(&mut m.unified_ast);
        m.unified_ast = declared;
        parse_string("update r { pub def y = 1; }", &mut m.interner).unwrap()
    });
    let update = crate::runtime::update::Transaction::new(update);
    let lock_input =
        |request_id, txn_id: &TxnId, service: &str, member: &str| MeerkatMessage::LockRequest {
            request_id,
            txn_id: txn_id.clone(),
            services: HashMap::from([(
                service.into(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::from([member.into()]),
                    writes: HashSet::new(),
                },
            )]),
            reply_to: peer_addr.0.clone(),
        };
    let script = async {
        let MeerkatMessage::LockRequest {
            request_id, txn_id, ..
        } = receive_reply(&mut peer).await
        else {
            panic!("expected the lock group's request for `r`");
        };
        send(&mut peer, &address.0, lock_input(9910, &txn_id, "s", "x")).await;
        assert!(matches!(
            receive_reply(&mut peer).await,
            MeerkatMessage::LockResponse {
                request_id: 9910,
                success: true,
                ..
            }
        ));
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::LockResponse {
                request_id,
                txn_id: txn_id.clone(),
                success: true,
                error: None,
            },
        )
        .await;
        let MeerkatMessage::UpdateServiceRequest { request_id, .. } =
            receive_reply(&mut peer).await
        else {
            panic!("expected the forwarded update");
        };
        send(&mut peer, &address.0, lock_input(9911, &txn_id, "s", "x")).await;
        let reply = receive_reply(&mut peer).await;
        assert!(
            matches!(
                reply,
                MeerkatMessage::LockResponse {
                    request_id: 9911,
                    success: true,
                    ..
                }
            ),
            "{reply:?}"
        );
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::UpdateServiceResponse {
                request_id,
                error: None,
            },
        )
        .await;
        let MeerkatMessage::Commit { request_id, .. } = receive_reply(&mut peer).await else {
            panic!("expected the participant commit");
        };
        // The originator still holds its execution guard here. It must
        // refuse both reuse and a new peer that would miss the commit list.
        for (id, service) in [(9912, "late"), (9913, "s")] {
            send(&mut peer, &address.0, lock_input(id, &txn_id, service, "x")).await;
            assert!(matches!(
                receive_reply(&mut peer).await,
                MeerkatMessage::LockResponse { request_id, success: false, .. }
                    if request_id == id
            ));
        }
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::CommitResponse {
                request_id,
                success: true,
                error: None,
            },
        )
        .await;
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = manager.apply_update(update) => result,
            _ = script => unreachable!(),
            _ = late.serve() => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_ok(), "{result:?}");
    manager.with(|m| {
        assert!(m.txns.is_empty());
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
    });
    let [late_service, late_x] = late.syms(["late", "x"]);
    late.with(|m| {
        assert!(m.txns.is_empty());
        assert!(matches!(
            m.services[&late_service].vars[&late_x].lock,
            VarLock::Unlocked
        ));
    });
}

/// A send failure for a request's message fails that request at once with
/// the transport's error. One for another message, a request's or one no
/// request awaits, leaves other requests waiting (#367)
#[tokio::test]
async fn send_failure_fails_only_the_request_it_carried() {
    let (mut node, _) = test_node("s").await;
    let carried = Manager::next_request_id();
    let other = Manager::next_request_id();
    let (carried_tx, mut carried_rx) = mpsc::unbounded_channel();
    let (other_tx, mut other_rx) = mpsc::unbounded_channel();
    node.with(|m| {
        for (request_id, mailbox, msg_id) in [
            (carried, carried_tx, u64::MAX),
            (other, other_tx, u64::MAX - 1),
        ] {
            let pending = Pending {
                tid: None,
                mailbox,
                msg_id: Some(MessageId(msg_id)),
            };
            m.pending_replies.insert(request_id, pending);
        }
    });
    node.inbox()
        .send(NetworkEvent::SendFailed {
            msg_id: MessageId(u64::MAX - 2),
            error: SendError::ConnectionLost("reset by peer".into()),
        })
        .unwrap();
    drain(&mut node).await;
    assert!(carried_rx.try_recv().is_err() && other_rx.try_recv().is_err());
    node.with(|m| {
        assert!(m.pending_replies.contains_key(&carried) && m.pending_replies.contains_key(&other))
    });
    node.inbox()
        .send(NetworkEvent::SendFailed {
            msg_id: MessageId(u64::MAX),
            error: SendError::ConnectionLost("reset by peer".into()),
        })
        .unwrap();
    settle(&mut node, |m| !m.pending_replies.contains_key(&carried)).await;
    let error = carried_rx.try_recv().unwrap().unwrap_err();
    assert!(
        error.to_string().contains("Failed to send request")
            && error.to_string().contains("reset by peer"),
        "{error}"
    );
    assert!(other_rx.try_recv().is_err());
    node.with(|m| assert!(m.pending_replies.contains_key(&other)));
}

/// Reading a member of a service whose node is gone fails as soon as the dial
/// does, with the transport's error, and so does the abort that follows. Both
/// used to wait out `REPLY_TIMEOUT` (#367)
#[tokio::test]
async fn unreachable_owner_fails_fast_with_the_transport_error() {
    // A dialable address with nothing listening behind it any more
    let (gone, address) = listening().await;
    drop(gone);
    let (mut node, _) = node_importing(
        "service r { var x = 0; } service s { var y = 0; }",
        "r",
        &address,
    )
    .await;
    let s = node.sym("s");
    let read = parse_action(&mut node, "s", "y = r.x;");
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(REPLY_TIMEOUT, node.execute_action(s, &read))
        .await
        .expect("the read waited out REPLY_TIMEOUT")
        .expect_err("the owner is unreachable");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    assert!(
        error.to_string().contains("Failed to send request")
            && error.to_string().contains("Outgoing connection failed"),
        "{error}"
    );
    node.with(|m| assert!(m.pending_replies.is_empty() && m.txns.is_empty()));
}
