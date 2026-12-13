//! Real managers and real TCP dispatch, including recursive abort forwarding.
use super::*;
use crate::net::{ClockEntry, NetworkCommand, NetworkReply};
use crate::runtime::testing::{inbox, listening, TestNode};
use crate::runtime::txn::VarLock;
use crate::runtime::{parser::parse_string, Node};
use futures::future::join_all;
use tokio::sync::{mpsc, oneshot};

async fn node(name: &str) -> (Manager, Address) {
    node_with(&format!("service {name} {{ var x = 0; var y = 0; }}")).await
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

async fn node_with(source: &str) -> (Manager, Address) {
    let (net, addr) = listening().await;
    let mut node = Node::new();
    node.unified_ast = parse_string(source, &mut node.interner).unwrap();
    node.static_checks().unwrap();
    let ast = node.unified_ast.clone();
    let manager = node
        .on_manager_startup(true, Some(net), HashMap::new(), &ast)
        .await
        .unwrap();
    (manager, addr)
}

/// A node running service `name`, with vars `x` and `y`, listening
async fn test_node(name: &str) -> (TestNode, Address) {
    TestNode::listening(&format!("service {name} {{ var x = 0; var y = 0; }}")).await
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

    async fn assert_clean(&mut self) {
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

async fn serve(manager: &mut Manager) {
    loop {
        manager.serve_network_events().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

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
        let start = std::time::Instant::now();
        let error = c.run(&stmts).await.unwrap_err();
        assert!(
            matches!(error, EvalError::RunningTransaction(_)),
            "{shape}: {error}"
        );
        assert!(
            error.to_string().contains("read-back"),
            "original diagnostic lost: {error}"
        );
        eprintln!("{shape}: {:?}: {error}", start.elapsed());
        c.assert_clean().await;
    }
}

/// `reader` imports `service` on `owner` at `address`
fn import(reader: &mut Manager, service: &str, address: &Address) {
    let symbol = reader.interner.insert(service);
    reader
        .remote_services
        .insert(symbol, Address::new(format!("{}/{service}", address.0)));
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

fn parse_action(node: &mut TestNode, body: &str) -> Vec<ActionStmt> {
    let source = format!("service tmp {{ pub def a = action {{ {body} }}; }}");
    let ast = node
        .with(|m| parse_string(&source, &mut m.interner))
        .unwrap();
    let Stmt::Service { decls, .. } = &ast[0] else {
        unreachable!()
    };
    let Decl::DefDecl {
        val: Expr::Action(stmts),
        ..
    } = &decls[0]
    else {
        unreachable!()
    };
    stmts.clone()
}

/// With compute-on-read, reading a peer's def over a member of the reader is
/// a read-back into the reader's running transaction: it fails promptly with
/// the named error, and both nodes clean up
#[tokio::test]
async fn def_over_the_reader_is_rejected_as_a_read_back() {
    let (mut a, a_address) = TestNode::listening("service a { var x = 0; }").await;
    let (mut b, b_address) = node_importing(
        "service a { var x = 0; } service e { pub def d = a.x + 1; }",
        "a",
        &a_address,
    )
    .await;
    a.import("e", &b_address);
    let stmts = parse_action(&mut a, "assert(e.d == 1);");
    let error = run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap_err();
    assert!(
        matches!(&error, EvalError::RunningTransaction(m) if m.contains("read-back")),
        "{error}"
    );
    assert!(b.with(|b| b.txns.is_empty()));
    let [a_svc, x] = a.syms(["a", "x"]);
    a.with(|a| {
        assert!(a.txns.is_empty());
        assert!(matches!(
            a.services[&a_svc].vars[&x].lock,
            VarLock::Unlocked
        ));
    });
    let write = parse_action(&mut a, "x = 1;");
    run_with(&mut a, "a", &write, [&mut b]).await.unwrap();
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
    let write = parse_action(&mut b, "u = 4;");
    b.execute_action(e, &write).await.unwrap();
    a.import("e", &b_address);
    let [a_svc, x, e, u] = a.syms(["a", "x", "e", "u"]);

    let stmts = parse_action(&mut a, "x = e.d + 1;");
    run_with(&mut a, "a", &stmts, [&mut b]).await.unwrap();
    a.with(|a| {
        let state = &a.services[&a_svc].vars[&x];
        assert_eq!(state.value, Value::Int { val: 6 });
        assert_eq!(state.vector_clock.get(&(e, u)), Some(&1));
    });

    let mut stmts = vec![remote_do(&b_address, "e", parse_action(&mut a, "u = 9;"))];
    stmts.extend(parse_action(&mut a, "x = e.d;"));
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
        let write = parse_action(&mut b, body);
        b.execute_action(e, &write).await.unwrap();
    }
    let (mut a, _) = TestNode::listening("service a { var x = 0; }").await;
    a.import("e", &b_address);
    let stmts = parse_action(&mut a, "x = e.d;");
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
    for attached in [false, true] {
        check_initialization_delivery(attached).await;
    }
}

async fn check_initialization_delivery(attach_runtime: bool) {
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
    if attach_runtime {
        m.attach_runtime();
    }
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
                        MeerkatMessage::AbortResponse { request_id },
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
    let ast = m.with(|m| parse_string(source, &mut m.interner)).unwrap();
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
    let mut stmts = parse_action(&mut a, "let z0 = z; keep = 3;");
    stmts.push(remote_do(&b_address, "e", parse_action(&mut a, "u = 9;")));
    stmts.extend(parse_action(&mut a, "x = z * 100 + z0; assert(keep == 3);"));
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
    let write_rc = remote_do(&c_address, "rc", parse_action(&mut a, "r = 7;"));
    let mut stmts = parse_action(&mut a, "let w0 = w;");
    stmts.push(remote_do(&b_address, "mid", vec![write_rc]));
    stmts.extend(parse_action(&mut a, "x = w * 10 + w0;"));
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
    let mut stmts = parse_action(&mut a, "let y0 = b.y;");
    stmts.push(remote_do(&c_address, "c", parse_action(&mut a, "w = 5;")));
    stmts.extend(parse_action(&mut a, "x = b.y * 10 + y0;"));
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
    for attached in [false, true] {
        check_computation_delivery(attached).await;
    }
}

async fn check_computation_delivery(attach_runtime: bool) {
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
    if attach_runtime {
        a.attach_runtime();
    }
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

/// Send request `request_id` to `address`, a peer that never answers, so
/// only events the test injects reply, and wait for the reply
async fn await_silent(
    m: &mut Manager,
    address: &Address,
    request_id: u64,
) -> Result<MeerkatMessage, EvalError> {
    let reply_to = m.local_reply_addr();
    let request = MeerkatMessage::LookupRequest {
        request_id,
        service: "s".into(),
        member: "x".into(),
        reply_to,
        txn_id: None,
    };
    m.send_and_await_reply(address.clone(), request, request_id, "timed out".into())
        .await
}

/// `await_silent`, expecting a reply well before the reply timeout
async fn silent_request(m: &mut Manager, address: &Address, request_id: u64) -> MeerkatMessage {
    tokio::time::timeout(Duration::from_secs(5), await_silent(m, address, request_id))
        .await
        .expect("the reply was lost")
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

/// `WaitParked` keepalives and the terminal reply, all queued when the
/// waiter next dispatches, reach the waiter: each keepalive leaves the
/// request's mailbox registered, and the terminal reply removes it (#307)
#[tokio::test]
async fn keepalives_and_reply_in_one_dispatch_pass_reach_the_waiter() {
    let (mut m, _) = node("a").await;
    let (_silent, address) = listening().await;
    let queue = inbox(&mut m);
    let keepalive = || MeerkatMessage::WaitParked { request_id: 307 };
    for msg in [keepalive(), keepalive(), keepalive(), terminal(307)] {
        queue.send(reply_event(msg)).unwrap();
    }
    let reply = silent_request(&mut m, &address, 307).await;
    assert!(matches!(
        reply,
        MeerkatMessage::LookupError {
            request_id: 307,
            ..
        }
    ));
    assert!(m.pending_replies.is_empty());
}

/// An outer request resumes after a nested callback: while A waits on its
/// request to B, it serves a lock request whose lock group cascades to C,
/// and waits on C. B's keepalive and terminal reply for the outer request
/// arrive during that inner wait. When the inner wait ends, the outer
/// request returns B's reply rather than timing out (#307)
#[tokio::test]
async fn outer_request_resumes_with_a_reply_that_arrived_during_a_nested_wait() {
    let (mut m, _) = node("a").await;
    let (_b, b_address) = listening().await;
    let (mut c, c_address) = listening().await;
    import(&mut m, "c", &c_address);
    let queue = inbox(&mut m);
    // From the allocator the inner request uses, so the two cannot collide
    let outer_id = Manager::next_request_id();
    let txn_id = TxnId::new(m.node_id);
    let group = LockGroup {
        service_level_lock: false,
        reads: HashSet::new(),
        writes: HashSet::from(["x".into()]),
    };
    // Queued before the outer request is sent, so its first dispatch serves it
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
        // During the inner wait: the outer request's keepalive and reply, then
        // the inner reply that ends the inner wait
        let inner_reply = MeerkatMessage::LockResponse {
            request_id,
            txn_id: txn_id.clone(),
            success: true,
            error: None,
        };
        let keepalive = MeerkatMessage::WaitParked {
            request_id: outer_id,
        };
        for msg in [keepalive, terminal(outer_id), inner_reply] {
            queue.send(reply_event(msg)).unwrap();
        }
        std::future::pending::<()>().await;
    };
    let outer = tokio::select! {
        reply = silent_request(&mut m, &b_address, outer_id) => reply,
        _ = script => unreachable!(),
    };
    let MeerkatMessage::LookupError { request_id, .. } = outer else {
        panic!("expected the outer request's reply, got {outer:?}")
    };
    assert_eq!(request_id, outer_id);
    assert!(m.pending_replies.is_empty());
    assert!(
        m.txns.contains_key(&txn_id),
        "the callback's cascaded lock request ran"
    );
}

/// A keepalive extends only its own request's deadline, by the reply timeout
/// from when it arrives: keepalives for another request do not. Timing out
/// removes the registration, and late or duplicate replies afterwards leave
/// no state
#[tokio::test(start_paused = true)]
async fn keepalives_extend_only_their_own_request_and_timeout_cleans_up() {
    let (mut m, _) = node("a").await;
    let (_silent, address) = listening().await;
    let queue = inbox(&mut m);
    let feeder = queue.clone();
    let start = tokio::time::Instant::now();
    tokio::spawn(async move {
        for second in 1..=30 {
            tokio::time::sleep_until(start + Duration::from_secs(second)).await;
            // Another request's keepalive every second, and our own once
            let mut msgs = vec![MeerkatMessage::WaitParked { request_id: 999 }];
            if second == 10 {
                msgs.push(MeerkatMessage::WaitParked { request_id: 5 });
            }
            for msg in msgs {
                if feeder.send(reply_event(msg)).is_err() {
                    return;
                }
            }
        }
    });
    let result = await_silent(&mut m, &address, 5).await;
    let elapsed = start.elapsed();
    assert!(
        matches!(&result, Err(EvalError::LocalDispatchFailed(msg)) if msg == "timed out"),
        "{result:?}"
    );
    let deadline = Duration::from_secs(10) + REPLY_TIMEOUT;
    assert!(
        elapsed >= deadline && elapsed < deadline + Duration::from_secs(1),
        "timed out after {elapsed:?}, expected {deadline:?} after our only keepalive"
    );
    assert!(m.pending_replies.is_empty());

    for msg in [
        terminal(5),
        terminal(5),
        MeerkatMessage::WaitParked { request_id: 5 },
    ] {
        queue.send(reply_event(msg)).unwrap();
    }
    m.dispatch_network_events().await;
    assert!(m.pending_replies.is_empty());
}

/// A request whose deadline has passed times out at once: it does not first
/// serve queued events, such as a callback that could start another RPC, which
/// stay queued in order for the next dispatch
#[tokio::test]
async fn expired_request_times_out_without_serving_queued_events() {
    let (mut m, _) = node("a").await;
    let (_silent, address) = listening().await;
    let queue = inbox(&mut m);
    let id = Manager::next_request_id();
    let reply_to = m.local_reply_addr();
    let request = MeerkatMessage::LookupRequest {
        request_id: id,
        service: "s".into(),
        member: "x".into(),
        reply_to,
        txn_id: None,
    };
    let mut wait = m
        .send_request(address.clone(), request, id, "timed out".into())
        .unwrap();
    wait.deadline = TimerInstant::now() - Duration::from_millis(1);
    let callback = MeerkatMessage::LockRequest {
        request_id: Manager::next_request_id(),
        txn_id: TxnId::new(m.node_id),
        services: HashMap::new(),
        reply_to: address.0.clone(),
    };
    queue.send(reply_event(callback)).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), m.serve_until(&mut wait))
        .await
        .expect("an expired request returns at once");
    assert!(
        matches!(&result, Err(EvalError::LocalDispatchFailed(msg)) if msg == "timed out"),
        "{result:?}"
    );
    assert!(matches!(
        m.network.as_mut().unwrap().try_recv_event(),
        Some(NetworkEvent::MessageReceived {
            msg: MeerkatMessage::LockRequest { .. },
            ..
        })
    ));
}

#[test]
fn registration_lifecycle() {
    let mut manager = Manager::default();
    let tid = TxnId::new(1);
    let execution = manager.enter_txn(&tid);
    assert_eq!(manager.txns[&tid].active_execs(), 1);
    assert!(manager.is_txn_executing(&tid));
    {
        let execution = manager.enter_txn(&tid);
        assert_eq!(manager.txns[&tid].active_execs(), 2);
        assert!(manager.doom_running_txn(&tid));
        assert!(manager.finish_txn(&tid, Ok(())).is_err());
        drop(execution);
    }
    assert_eq!(manager.txns[&tid].active_execs(), 1);
    assert!(manager.is_txn_executing(&tid));
    assert!(manager.finish_txn(&tid, Ok(())).is_err());
    manager.leave_and_remove_txn(&tid, execution);
    assert!(!manager.txns.contains_key(&tid));
    assert!(!manager.is_txn_executing(&tid));
    let execution = manager.enter_txn(&tid);
    assert!(manager.finish_txn(&tid, Ok(())).is_ok());
    manager.leave_and_remove_txn(&tid, execution);
}

#[tokio::test]
async fn failed_nested_lock_request_preserves_outer_reservations() {
    for wait in [true, false] {
        for (outer_reads, nested_writes) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let (mut manager, _) = node("s").await;
            let declarations = parse_string(
                "service s { var y = 0; def z = y; def x = z; var prior = 0; }
                 service held { var v = 0; } service freshlock { var v = 0; }",
                &mut manager.interner,
            )
            .unwrap();
            // x -> z -> y forces acquisition of the overlapping lock and a
            // new lock before encountering contention, regardless of map order.
            manager.unified_ast = declarations.clone();
            for stmt in declarations {
                let Stmt::Service { name, decls } = stmt else {
                    unreachable!()
                };
                manager.create_service(name, decls).await.unwrap();
            }
            let s = manager.interner.insert("s");
            let x = manager.interner.insert("x");
            let y = manager.interner.insert("y");
            let z = manager.interner.insert("z");
            let prior = manager.interner.insert("prior");
            let held = manager.interner.insert("held");
            let fresh = manager.interner.insert("freshlock");
            let tid = TxnId::new(manager.node_id);
            let foreign = TxnId {
                timestamp: if wait { u128::MAX } else { 0 },
                node_id: 1,
                iteration: 0,
            };
            let execution = manager.enter_txn(&tid);
            if outer_reads {
                manager.acquire_read_lock(s, x, &tid).unwrap();
            } else {
                manager.acquire_write_lock(s, x, &tid, false).unwrap();
            }
            let s_id = manager.service_net_id_for_name(s);
            manager.txn_mut(&tid).locked.insert((s_id, x));
            manager.acquire_service_lock(held, &tid).unwrap();
            let held_id = manager.service_net_id_for_name(held);
            manager.txn_mut(&tid).service_locked.insert(held_id);
            manager.acquire_write_lock(s, y, &foreign, false).unwrap();
            let member_group = |member: &str| LockGroup {
                service_level_lock: false,
                reads: HashSet::new(),
                writes: HashSet::from([member.into()]),
            };
            // A previous successful nested request added this reservation to
            // the shared entry. A subsequent failure must not release it.
            manager
                .handle_lock_request(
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
            let result = manager
                .handle_lock_request(
                    tid.clone(),
                    HashMap::from([
                        ("s".into(), overlapping),
                        ("held".into(), service_group.clone()),
                        ("freshlock".into(), service_group),
                    ]),
                )
                .await;
            if wait {
                assert!(matches!(result, Err(EvalError::WaitOn(_))), "{result:?}");
            } else {
                assert!(
                    matches!(result, Err(EvalError::WaitDieAbort(_))),
                    "{result:?}"
                );
            }
            if outer_reads && !nested_writes {
                assert!(matches!(&manager.services[&s].vars[&x].lock,
                    VarLock::ReadLocked(owners) if owners.contains(&tid)));
            } else {
                assert!(
                    matches!(&manager.services[&s].vars[&x].lock,
                    VarLock::WriteLocked(owner) if owner == &tid),
                    "nested failure released the outer reservation"
                );
            }
            assert!(matches!(&manager.services[&s].vars[&prior].lock,
                VarLock::WriteLocked(owner) if owner == &tid));
            assert_eq!(manager.services[&held].service_lock.as_ref(), Some(&tid));
            assert!(manager.services[&fresh].service_lock.is_none());
            assert!(matches!(
                manager.services[&s].vars[&z].lock,
                VarLock::Unlocked
            ));
            assert!(matches!(&manager.services[&s].vars[&y].lock,
                VarLock::WriteLocked(owner) if owner == &foreign));
            assert_eq!(manager.txns[&tid].active_execs(), 1);
            assert!(manager.is_txn_executing(&tid));
            manager.finish_txn(&tid, Ok(())).unwrap();
            manager.release_all_locks(&tid);
            manager.leave_and_remove_txn(&tid, execution);
            assert!(!manager.txns.contains_key(&tid));
            assert!(!manager.is_txn_executing(&tid));
            for member in [x, prior] {
                assert!(matches!(
                    manager.services[&s].vars[&member].lock,
                    VarLock::Unlocked
                ));
            }
            assert!(manager.services[&held].service_lock.is_none());
        }
    }
}

#[tokio::test]
async fn nested_wait_allows_later_network_lock_request() {
    let (mut manager, address) = node("s").await;
    let (mut peer, reply_to) = node("peer").await;
    let peer = peer.network.as_mut().unwrap();
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    let y = manager.interner.insert("y");
    let tid = TxnId::new(manager.node_id);
    let foreign = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    let execution = manager.enter_txn(&tid);
    manager.acquire_write_lock(s, x, &foreign, false).unwrap();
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
    assert!(matches!(
        manager.handle_lock_request(tid.clone(), group("x")).await,
        Err(EvalError::WaitOn(_))
    ));
    assert!(!manager.refuses_work(&tid));

    // Exercise the dispatcher, whose abort guard is bypassed by direct calls
    // to handle_lock_request (including parked-request retries).
    send(
        peer,
        &address.0,
        MeerkatMessage::LockRequest {
            request_id: 9000,
            txn_id: tid.clone(),
            services: group("y"),
            reply_to: reply_to.0,
        },
    )
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            reply = receive(peer) => reply,
            _ = async {
                loop {
                    manager.dispatch_network_events().await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } => unreachable!(),
        }
    })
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
    assert!(manager.services[&s].vars[&y].lock.is_held_by(&tid));
    assert_eq!(manager.txns[&tid].active_execs(), 1);
    assert!(manager
        .txn(&tid)
        .locked
        .contains(&(manager.service_net_id_for_name(s), y)));
    manager.finish_txn(&tid, Ok(())).unwrap();
    manager.release_all_locks(&tid);
    manager.leave_and_remove_txn(&tid, execution);
    assert!(!manager.txns.contains_key(&tid));
    assert!(!manager.is_txn_executing(&tid));
    assert!(matches!(
        manager.services[&s].vars[&y].lock,
        VarLock::Unlocked
    ));
}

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
            m.acquire_service_lock(held, &tid).unwrap();
            let held_id = m.service_net_id_for_name(held);
            let pending = m.txn_mut(&tid);
            pending.service_locked.insert(held_id);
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
    let result = manager
        .handle_lock_request(
            tid.clone(),
            HashMap::from([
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
            ]),
        )
        .await;
    assert!(matches!(result, Err(EvalError::WaitOn(_))), "{result:?}");
    manager.with(|m| {
        assert!(m.services[&s].vars[&x].lock.is_held_by(&tid));
        assert_eq!(m.services[&held].service_lock.as_ref(), Some(&tid));
        assert!(m.services[&fresh].service_lock.is_none());
        assert!(matches!(m.services[&s].vars[&z].lock, VarLock::Unlocked));
        assert!(m.services[&s].vars[&y].lock.is_held_by(&foreign));
        let pending = m.txn(&tid);
        assert_eq!(pending.locked, prior_locked);
        assert_eq!(pending.service_locked, prior_service_locked);
        assert_eq!(pending.participants, prior_participants);
        assert_eq!(pending.written, prior_written);
        assert_eq!(pending.read_cache, prior_read_cache);
        assert!(!m.is_txn_executing(&tid));
    });
    manager.abort_participant(&tid).await;
    manager.with(|m| {
        assert!(m.txns.is_empty());
        assert!(matches!(m.services[&s].vars[&x].lock, VarLock::Unlocked));
        assert!(m.services[&held].service_lock.is_none());
    });
}

#[tokio::test]
async fn update_reports_contention_without_exposing_wait_keys() {
    for whole_service in [false, true] {
        let (mut manager, _) = test_node("s").await;
        let [s, x] = manager.syms(["s", "x"]);
        let holder = TxnId {
            timestamp: u128::MAX,
            node_id: 1,
            iteration: 0,
        };
        let (tid, updates) = manager.with(|m| {
            if whole_service {
                m.acquire_service_lock(s, &holder).unwrap();
            } else {
                m.acquire_write_lock(s, x, &holder, false).unwrap();
            }
            let updates = parse_string("update s { var x = 7; }", &mut m.interner).unwrap();
            (TxnId::new(m.node_id), updates)
        });
        let error = manager
            .apply_update(&mut crate::runtime::update::Transaction::new_with_id(
                tid.clone(),
                updates,
            ))
            .await
            .unwrap_err();
        let EvalError::RuntimeError(message) = error else {
            panic!("update exposed a control-flow error: {error:?}")
        };
        assert_eq!(
            message,
            if whole_service {
                "Code update blocked waiting for service 's'"
            } else {
                "Code update blocked waiting for 's.x'"
            }
        );
        manager.with(|m| {
            assert_eq!(m.services[&s].vars[&x].value, Value::Int { val: 0 });
            assert!(m.txns.is_empty());
            assert!(!m.is_txn_executing(&tid));
            if whole_service {
                assert_eq!(m.services[&s].service_lock.as_ref(), Some(&holder));
            } else {
                assert!(matches!(&m.services[&s].vars[&x].lock,
                    VarLock::WriteLocked(owner) if owner == &holder));
            }
        });
    }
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

async fn send(net: &mut NetworkActor, to: &str, msg: MeerkatMessage) {
    let result = net
        .handle_command(NetworkCommand::SendMessage {
            addr: Address::new(to),
            msg,
        })
        .await;
    assert!(!matches!(result, NetworkReply::Failure(_)), "{result:?}");
}

/// A protocol probe deliberately replies success after requesting abort. It
/// tests the doomed check independently of ordinary error propagation. In the
/// late-abort case it probes the boundary after local commit, which this change
/// deliberately leaves under the existing #191 behavior.
async fn abort_then_success(peer: &mut NetworkActor, late: bool) -> String {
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
    if late {
        send(
            peer,
            &reply_to,
            MeerkatMessage::ActionResponse {
                request_id,
                success: true,
                error: None,
                history: vec![],
                writes: vec![],
            },
        )
        .await;
        let MeerkatMessage::Commit { request_id, .. } = receive(peer).await else {
            panic!("expected commit")
        };
        send(
            peer,
            &reply_to,
            MeerkatMessage::Abort {
                request_id: 9002,
                txn_id: tid,
                reply_to: address,
            },
        )
        .await;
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
        let address = peer_address(peer).await;
        // This unrelated lookup must remain deferred throughout the wait.
        send(
            peer,
            &reply_to,
            MeerkatMessage::LookupRequest {
                request_id: 9001,
                service: "s".into(),
                member: "y".into(),
                reply_to: address.clone(),
                txn_id: Some(TxnId::new(999)),
            },
        )
        .await;
        send(
            peer,
            &reply_to,
            MeerkatMessage::Abort {
                request_id: 9002,
                txn_id: tid,
                reply_to: address,
            },
        )
        .await;
        assert!(
            matches!(
                receive(peer).await,
                MeerkatMessage::AbortResponse { request_id: 9002 }
            ),
            "unrelated request was not deferred"
        );
        send(
            peer,
            &reply_to,
            MeerkatMessage::ActionResponse {
                request_id,
                success: true,
                error: None,
                history: vec![],
                writes: vec![],
            },
        )
        .await;
        let MeerkatMessage::Abort {
            request_id,
            reply_to,
            ..
        } = receive(peer).await
        else {
            panic!("expected originator cleanup")
        };
        send(
            peer,
            &reply_to,
            MeerkatMessage::AbortResponse { request_id },
        )
        .await;
    }
    reply_to
}

async fn peer_address(peer: &mut NetworkActor) -> String {
    let NetworkReply::LocalAddresses { addrs } =
        peer.handle_command(NetworkCommand::GetLocalAddresses).await
    else {
        panic!("local addresses")
    };
    format!("{}/p2p/{}", addrs[0].0, peer.local_peer_id())
}

#[tokio::test]
async fn doomed_success_and_commit_boundary() {
    for late in [false, true] {
        let (mut origin, _) = node("s").await;
        let (mut peer, address) = listening().await;
        let s = origin.interner.insert("s");
        let x = origin.interner.insert("x");
        let stmts = vec![assign(x, 10), remote_do(&address, "a", vec![])];
        let (result, _) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                origin.execute_action(s, &stmts),
                abort_then_success(&mut peer, late)
            )
        })
        .await
        .expect("protocol probe timed out");
        assert_eq!(result.is_ok(), late, "{result:?}");
        assert_eq!(
            origin.services[&s].vars[&x].value,
            Value::Int {
                val: if late { 10 } else { 0 }
            }
        );
        assert!(matches!(
            origin.services[&s].vars[&x].lock,
            VarLock::Unlocked
        ));
        // The deferred request becomes serviceable after the execution exits.
        origin.serve_network_events().await;
        let reply = tokio::time::timeout(Duration::from_secs(2), receive(&mut peer))
            .await
            .unwrap();
        if late {
            assert!(matches!(
                reply,
                MeerkatMessage::AbortResponse { request_id: 9002 }
            ));
        } else {
            assert!(matches!(
                reply,
                MeerkatMessage::LookupResponse {
                    request_id: 9001,
                    ..
                }
            ));
            // Discard the unrelated read's snapshot as the other originator would.
            let tids: Vec<_> = origin.txns.keys().cloned().collect();
            for tid in tids {
                origin.abort_participant(&tid).await;
            }
        }
        assert!(origin.txns.is_empty());
    }
}

#[tokio::test]
async fn dropped_future_and_doomed_park() {
    let mut manager = Manager::default();
    let tid = TxnId::new(1);
    let execution = manager.enter_txn(&tid);
    assert!(manager.doom_running_txn(&tid));
    let wait = EvalError::WaitOn(WaitKey::Service(ServiceNetId("s".into())));
    assert!(matches!(
        manager.finish_txn::<()>(&tid, Err(wait)),
        Err(EvalError::RunningTransaction(_))
    ));
    assert!(matches!(
        manager.finish_txn::<()>(&tid, Err(EvalError::WaitDieAbort("conflict".into()))),
        Err(EvalError::RunningTransaction(_))
    ));
    let future = async move {
        let _execution = execution;
        std::future::pending::<()>().await;
    };
    assert!(tokio::time::timeout(Duration::from_millis(1), future)
        .await
        .is_err());
    assert!(!manager.is_txn_executing(&tid));
    // Aborted state is retained for explicit cleanup, even after cancellation.
    manager.abort_participant(&tid).await;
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

#[tokio::test]
async fn participant_parking_clears_registration() {
    let (mut manager, _) = node("s").await;
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    let tid = TxnId::new(manager.node_id);
    manager
        .services
        .get_mut(&s)
        .unwrap()
        .vars
        .get_mut(&x)
        .unwrap()
        .lock = VarLock::WriteLocked(TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    });
    let stmt = ActionStmt::Assign {
        name: x,
        expr: Expr::Literal {
            val: Value::Int { val: 1 },
        },
    };
    assert!(matches!(
        manager.remote_read_participant(s, x, tid.clone()).await,
        Err(EvalError::WaitOn(_))
    ));
    assert!(!manager.is_txn_executing(&tid));
    assert!(manager.txns.contains_key(&tid));
    assert!(matches!(
        manager
            .handle_lock_request(
                tid.clone(),
                HashMap::from([(
                    "s".into(),
                    LockGroup {
                        service_level_lock: false,
                        reads: HashSet::from(["x".into()]),
                        writes: HashSet::new(),
                    }
                )])
            )
            .await,
        Err(EvalError::WaitOn(_))
    ));
    assert!(!manager.is_txn_executing(&tid));
    assert!(manager.txns.contains_key(&tid));
    assert!(matches!(
        manager
            .execute_action_participant(s, &[stmt], &[], tid.clone())
            .await,
        Err(EvalError::WaitOn(_))
    ));
    assert!(!manager.is_txn_executing(&tid));
    assert!(manager.txns.contains_key(&tid));
    manager
        .services
        .get_mut(&s)
        .unwrap()
        .vars
        .get_mut(&x)
        .unwrap()
        .lock = VarLock::Unlocked;
    manager
        .remote_read_participant(s, x, tid.clone())
        .await
        .unwrap();
    assert!(!manager.is_txn_executing(&tid));
    manager.abort_participant(&tid).await;
    assert!(!manager.is_txn_executing(&tid));
    assert!(manager.txns.is_empty());
}

/// Observational probe, NOT acceptance of prompt cleanup. Inject Abort through
/// an established peer while a real child is parked. The execution stays doomed
/// and waiting until the child's lock is released; no code failure frees it.
#[tokio::test]
async fn abort_ack_precedes_cleanup_while_child_is_parked() {
    let (mut origin, _) = node("s").await;
    let (mut a, a_address) = node("a").await;
    let (mut b, b_address) = node("b").await;
    let write = assign(origin.interner.insert("x"), 10);
    let inner = remote_do(&b_address, "b", vec![write.clone()]);
    let stmts = vec![remote_do(&a_address, "a", vec![write, inner])];
    let b_svc = b.interner.insert("b");
    let x = b.interner.insert("x");
    let holder = TxnId {
        timestamp: u128::MAX,
        node_id: 1,
        iteration: 0,
    };
    let mut holder_execution = Some(b.enter_txn(&holder));
    b.assign(b_svc, x, Value::Int { val: 1 }, &holder).unwrap();
    let (parked_tx, parked_rx) = oneshot::channel();
    let (ack_tx, mut ack_rx) = mpsc::unbounded_channel();
    let (lock_tx, mut lock_rx) = mpsc::unbounded_channel();
    let (read_tx, mut read_rx) = mpsc::unbounded_channel();
    let (probe_tx, mut probe_rx) = oneshot::channel();
    let (release_tx, mut release_rx) = oneshot::channel();
    let b_server = async {
        let mut inject = Some((parked_tx, ack_tx));
        let mut lock_probe = Some(lock_tx);
        let mut read_probe = Some(read_tx);
        let mut parked_tid = None;
        loop {
            b.serve_network_events().await;
            if !b.wait_queue.is_empty() {
                if let Some((parked_tx, ack_tx)) = inject.take() {
                    let tid = b.wait_queue.values().next().unwrap()[0].tid().clone();
                    parked_tid = Some(tid.clone());
                    b.keepalive_waiters();
                    b.pending_replies.insert(9002, ack_tx);
                    let reply_to = b.local_reply_addr();
                    b.send_oneway(
                        a_address.clone(),
                        MeerkatMessage::Abort {
                            request_id: 9002,
                            txn_id: tid.clone(),
                            reply_to,
                        },
                    );
                    parked_tx.send(tid).unwrap();
                }
            }
            if probe_rx.try_recv().is_ok() {
                if let Some(tid) = parked_tid.clone() {
                    let reply_to = b.local_reply_addr();
                    if let Some(lock_tx) = lock_probe.take() {
                        b.pending_replies.insert(9003, lock_tx);
                        b.send_oneway(
                            a_address.clone(),
                            MeerkatMessage::LockRequest {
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
                            },
                        );
                    }
                    if let Some(read_tx) = read_probe.take() {
                        b.pending_replies.insert(9004, read_tx);
                        b.send_oneway(
                            a_address.clone(),
                            MeerkatMessage::LookupRequest {
                                request_id: 9004,
                                service: "a".into(),
                                member: "x".into(),
                                reply_to,
                                txn_id: Some(tid),
                            },
                        );
                    }
                }
            }
            if release_rx.try_recv().is_ok() {
                b.release_all_locks(&holder);
                b.leave_and_remove_txn(&holder, holder_execution.take().unwrap());
                b.wake_freed().await;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let observer = async {
        let tid = parked_rx.await.unwrap();
        assert!(matches!(
            ack_rx.recv().await.unwrap(),
            MeerkatMessage::AbortResponse { request_id: 9002 }
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        probe_tx.send(()).unwrap();
        // A lock request for the doomed transaction is rejected immediately,
        // proving `a` recorded `Aborted`.
        assert!(matches!(
            lock_rx.recv().await.unwrap(),
            MeerkatMessage::LockResponse {
                request_id: 9003,
                success: false,
                ..
            }
        ));
        // A read-back is still rejected after 100ms, proving acknowledgement
        // did not finish the waiting execution while `b` stayed parked.
        assert!(
            matches!(
                read_rx.recv().await.unwrap(),
                MeerkatMessage::LookupError {
                    request_id: 9004,
                    ref error
                } if error.contains("read-back")
            ),
            "acknowledgement did not leave the waiting execution active"
        );
        release_tx.send(()).unwrap();
        tid
    };
    let s = origin.interner.insert("s");
    let driver = async { tokio::join!(origin.execute_action(s, &stmts), observer) };
    let (result, _tid) = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(5), driver) => result.unwrap(),
        _ = serve(&mut a) => unreachable!(),
        _ = b_server => unreachable!(),
    };
    assert!(
        matches!(result, Err(EvalError::RunningTransaction(_))),
        "{result:?}"
    );
    for manager in [&a, &b] {
        assert!(manager.txns.is_empty());
        for service in manager.services.values() {
            for var in service.vars.values() {
                assert!(matches!(var.lock, VarLock::Unlocked));
                assert_eq!(var.value, Value::Int { val: 0 });
            }
        }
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
                let init = parse_string("service fresh { var x = r.x; }", &mut m.interner).unwrap();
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
            let driver = async {
                match entry {
                    Entry::Initialization => manager.create_service(fresh, decls).await,
                    Entry::Replacement => manager.create_service(s, decls).await,
                    Entry::Update => manager
                        .apply_update(&mut crate::runtime::update::Transaction::new_with_id(
                            tid.clone(),
                            updates,
                        ))
                        .await
                        .map(|_| ()),
                    Entry::Locks => {
                        let group = LockGroup {
                            service_level_lock: false,
                            reads: HashSet::new(),
                            writes: HashSet::from(["x".into()]),
                        };
                        let result = manager
                            .handle_lock_request(
                                tid.clone(),
                                HashMap::from([("s".into(), group.clone()), ("r".into(), group)]),
                            )
                            .await;
                        if result.is_ok() {
                            manager.with(|m| {
                                assert!(!m.is_txn_executing(&tid));
                                assert!(m.txns.contains_key(&tid));
                            });
                            manager.abort_participant(&tid).await;
                        }
                        result
                    }
                }
            };
            let probe = async {
                let request = receive(&mut peer).await;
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
                    receive(&mut peer).await,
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
                let callback_reply = receive(&mut peer).await;
                let MeerkatMessage::LookupError {
                    request_id: 9001,
                    error,
                } = callback_reply
                else {
                    panic!("{entry:?}/{outcome:?}: callback was not rejected: {callback_reply:?}")
                };
                assert!(matches!(
                    Manager::remote_error(error.clone()),
                    EvalError::RunningTransaction(_)
                ));
                assert!(error.contains("read-back"));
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
                    assert!(matches!(
                        receive(&mut peer).await,
                        MeerkatMessage::AbortResponse { request_id: 9002 }
                    ));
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
                        receive(&mut peer).await,
                        MeerkatMessage::LockResponse {
                            request_id: 9004,
                            success: false,
                            ..
                        }
                    ));
                }
                let error = match outcome {
                    Outcome::Rejection => Some(error),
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
                        request_id,
                        value: NetValue::Int { val: 10 },
                        clock: Some(vec![]),
                        sources: Some(vec![]),
                    }
                };
                send(&mut peer, &reply_to, reply).await;
                let cleanup = receive(&mut peer).await;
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
                            receive(&mut peer).await,
                            MeerkatMessage::LockResponse {
                                request_id: 9005,
                                success: false,
                                ..
                            }
                        ));
                        send(
                            &mut peer,
                            &reply_to,
                            MeerkatMessage::AbortResponse { request_id },
                        )
                        .await;
                    }
                    MeerkatMessage::Commit {
                        request_id,
                        reply_to,
                        ..
                    } => {
                        assert!(matches!(outcome, Outcome::Success));
                        // A late abort stays deferred until the commit finishes.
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
                    result = async { tokio::join!(driver, probe) } => result,
                    _ = dependency.serve() => unreachable!(),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{entry:?}/{outcome:?}: timed out"));
            if matches!(outcome, Outcome::Success) {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(EvalError::RunningTransaction(_))),
                    "{entry:?}/{outcome:?}: {result:?}"
                );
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
                assert!(!m.is_txn_executing(&observed_tid));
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
                        reply = receive(&mut peer) => reply,
                        _ = manager.serve() => unreachable!(),
                    }
                })
                .await
                .unwrap();
                assert!(matches!(
                    reply,
                    MeerkatMessage::AbortResponse { request_id: 9003 }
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
                .apply_update(&mut crate::runtime::update::Transaction::new_with_id(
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
        assert!(!c.origin.with(|m| m.is_txn_executing(&tid)));
        c.assert_clean().await;
    }
}

#[tokio::test]
async fn dropping_execution_unregisters_but_does_not_release_locks() {
    let (mut manager, _) = node("s").await;
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    let tid = TxnId::new(manager.node_id);
    let execution = manager.enter_txn(&tid);
    manager.assign(s, x, Value::Int { val: 10 }, &tid).unwrap();
    let future = async move {
        let _execution = execution;
        std::future::pending::<()>().await;
    };
    assert!(tokio::time::timeout(Duration::from_millis(1), future)
        .await
        .is_err());
    assert!(!manager.is_txn_executing(&tid));
    let value = &manager.services[&s].vars[&x];
    assert!(matches!(&value.lock, VarLock::WriteLocked(holder) if holder == &tid));
    assert_eq!(value.value, Value::Int { val: 0 });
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
                    MeerkatMessage::AbortResponse { request_id: 9010 }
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
                    MeerkatMessage::AbortResponse { request_id },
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
    let mut update = crate::runtime::update::Transaction::new_with_id(tid.clone(), updates);
    let (result, retried) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(manager.apply_update(&mut update), probe)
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
        assert!(!m.is_txn_executing(&tid));
        assert!(!m.is_txn_executing(&retried));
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
    let admission = Admission { reply_to, stage };
    manager
        .admitted_updates
        .insert(("peer".into(), request_id), admission);
}

/// An otherwise idle driver wakes at each keepalive and at the held update's
/// exact deadline, without another network event or command to notice it.
#[tokio::test(start_paused = true)]
async fn runtime_maintenance_wakes_for_idle_held_update_deadline() {
    use crate::runtime::driver::{Event, Runtime};
    let mut manager = Manager::default();
    let start = TimerInstant::now();
    hold_update(
        &mut manager,
        1,
        String::new(),
        start + Duration::from_secs(12),
    );
    let mut runtime = Runtime::new(manager);
    for second in [5, 10, 12] {
        let event = runtime.manager.receive_event().await;
        assert!(matches!(event, Event::Maintenance));
        assert_eq!(TimerInstant::now(), start + Duration::from_secs(second));
        runtime.manager.dispatch_runtime_event(event, true).await;
        assert_eq!(
            runtime.manager.admitted_updates.len(),
            usize::from(second < 12)
        );
    }
}

/// An idle node arms no maintenance timer. A peer's update still being
/// applied arms it and is kept alive like a held one, so the peer's wait
/// survives a long application
#[tokio::test]
async fn keepalives_cover_updates_being_applied() {
    let (mut manager, _) = node("s").await;
    let (mut peer, address) = listening().await;
    assert!(manager.maintenance_due().is_none());
    let admission = Admission {
        reply_to: address.0.clone(),
        stage: AdmissionStage::Applying,
    };
    manager
        .admitted_updates
        .insert(("peer".into(), 7), admission);
    assert!(manager.maintenance_due().is_some());
    manager.keepalive_waiters();
    assert!(matches!(
        receive(&mut peer).await,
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
        match receive(owner).await {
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
    let mut update = crate::runtime::update::Transaction::new(update);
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
        let reply = receive(&mut owner).await;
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
            result = node.apply_update(&mut update) => result,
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
    let program = node
        .with(|m| parse_string(source, &mut m.interner))
        .unwrap();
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
                replies.push(receive(owner).await);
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
        .with(|m| parse_string("service c { var z = r.v; pub def d = 0; }", &mut m.interner))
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
        let reply = receive(&mut owner).await;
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
            match receive(&mut owner).await {
                MeerkatMessage::Abort {
                    request_id,
                    reply_to,
                    ..
                } => {
                    let reply = MeerkatMessage::AbortResponse { request_id };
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
            reply = receive(&mut first) => reply,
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
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match receive(peer).await {
                    MeerkatMessage::WaitParked { .. } => {}
                    reply => break reply,
                }
            }
        })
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

/// The same maintenance source runs inside the RPC pump: a held update times
/// out while the unrelated RPC is still waiting for its eventual response.
#[tokio::test]
async fn runtime_maintenance_runs_during_rpc_wait() {
    use crate::runtime::driver::Runtime;
    let (mut manager, _) = node("s").await;
    let (_silent, address) = listening().await;
    let (mut child, child_address) = listening().await;
    import(&mut manager, "c", &child_address);
    let queue = inbox(&mut manager);
    let tid = TxnId::new(manager.node_id);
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
    hold_update(&mut manager, 1, child_address.0.clone(), deadline);
    let mut runtime = Runtime::new(manager);
    let script = async move {
        let MeerkatMessage::LockRequest { request_id, .. } = receive(&mut child).await else {
            panic!("nested request")
        };
        assert!(
            TimerInstant::now() < deadline,
            "nested RPC started after expiry"
        );
        // Releasing the RPC requires observing the timeout, so a completion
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
        queue.send(reply_event(terminal(21))).unwrap();
        queue
            .send(reply_event(MeerkatMessage::LockResponse {
                request_id,
                txn_id: tid,
                success: true,
                error: None,
            }))
            .unwrap();
    };
    let (reply, ()) = tokio::join!(await_silent(&mut runtime.manager, &address, 21), script);
    let reply = reply.unwrap();
    assert!(matches!(
        reply,
        MeerkatMessage::LookupError { request_id: 21, .. }
    ));
    assert!(runtime.manager.admitted_updates.is_empty());
}

/// A routed reply wins over closure; closure remains visible to subsequent RPCs
/// whether the RPC pump or the ordinary dispatcher consumed the marker.
#[tokio::test]
async fn runtime_remembers_network_closure_without_stopping_local_commands() {
    use crate::runtime::driver::{Command, Event, Runtime};
    for drain_first in [false, true] {
        let (mut manager, _) = node("s").await;
        let (_remote, address) = listening().await;
        let (sender, receiver) = mpsc::unbounded_channel();
        manager.network.as_mut().unwrap().event_rx = receiver;
        drop(sender);
        let mut runtime = Runtime::new(manager);
        let (tx, mailbox) = mpsc::unbounded_channel();
        tx.send(terminal(9991)).unwrap();
        let mut wait = ReplyWait {
            shutdown_deadline: None,
            mailbox,
            deadline: TimerInstant::now() + Duration::from_secs(60),
            timeout_msg: "unexpected timeout".into(),
        };
        if drain_first {
            let event = runtime.manager.receive_event().await;
            assert!(matches!(event, Event::NetworkClosed));
            runtime.manager.dispatch_runtime_event(event, true).await;
        }
        assert!(matches!(
            runtime.manager.serve_until(&mut wait).await.unwrap(),
            MeerkatMessage::LookupError {
                request_id: 9991,
                ..
            }
        ));
        for id in [9992, 9993] {
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                await_silent(&mut runtime.manager, &address, id),
            )
            .await
            .expect("forgot network closure");
            assert!(
                matches!(result, Err(EvalError::LocalDispatchFailed(message))
                if message == "The network layer shut down")
            );
        }
        assert!(runtime.manager.pending_replies.is_empty());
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

/// Commands enqueued after a reply stay in the inbox when the RPC returns;
/// a continuously replenished inbox cannot postpone that reply indefinitely.
#[tokio::test]
async fn rpc_returns_its_reply_before_draining_later_commands() {
    use crate::runtime::driver::{Command, Event, Runtime};
    let (mut manager, _) = node("s").await;
    let (_remote, address) = listening().await;
    let mut wait = manager
        .send_request(
            address,
            MeerkatMessage::Ping {
                content: "probe".into(),
            },
            9992,
            "timeout".into(),
        )
        .unwrap();
    manager
        .network
        .as_mut()
        .unwrap()
        .requeue([reply_event(terminal(9992))]);
    let mut runtime = Runtime::new(manager);
    let handle = runtime.handle();
    for _ in 0..1000 {
        drop(
            handle
                .submit(
                    0,
                    Command::Statements {
                        service: Symbol::empty(),
                        statements: vec![],
                    },
                )
                .unwrap(),
        );
    }
    runtime.manager.serve_until(&mut wait).await.unwrap();
    assert!(runtime.manager.deferred_events.is_empty());
    assert!(matches!(
        runtime.manager.inbox.as_mut().unwrap().rx.try_recv(),
        Ok(Event::Command(_))
    ));
}

/// Shutdown's absolute deadline applies even while keepalives keep the RPC's
/// ordinary inactivity deadline moving. It also prevents dispatch of callbacks
/// left queued when the limit expires.
#[tokio::test]
async fn shutdown_deadline_bounds_rpc_keepalives_and_preserves_cleanup() {
    let (mut manager, _) = node("a").await;
    let (_silent, address) = listening().await;
    let queue = inbox(&mut manager);
    tokio::time::pause();
    let start = TimerInstant::now();
    manager.shutdown_deadline = Some(start + REPLY_TIMEOUT);
    let id = Manager::next_request_id();
    let send = async {
        for _ in 0..4 {
            tokio::time::sleep(KEEPALIVE_INTERVAL).await;
            queue
                .send(reply_event(MeerkatMessage::WaitParked { request_id: id }))
                .unwrap();
        }
    };
    let wait = async {
        let result = await_silent(&mut manager, &address, id).await;
        assert!(result.is_err());
        assert!(TimerInstant::now() >= start + REPLY_TIMEOUT);
        assert!(TimerInstant::now() < start + REPLY_TIMEOUT + Duration::from_millis(10));
        assert!(manager.pending_replies.is_empty());
    };
    tokio::join!(send, wait);
}

/// A reply already received wins even after the shutdown deadline: a node
/// shutting down must not turn an acknowledged commit into a failure. Without
/// one, the expired deadline ends the wait at once, keepalive or not.
#[tokio::test]
async fn received_reply_wins_over_an_expired_shutdown_deadline() {
    let (tx, mailbox) = mpsc::unbounded_channel();
    tx.send(MeerkatMessage::CommitResponse {
        request_id: 1,
        success: true,
        error: None,
    })
    .unwrap();
    let mut wait = ReplyWait {
        mailbox,
        deadline: TimerInstant::now() + REPLY_TIMEOUT,
        timeout_msg: "timed out".into(),
        shutdown_deadline: Some(TimerInstant::now() - Duration::from_millis(1)),
    };
    assert!(matches!(
        wait.reply().await,
        Ok(MeerkatMessage::CommitResponse { success: true, .. })
    ));
    tx.send(MeerkatMessage::WaitParked { request_id: 1 })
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
    use crate::runtime::driver::Runtime;
    let (mut manager, _) = node("s").await;
    let (mut peer, address) = listening().await;
    hold_update(
        &mut manager,
        31,
        address.0.clone(),
        TimerInstant::now() + 10 * REPLY_TIMEOUT,
    );
    let runtime = Runtime::new(manager);
    runtime.handle().stop().unwrap();
    tokio::time::pause();
    let mut run = Box::pin(runtime.run());
    assert!(futures::poll!(run.as_mut()).is_pending());
    tokio::time::advance(REPLY_TIMEOUT).await;
    tokio::time::resume();
    run.await;
    let reply = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match receive(&mut peer).await {
                MeerkatMessage::WaitParked { .. } => {}
                reply => break reply,
            }
        }
    })
    .await
    .expect("the held update went unanswered");
    assert!(
        matches!(&reply, MeerkatMessage::UpdateServiceResponse { request_id: 31, error: Some(error) }
            if error.contains("has not received consistent inputs yet")),
        "{reply:?}"
    );
}

#[tokio::test]
async fn failed_nested_request_preserves_callback_acquisitions() {
    let (mut manager, address) =
        node_with("service s { var x = 0; var y = 0; var z = 0; } service held { var x = 0; }")
            .await;
    let (mut dependency, dependency_addr) = node("dependency").await;
    let (mut peer, peer_addr) = listening().await;
    let s = manager.interner.insert("s");
    let x = manager.interner.insert("x");
    let y = manager.interner.insert("y");
    let z = manager.interner.insert("z");
    let held = manager.interner.insert("held");
    let dep = manager.interner.insert("dependency");
    manager.remote_services.insert(
        dep,
        Address::new(format!("{}/dependency", dependency_addr.0)),
    );
    let r = manager.interner.insert("r");
    manager
        .remote_services
        .insert(r, Address::new(format!("{}/r", peer_addr.0)));
    let tid = TxnId::new(manager.node_id);
    let execution = manager.enter_txn(&tid);
    manager.assign(s, x, Value::Int { val: 1 }, &tid).unwrap();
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
            receive(&mut peer).await,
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
        let MeerkatMessage::Abort { request_id, .. } = receive(&mut peer).await else {
            panic!("expected cleanup");
        };
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::AbortResponse { request_id },
        )
        .await;
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = manager.handle_lock_request(tid.clone(), request) => result,
            _ = script => unreachable!(),
            _ = serve(&mut dependency) => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(manager.services[&s].vars[&x].lock.is_held_by(&tid));
    assert!(
        manager.services[&s].vars[&y].lock.is_held_by(&tid),
        "successful callback's lock was released by another request's failure"
    );
    assert!(matches!(
        manager.services[&s].vars[&z].lock,
        VarLock::Unlocked
    ));
    assert_eq!(manager.services[&held].service_lock.as_ref(), Some(&tid));
    assert_eq!(
        manager.txn(&tid).participants,
        HashSet::from([dependency_addr])
    );
    assert!(dependency.txns.contains_key(&tid));
    drop(execution);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = manager.abort_participant(&tid) => {},
            _ = serve(&mut dependency) => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(manager.txns.is_empty() && dependency.txns.is_empty());
    assert!(matches!(
        manager.services[&s].vars[&y].lock,
        VarLock::Unlocked
    ));
    assert!(manager.services[&held].service_lock.is_none());
}

/// A callback can be granted a lock that the request it interrupted acquired.
/// If that request then fails, the lock stays for the transaction's owner
#[tokio::test]
async fn failed_request_keeps_a_lock_a_callback_reused() {
    let (mut manager, address) = node_with("service s { var z = 0; }").await;
    let (mut peer, peer_addr) = listening().await;
    let s = manager.interner.insert("s");
    let z = manager.interner.insert("z");
    let r = manager.interner.insert("r");
    manager
        .remote_services
        .insert(r, Address::new(format!("{}/r", peer_addr.0)));
    let tid = TxnId::new(manager.node_id);
    let execution = manager.enter_txn(&tid);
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
            receive(&mut peer).await,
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
        let MeerkatMessage::Abort { request_id, .. } = receive(&mut peer).await else {
            panic!("expected cleanup");
        };
        send(
            &mut peer,
            &address.0,
            MeerkatMessage::AbortResponse { request_id },
        )
        .await;
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = manager.handle_lock_request(tid.clone(), request) => result,
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(
        manager.services[&s].vars[&z].lock.is_held_by(&tid),
        "the callback was granted `s.z`, but the failed request released it"
    );
    manager.release_all_locks(&tid);
    manager.leave_and_remove_txn(&tid, execution);
    assert!(manager.txns.is_empty());
    assert!(matches!(
        manager.services[&s].vars[&z].lock,
        VarLock::Unlocked
    ));
}

#[tokio::test]
async fn dropped_lock_request_leaves_no_active_execution() {
    let (mut manager, _) = node("s").await;
    let (_peer, peer_addr) = listening().await;
    let r = manager.interner.insert("r");
    manager
        .remote_services
        .insert(r, Address::new(format!("{}/r", peer_addr.0)));
    let tid = TxnId::new(manager.node_id);
    let services = HashMap::from([(
        "r".into(),
        LockGroup {
            service_level_lock: false,
            reads: HashSet::from(["x".into()]),
            writes: HashSet::new(),
        },
    )]);
    let mut request = Box::pin(manager.handle_lock_request(tid.clone(), services));
    assert!(futures::poll!(request.as_mut()).is_pending());
    drop(request);
    assert!(
        !manager.is_txn_executing(&tid),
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
        let (mut manager, _) = node_with("service s { var x = 0; } service t { var y = 0; }").await;
        let s = manager.interner.insert("s");
        let x = manager.interner.insert("x");
        let t = manager.interner.insert("t");
        let y = manager.interner.insert("y");
        let tid = TxnId::new(manager.node_id);
        let execution = manager.enter_txn(&tid);
        manager.assign(s, x, Value::Int { val: 1 }, &tid).unwrap();
        manager.acquire_service_lock(s, &tid).unwrap();
        let sid = manager.service_net_id_for_name(s);
        manager.txn_mut(&tid).service_locked.insert(sid.clone());
        let update = parse_string(source, &mut manager.interner).unwrap();
        let result = crate::runtime::update::Transaction::new_with_id(tid.clone(), update)
            .apply(&mut manager)
            .await;
        assert!(
            matches!(result, Err(EvalError::RunningTransaction(_))),
            "{source}: {result:?}"
        );
        assert_eq!(manager.services[&t].vars[&y].value, Value::Int { val: 0 });
        assert!(!manager.services[&s]
            .vars
            .contains_key(&manager.interner.insert("fresh")));
        assert!(manager.services[&s].vars[&x].lock.is_held_by(&tid));
        assert_eq!(manager.services[&s].service_lock.as_ref(), Some(&tid));
        assert_eq!(manager.txns[&tid].state, TxnState::Active);
        assert_eq!(manager.txns[&tid].active_execs(), 1);
        assert_eq!(
            manager.txn(&tid).written[&(sid, x)],
            BufferedWrite::Set(Value::Int { val: 1 })
        );
        manager.release_all_locks(&tid);
        manager.leave_and_remove_txn(&tid, execution);
        assert!(manager.txns.is_empty());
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
        m.assign(s, x, Value::Int { val: 1 }, &tid).unwrap();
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

#[tokio::test]
async fn dropping_abort_forwarding_does_not_leave_an_active_execution() {
    let (mut manager, _) = node("s").await;
    let (mut peer, peer_addr) = listening().await;
    let tid = TxnId::new(manager.node_id);
    let execution = manager.enter_txn(&tid);
    manager.txn_mut(&tid).participants.insert(peer_addr);
    drop(execution);
    let mut abort = Box::pin(manager.abort_participant(&tid));
    assert!(futures::poll!(abort.as_mut()).is_pending());
    drop(abort);
    assert_eq!(manager.txns[&tid].state, TxnState::Aborted);
    assert_eq!(manager.txns[&tid].active_execs(), 0);
    // Explicit cleanup can resume forwarding after the cancelled attempt.
    let script = async {
        loop {
            let MeerkatMessage::Abort {
                request_id,
                reply_to,
                ..
            } = receive(&mut peer).await
            else {
                panic!("expected abort");
            };
            send(
                &mut peer,
                &reply_to,
                MeerkatMessage::AbortResponse { request_id },
            )
            .await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = manager.abort_participant(&tid) => {},
            _ = script => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert!(manager.txns.is_empty());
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
        let mut declared = parse_string("service r { pub def y = s.x; }", &mut m.interner).unwrap();
        declared.append(&mut m.unified_ast);
        m.unified_ast = declared;
        parse_string("update r { pub def y = 1; }", &mut m.interner).unwrap()
    });
    let mut update = crate::runtime::update::Transaction::new(update);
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
        } = receive(&mut peer).await
        else {
            panic!("expected the lock group's request for `r`");
        };
        send(&mut peer, &address.0, lock_input(9910, &txn_id, "s", "x")).await;
        assert!(matches!(
            receive(&mut peer).await,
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
        let MeerkatMessage::UpdateServiceRequest { request_id, .. } = receive(&mut peer).await
        else {
            panic!("expected the forwarded update");
        };
        send(&mut peer, &address.0, lock_input(9911, &txn_id, "s", "x")).await;
        let reply = receive(&mut peer).await;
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
        let MeerkatMessage::Commit { request_id, .. } = receive(&mut peer).await else {
            panic!("expected the participant commit");
        };
        // The originator still holds its execution guard here. It must
        // refuse both reuse and a new peer that would miss the commit list.
        for (id, service) in [(9912, "late"), (9913, "s")] {
            send(&mut peer, &address.0, lock_input(id, &txn_id, service, "x")).await;
            assert!(matches!(
                receive(&mut peer).await,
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
            result = manager.apply_update(&mut update) => result,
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
