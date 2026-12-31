//! `@service do expr` ends the same way wherever the services are

use futures::future::join_all;
use meerkat_lib::net::{Address, NetworkActor};
use meerkat_lib::runtime::ast::{ActionStmt, Decl, Expr, Stmt, Value};
use meerkat_lib::runtime::interner::Symbol;
use meerkat_lib::runtime::parser::parse_string;
use meerkat_lib::runtime::testing::{listening, parse_action, parse_resolved, TestNode};
use meerkat_lib::runtime::txn::{CodeVersions, VClock, VarLock};
use meerkat_lib::runtime::update::Transaction;
use meerkat_lib::runtime::{Manager, Node};
use std::collections::HashMap;
use std::future::{pending, Future};
use std::time::{Duration, Instant};

const A: &str = "service a {
    var x = 7; var d = 1; def y = x + 1; def bad = 1 / d; pub def f = fn (n: int) => n + x;
    pub def bump = action { x = x + 1; }; pub def zero = action { d = 0; };
    pub def apply = fn (g: int -> int) => action { x = g(x); };
    pub def run = fn (k: unit) => action { do k; };
    pub def add = fn (x: int) => fn (n: int) => n + x;
    var rec = {f: {g: 3}}; pub def turn = action { rec = {f: {g: 4}}; };
    pub def mk = fn (n: int) => {f: {g: n}}; var fs = {f: (fn (n: int) => n + x)};
    table u { f: int, }; pub def fill = action { insert {f: 1} into u };
}";
const R: &str = "service r { var f = 2; }";
const COUNTER: &str = "var hits = 0; pub def inc = action { hits = hits + 1; };
    pub def dec = action { hits = hits - 1; };";

/// `label | statements | outcome`, the outcome being `ok <a.x> <b.hits> <c.hits>`
/// or `error <text>`. `T` stands for `then b.inc else b.dec`
const ROWS: &str = "
member | @b do (if a.x == 7 T); | ok 7 1 0
def | @b do (if a.y == 8 T); | ok 7 1 0
member after a write | do a.bump; @b do (if a.x == 8 T); | ok 8 1 0
def after a write | do a.bump; @b do (if a.y == 9 T); | ok 8 1 0
branches that name other services | @b do (if a.x == 7 then c.inc else a.bump); @b do (if a.x == 0 then a.bump else c.inc); | ok 7 0 2
member in a list and in a loop | @b do action { for n in [a.x] { do (if n == a.x T); } }; | ok 7 1 0
local, latest binding | let n = 1; let n = 3; @b do (if n == 3 T); | ok 7 1 0
local that hides a page | let p = (<p>hi</p>); let p = 1; @b do (if p == 1 T); | ok 7 1 0
local named like a member of both | let x = 9; @b do (if x == 9 T); | ok 7 1 0
field of a local, service of that name | let r = {f: 1}; @b do (if r.f == 1 T); | ok 7 1 0
service no local hides | @b do (if r.f == 2 T); | ok 7 1 0
record bound in the operand | @b do action { let r = {f: 1}; assert(r.f == 1); do b.inc; }; | ok 7 1 0
loop variable in the operand | @b do action { for r in [{f: 1}] { assert(r.f == 1); do b.inc; } }; | ok 7 1 0
field of a local in a literal | let r = {f: 1}; @b do action { assert(r.f == 1); do b.inc; }; | ok 7 1 0
field of a local through an enclosing literal | let r = {f: 1}; do action { @b do (if r.f == 1 T); }; | ok 7 1 0
field of a record member | @b do (if a.rec.f.g == 3 T); | ok 7 1 0
field of a record member after a write | do a.turn; @b do (if a.rec.f.g == 4 T); | ok 7 1 0
field of a record member after a write there | @b do action { do a.turn; assert(a.rec.f.g == 4); do b.inc; }; | ok 7 1 0
field of a record member, in a function | let g = fn (n: int) => a.rec.f.g + n; @b do (if g(1) == 4 T); | ok 7 1 0
field of a record member, at a third node | @b do action { @c do (if a.rec.f.g == 3 then c.inc else c.dec); }; | ok 7 0 1
field of a result | @b do (if a.mk(4).f.g == 4 T); | ok 7 1 0
field of a field of a local, service of that name | let r = {f: {g: 5}}; @b do action { assert(r.f.g == 5); do b.inc; }; | ok 7 1 0
field of a field of a local, member of that name | let rec = {f: {g: 5}}; @b do (if rec.f.g == 5 T); | ok 7 1 0
function member | @b do (if a.f(1) == 8 T); | ok 7 1 0
function local | let g = a.f; @b do (if g(1) == 8 T); | ok 7 1 0
functions in a list | let gs = [a.f]; @b do action { for g in gs { do (if g(1) == 8 T); } }; | ok 7 1 0
function in a record | let r = {g: a.f}; @b do action { let g = r.g; do (if g(1) == 8 T); }; | ok 7 1 0
function in a function | let g = fn (n: int) => n + a.x; let h = fn (n: int) => g(n); @b do (if h(1) == 8 T); | ok 7 1 0
field of a local in a function, service of that name | let r = {f: 1}; let g = fn (n: int) => r.f + n; @b do (if g(1) == 2 T); | ok 7 1 0
function over a table, its row named like a service | do a.fill; let g = fn (k: int) => map (r in u where r.f == k) (r.f); @b do action { for v in g(1) { do b.inc; } }; | ok 7 1 0
function that folds a table, naming services | do a.fill; let g = fn (k: int) => fold(u.f, fn (p: int, v: int) => p + v + a.x, a.x + k); @b do (if g(0) == 15 T); | ok 7 1 0
function that maps a table, naming services | do a.fill; let g = fn (k: int) => map (w in u where w.f + a.x == k) (w.f + a.x); @b do action { for v in g(8) { do (if v == 8 T); } }; | ok 7 1 0
function that makes actions from a table, its row used at a third node | do a.fill; let g = fn (k: int) => map (w in u where w.f == k) (action { @c do (if w.f == 1 then c.inc else c.dec); }); @b do action { for act in g(1) { do act; } }; | ok 7 0 1
function with a local that hides a page | let p = (<p>hi</p>); let p = 1; let g = fn (n: int) => n + p; @b do (if g(1) == 2 T); | ok 7 1 0
function that writes its own service | let g = fn () => action { x = 42; }; @b do g(); | ok 42 0 0
function that writes a function, naming a service | let g = fn () => action { fs = {f: (fn (n: int) => n + r.f)}; }; @b do g(); do b.put(fs.f); @b do (if b.kept(1) == 3 T); | ok 7 1 0
function that names services | let pick = fn (k: int) => if k == 1 T; @b do pick(1); | ok 7 1 0
function in a record member, handed on | @b do b.put(a.fs.f); do (if b.kept(1) == 8 T); | ok 7 1 0
local named like a member of the target | let hits = 4; @b do action { assert(hits == 4); do b.inc; }; | ok 7 1 0
local named like a member of the target, in a function | let hits = 4; let g = fn (n: int) => hits + n; @b do (if g(1) == 5 T); | ok 7 1 0
local named like a member of the target, in a function made there | let hits = 4; @b do action { let g = fn (n: int) => hits + n; do (if g(1) == 5 T); }; | ok 7 1 0
function with a local named like a member of its service | let g = a.add; @b do action { let h = g(1); do (if h(1) == 2 T); }; | ok 7 1 0
action local | let act = a.bump; @b do act; | ok 8 0 0
literal writes, then reads | @b do action { do a.bump; assert(a.x == 8); do b.inc; }; | ok 8 1 0
failing read in the branch not taken | do a.zero; @b do (if a.x == 7 then b.inc else (if a.bad == 1 T)); | ok 7 1 0
failing read in the branch taken | do a.zero; @b do (if a.bad == 1 T); | error Division by zero
nested | @b do action { @c do c.inc; do b.inc; }; | ok 7 1 1
nested, with a local and a member of the caller | let n = 3; @b do action { @c do (if a.x + n == 10 then c.inc else c.dec); }; | ok 7 0 1
back to the caller from there | @b do action { @a do a.bump; do b.inc; }; | ok 8 1 0
loop | for i in [1, 2] { @b do b.inc; } | ok 7 2 0
action made there, run from another node | @b do action { let k = action { do (if a.x == 7 T); }; @a do k; }; | ok 7 1 0
function made there, called from another node | @b do action { let m = fn () => action { do (if a.x == 7 T); }; @a do m(); }; | ok 7 1 0
action handed to a function of the caller | @b do a.run(action { do (if a.x == 7 T); }); | ok 7 1 0
function stored there, called from here | @b do b.keep(fn () => action { do (if a.x == 7 T); }); do b.made(); | ok 7 1 0
action stored there, run from here | @b do b.store(action { do (if a.x == 7 T); }); do b.stored; | ok 7 1 0
function stored there, of the caller | @b do b.put(fn (n: int) => n + a.x); do (if b.kept(1) == 8 T); | ok 7 1 0
function stored there, of the target | @b do b.put(fn (n: int) => n + b.x); do (if b.kept(1) == 6 T); | ok 7 1 0
function through two nodes, its action home | let g = fn () => action { x = a.y + 1; }; @b do action { @c do g(); }; | ok 9 0 0
sees what it did there | @b do b.inc; @b do (if b.hits == 1 T); | ok 7 2 0
back home after it | @b do b.inc; x = 9; | ok 9 1 0
failure at home undoes all | @b do action { do b.inc; @c do c.inc; do a.bump; assert(c.hits == 1); }; assert(false); | error false
failure at the third undoes all | @b do action { do b.inc; @c do action { do c.inc; assert(false); }; }; | error false
";

/// The node running the statements, and the nodes hosting `b` and `c` when
/// they are elsewhere, each with decoys of services of the first
struct World {
    a: TestNode,
    others: Vec<TestNode>,
    addresses: Vec<Address>,
}

async fn serving<T>(others: &mut [TestNode], operation: impl Future<Output = T>) -> T {
    let serve = async {
        join_all(others.iter_mut().map(|node| node.serve())).await;
        pending::<()>().await
    };
    tokio::select! {
        output = operation => output,
        () = serve => unreachable!(),
    }
}

/// Start the services of `source` named in `keep` (all, if empty) from the
/// program the static checks of the whole resolve, without the action `go`,
/// whose body is returned. As the CLI does, a node's address is set before
/// its services exist
async fn start(
    source: &str,
    keep: &[&str],
    net: Option<(NetworkActor, Address)>,
) -> Result<(TestNode, Vec<ActionStmt>), String> {
    let mut node = Node::new();
    node.unified_ast = parse_string(source, &mut node.interner)?;
    node.static_checks().map_err(|e| format!("static: {e}"))?;
    let mut ast = node.resolved_local_program();
    let mut go = Vec::new();
    ast.retain_mut(|stmt| {
        let Stmt::Service { name, decls } = stmt else {
            return true;
        };
        decls.retain(|decl| match decl {
            Decl::DefDecl {
                name,
                val: Expr::Action(stmts),
                ..
            } if node.interner.get(*name) == "go" => {
                go = stmts.clone();
                false
            }
            _ => true,
        });
        keep.is_empty() || keep.contains(&node.interner.get(*name))
    });
    let mut manager = Manager::new(node.interner);
    manager.local = true;
    if let Some((net, address)) = net {
        manager.network = Some(net);
        manager.set_local_address(address.0);
    }
    manager.install_unified_ast(ast.clone());
    let mut node = TestNode::from_manager(manager);
    for stmt in ast {
        if let Stmt::Service { name, decls } = stmt {
            let created = node.create_service(name, decls).await;
            created.map_err(|e| e.to_string())?;
        }
    }
    Ok((node, go))
}

/// A listening node running `source`
async fn hosting(source: &str) -> (TestNode, Address) {
    let net = listening().await;
    let address = net.1.clone();
    let (node, _) = start(source, &[], Some(net)).await.unwrap();
    (node, address)
}

/// `body` as an action of `a`, name-resolved but not type-checked, as REPL
/// input is
fn parse(node: &mut TestNode, body: &str) -> Result<Vec<ActionStmt>, String> {
    node.with(|m| parse_action(m, "a", &[], body))
}

impl World {
    /// The services, on one node or `apart`, and `body`, `checked` with them or
    /// given to the running node
    async fn new(
        apart: bool,
        checked: bool,
        body: &str,
    ) -> Result<(Self, Vec<ActionStmt>), String> {
        let go = format!("pub def go = action {{ {body} }}; }}");
        let a = if checked {
            format!("{}{go}", A.strip_suffix('}').unwrap())
        } else {
            A.to_string()
        };
        let b = format!(
            "service b {{ var x = 5; {COUNTER}
            var kept = fn (n: int) => n; pub def put = fn (h: int -> int) => action {{ kept = h; }};
            var made = fn () => action {{ hits = 0; }}; var stored = action {{ hits = 0; }};
            pub def keep = fn (h: () -> unit) => action {{ made = h; }};
            pub def store = fn (h: unit) => action {{ stored = h; }};
            table t {{ v: int, }}; pub def add = action {{ insert {{v: 5}} into t }};
            var grow = fn (n: int) => fold(t.v, fn (a: int, v: int) => a + v, n + hits); def d = grow(1);
            pub def set = fn (h: int -> int) => action {{ grow = h; }};
            pub def sum = fn () => fn (n: int) => fold(t.v, fn (a: int, v: int) => a + v, n);
            pub def step = fn (n: int) => n + r.f; }}"
        );
        let c = format!("service c {{ {COUNTER} }}");
        let source = format!("{R} {b} {c} {a}");
        let (mut others, mut addresses) = (Vec::new(), Vec::new());
        let (mut a, mut stmts) = if apart {
            let decoy = A
                .replace("var x = 7", "var x = 100")
                .replace("g: 3", "g: 30");
            let r = R.replace('2', "3");
            for hosted in [format!("{r} {b} {decoy}"), c + &decoy] {
                let (node, address) = hosting(&hosted).await;
                others.push(node);
                addresses.push(address);
            }
            let net = Some(listening().await);
            let (mut a, go) = if checked {
                start(&source, &["a", "r"], net).await?
            } else {
                start(&format!("{R} {A}"), &[], net).await?
            };
            a.import("b", &addresses[0]);
            a.import("c", &addresses[1]);
            let [b, c] = a.syms(["b", "c"]);
            a.with(|m| assert!(!m.services.contains_key(&b) && !m.services.contains_key(&c)));
            (a, go)
        } else {
            start(&source, &[], None).await?
        };
        if !checked {
            stmts = parse(&mut a, body)?;
        }
        let world = Self {
            a,
            others,
            addresses,
        };
        Ok((world, stmts))
    }

    /// Run the statements as one action with home `a`
    async fn run(&mut self, stmts: &[ActionStmt]) -> Result<(), String> {
        let a = self.a.sym("a");
        let run = tokio::time::timeout(Duration::from_secs(20), self.a.execute_action(a, stmts));
        match serving(&mut self.others, run).await {
            Ok(result) => result.map_err(|e| e.to_string()),
            Err(_) => Err("TIMEOUT".to_string()),
        }
    }

    /// Run `body` and check that nothing is left behind
    async fn go(&mut self, body: &str) -> Result<(), String> {
        let stmts = parse(&mut self.a, body)?;
        let result = self.run(&stmts).await;
        self.assert_clean().await.unwrap();
        result
    }

    /// Create a def on `a` that calls the function `b` keeps
    async fn create_e(&mut self) -> Result<(), String> {
        let e = "service e { def h = b.kept(1); }";
        let parsed = self.a.with(|m| parse_resolved(m, e))?;
        let Some(Stmt::Service { name, decls }) = parsed.into_iter().next() else {
            panic!("expected a service");
        };
        let create = self.a.create_service(name, decls);
        let created = serving(&mut self.others, create).await;
        created.map_err(|e| e.to_string())
    }

    async fn serve_briefly(&mut self) {
        let nodes = std::iter::once(&mut self.a).chain(&mut self.others);
        let served = join_all(nodes.map(|node| node.serve()));
        let _ = tokio::time::timeout(Duration::from_millis(1), served).await;
    }

    /// Serve until `service.var` is `val`: updates arrive on their own
    async fn becomes(&mut self, service: &str, var: &str, val: i32) {
        let reached = tokio::time::timeout(Duration::from_secs(5), async {
            while self.int(service, var) != val {
                self.serve_briefly().await;
            }
        });
        let timed_out = reached.await.is_err();
        let last = self.int(service, var);
        assert!(!timed_out, "{service}.{var} is {last}, not {val}");
    }

    /// Serve until no node holds a transaction, then check that no var is locked
    async fn assert_clean(&mut self) -> Result<(), &'static str> {
        let quiet = |n: &mut TestNode| n.with(|m| m.txns.is_empty());
        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            while !(quiet(&mut self.a) && self.others.iter_mut().all(quiet)) {
                self.serve_briefly().await;
            }
        })
        .await;
        settled.map_err(|_| "a transaction leaked")?;
        let unlocked = std::iter::once(&mut self.a)
            .chain(&mut self.others)
            .all(|node| {
                node.with(|m| {
                    let mut vars = m.services.values().flat_map(|s| s.vars.values());
                    vars.all(|var| matches!(var.lock, VarLock::Unlocked))
                })
            });
        unlocked.then_some(()).ok_or("a lock leaked")
    }

    /// `service.var`, on the node that hosts the real `service`
    fn int(&mut self, service: &str, var: &str) -> i32 {
        let hosted = ["b", "c"].iter().position(|name| *name == service);
        let other = hosted.and_then(|i| self.others.get_mut(i));
        let node = other.unwrap_or(&mut self.a);
        let [service, var] = node.syms([service, var]);
        let Value::Int { val } = node.stored_value(service, var) else {
            panic!("not an int");
        };
        val
    }

    fn decoys(&mut self) -> Vec<(HashMap<Symbol, Value>, HashMap<Symbol, Expr>)> {
        let mut found = Vec::new();
        for node in &mut self.others {
            for name in ["a", "r"] {
                let symbol = node.sym(name);
                found.extend(node.with(|m| {
                    let service = m.services.get(&symbol)?;
                    let vars = service.vars.iter();
                    let vars = vars.map(|(name, var)| (*name, var.value.clone()));
                    Some((vars.collect(), service.defs.clone()))
                }));
            }
        }
        found
    }
}

async fn row_differs(apart: bool, checked: bool, body: &str, outcome: &str) -> Option<String> {
    let (mut world, stmts) = match World::new(apart, checked, body).await {
        Ok(started) => started,
        Err(e) => return Some(e),
    };
    let decoys = world.decoys();
    let result = world.run(&stmts).await;
    if let Err(e) = world.assert_clean().await {
        return Some(format!("{e}, after {result:?}"));
    }
    if world.decoys() != decoys {
        return Some(format!("a decoy changed, after {result:?}"));
    }
    let state = [("a", "x"), ("b", "hits"), ("c", "hits")]
        .map(|(service, var)| world.int(service, var).to_string())
        .join(" ");
    let as_expected = match (&result, outcome.strip_prefix("error ")) {
        (Ok(()), None) => outcome == format!("ok {state}"),
        (Err(e), Some(text)) => e.contains(text) && state == "7 0 0",
        _ => false,
    };
    (!as_expected).then(|| format!("{result:?}, state {state}"))
}

#[tokio::test]
async fn table_of_every_placement_and_code() {
    let rows = ROWS.trim().lines();
    let (mut run, mut differ) = (0, Vec::new());
    for (apart, checked) in [(false, true), (false, false), (true, true), (true, false)] {
        for row in rows.clone() {
            let [label, body, outcome] = row.split(" | ").collect::<Vec<_>>()[..] else {
                panic!("bad row: {row}");
            };
            let body = body.replace(" T", " then b.inc else b.dec");
            if let Some(actual) = row_differs(apart, checked, &body, outcome).await {
                differ.push(format!(
                    "[{label}] apart={apart} checked={checked}: {actual}"
                ));
            }
            run += 1;
        }
    }
    assert_eq!(run, 4 * rows.count());
    assert!(differ.is_empty(), "differ:\n{}", differ.join("\n"));
}

#[tokio::test]
async fn a_chained_write_is_seen_by_a_later_read() {
    let chain = "service b { pub def chain = action { do a.bump; }; }";
    let mut node = TestNode::new(&format!("{A} {chain}")).await;
    let body = "@b do action { do b.chain; assert(a.x == 8); };";
    let stmts = parse(&mut node, body).unwrap();
    let a = node.sym("a");
    node.execute_action(a, &stmts).await.unwrap();
}

#[tokio::test]
async fn refused_before_it_runs() {
    for body in [
        "@nosuch do b.inc;",
        "let k = 1; @k do b.inc;",
        "@b do (if x == 7 then b.inc else b.dec);",
    ] {
        let refused = World::new(false, true, body).await;
        assert!(refused.is_err_and(|e| e.starts_with("static:")), "{body}");
    }
    for body in [
        "@b do action { x = 1; };",
        "@b do action { insert {v: 1} into t };",
        "@b do action { for i in [1] { x = i; } };",
        "@b do action { do action { x = 1; }; };",
        "@b do action { let k = action { x = 1; }; do k; };",
        "@b do (fn () => action { x = 1; })();",
    ] {
        let error = parse_string(body, &mut Node::new().interner).unwrap_err();
        assert!(error.contains(Expr::LOCATED_WRITE_ERROR), "{body}: {error}");
    }
    for apart in [false, true] {
        for (body, offender) in [
            ("@nosuch do b.inc;", "nosuch"),
            ("@b do nosuch.inc;", "nosuch"),
            ("@b do (if x == 7 then b.inc else b.dec);", "'x'"),
            ("@b do (if a == 1 then b.inc else b.dec);", "'a'"),
            ("@b do action { x; };", "'x'"),
            (
                "@b do action { do (if x == 7 then b.inc else b.dec); let x = 7; };",
                "'x'",
            ),
            ("@b do action { let p = (<p>{x}</p>); };", "'x'"),
            ("@b do action { let n = fold(u.f, b.step, 0); };", "'u'"),
            (
                "@b do action { for v in map (r in u where true) (1) {} };",
                "'u'",
            ),
            ("@b do (if 1 == 2 then nosuch.inc else b.inc);", "nosuch"),
            (
                "let g = fn () => action { @c do (if x == 7 then c.inc else c.dec); }; @b do g();",
                "'x'",
            ),
        ] {
            let (mut world, _) = World::new(apart, false, "").await.unwrap();
            let error = match parse(&mut world.a, body) {
                // Name resolution refuses an unknown service
                Err(error) => error,
                Ok(stmts) => {
                    let a = world.a.sym("a");
                    // No other node is served, so this error is found before
                    // anything is sent
                    let run = world.a.execute_action(a, &stmts);
                    let run = tokio::time::timeout(Duration::from_secs(1), run).await;
                    run.expect("sent").unwrap_err().to_string()
                }
            };
            assert!(error.contains(offender), "apart={apart} {body}: {error}");
            assert_eq!(world.int("b", "hits"), 0, "{body}");
        }
    }
}

#[tokio::test]
async fn a_bare_name_in_the_operand_is_a_local() {
    let table = [
        ("@nosuch do b.inc;", Some("'nosuch'")),
        ("@b do (if x == 7 T);", Some("'x'")),
        ("@b do (if rec.f.g == 3 T);", Some("'rec'")),
        (
            "@b do action { @c do (if x == 7 then c.inc else c.dec); };",
            Some("'x'"),
        ),
        ("@b do (if a.x == 7 T);", None),
        ("@b do (if a.rec.f.g == 3 T);", None),
        ("let n = 7; @b do (if n == 7 T);", None),
        ("let x = 9; @b do (if x == 9 T);", None),
        (
            "@b do action { let x = 9; assert(x == 9); do b.inc; };",
            None,
        ),
        ("assert(x == 7); @b do b.inc;", None),
    ];
    let members = A.strip_suffix('}').unwrap();
    for (body, offender) in table {
        let body = body.replace(" T", " then b.inc else b.dec");
        for a in [
            format!("{members} pub def go = action {{ {body} }}; }}"),
            format!("{A} @test(a) {{ {body} }}"),
        ] {
            let source = format!("service b {{ {COUNTER} }} service c {{ {COUNTER} }} {a}");
            let error = start(&source, &[], None).await.err();
            let as_expected = match (&error, offender) {
                (None, None) => true,
                (Some(e), Some(name)) => e.starts_with("static:") && e.contains(name),
                _ => false,
            };
            assert!(as_expected, "{body}: {error:?}");
        }
    }
}

#[tokio::test]
async fn a_service_its_node_does_not_have_is_refused() {
    let (mut world, _) = World::new(true, false, "").await.unwrap();
    world.a.import("ghost", &world.addresses[0]);
    let error = world.go("@ghost do b.inc;").await.unwrap_err();
    assert!(error.contains("ghost"), "{error}");
    // The target must not send to itself and wait for no answer
    for body in [
        "@b do (if ghost.x == 1 then b.inc else b.dec);",
        "@b do action { @ghost do b.inc; };",
    ] {
        let started = Instant::now();
        let error = world.go(body).await.unwrap_err();
        assert!(error.contains("'ghost' not found"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(1), "{error}");
    }
    assert_eq!(world.int("b", "hits"), 0);
}

#[tokio::test]
async fn a_function_of_the_target_keeps_its_meaning() {
    let (mut world, _) = World::new(true, false, "").await.unwrap();
    world.go("@b do a.apply(b.step);").await.unwrap();
    assert_eq!(world.int("a", "x"), 10);
    // A plain `do` changes no name in it, so it is right again at its home
    let body = "do b.put(b.step); @b do (if b.kept(1) == 4 then b.inc else b.dec);";
    world.go(body).await.unwrap();
    assert_eq!(world.int("b", "hits"), 1);
}

#[tokio::test]
async fn a_service_the_target_imports() {
    let (mut world, _) = World::new(true, false, "").await.unwrap();
    let other = "service dep { var k = 1; }
        service other { var x = 1; pub def f = fn (n: int) => n + dep.k; }";
    let (node, address) = hosting(other).await;
    world.others.push(node);
    world.others[0].import("other", &address);
    // The `dep` that `b` imports is not the one `f` names
    let elsewhere = world.addresses[1].clone();
    world.others[0].import("dep", &elsewhere);
    // As the browser client does: at the node's address, without the name
    let other = world.a.sym("other");
    let at = world.addresses[0].clone();
    world.a.with(|m| m.remote_services.insert(other, at));
    let body = "@b do (if other.x == 1 && other.f(1) == 2 then b.inc else b.dec);";
    world.go(body).await.unwrap();
    assert_eq!(world.int("b", "hits"), 1);
}

#[tokio::test]
async fn a_node_known_by_another_address() {
    let (net, real) = listening().await;
    let peer = &real.0[real.0.find("/p2p/").unwrap()..];
    let called = Address::new(format!("/ip4/127.0.0.1/tcp/1{peer}"));
    let b = "service b { var hits = 0; pub def mk = fn () => action { hits = hits + 1; }; }";
    let (b, _) = start(b, &[], Some((net, called))).await.unwrap();
    let (mut a, _) = hosting(A).await;
    a.import("b", &real);
    let mut world = World {
        a,
        others: vec![b],
        addresses: vec![real],
    };
    world.go("let act = b.mk(); @b do act;").await.unwrap();
    assert_eq!(world.int("b", "hits"), 1);
}

#[tokio::test]
async fn defs_follow_a_stored_function() {
    for apart in [false, true] {
        // `b` imports none of `a` and `c`; the node of `e` imports all it names
        for (service, var, change, before) in [
            ("a", "x", "do a.bump;", 8),
            ("c", "hits", "do c.inc;", 1),
            ("b", "hits", "do b.inc;", 1),
        ] {
            let (mut world, _) = World::new(apart, false, "").await.unwrap();
            let put = format!("@b do b.put(fn (n: int) => n + {service}.{var});");
            world.go(&put).await.unwrap();
            world.create_e().await.unwrap();
            world.becomes("e", "h", before).await;
            world.go(change).await.unwrap();
            world.becomes("e", "h", before + 1).await;
        }
        // A transaction computes the def anew, with the value that is stored
        let (mut world, _) = World::new(apart, false, "").await.unwrap();
        let put = "@b do b.put(fn (n: int) => b.step(n));";
        world.go(put).await.unwrap();
        world.create_e().await.unwrap();
        let read = format!("assert(e.h == {});", world.int("e", "h"));
        world.go(&read).await.unwrap();
        // A def of the target itself
        let (mut world, _) = World::new(apart, false, "").await.unwrap();
        let set = "@b do b.set(fn (n: int) => n + b.hits + 1);";
        world.go(set).await.unwrap();
        world.becomes("b", "d", 2).await;
        world.go("do b.inc;").await.unwrap();
        world.becomes("b", "d", 3).await;
        // Its own function, back from the caller, names its table bare
        world.go("let f = b.sum(); @b do b.set(f);").await.unwrap();
        world.go("do b.add;").await.unwrap();
        world.becomes("b", "d", 6).await;
    }
}

#[tokio::test]
async fn a_def_over_an_unknown_service_is_refused() {
    let dependency = "/a.x', a service this node neither hosts nor imports";
    let (mut world, _) = World::new(true, false, "").await.unwrap();
    let put = "@b do b.put(fn (n: int) => n + a.x);";
    world.go(put).await.unwrap();
    // A code update on the node of `b`, which imports no `a`
    let update = "update b { def late = kept(1); }";
    let b = &mut world.others[0];
    let ast = b.with(|m| parse_string(update, &mut m.interner)).unwrap();
    let apply = b.apply_update(Transaction::new(ast));
    let error = serving(std::slice::from_mut(&mut world.a), apply).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains(dependency), "{error}");
    let [b, late] = world.others[0].syms(["b", "late"]);
    let has_late = world.others[0].with(|m| m.services[&b].defs.contains_key(&late));
    assert!(!has_late);
    world.go("do b.inc;").await.unwrap();
    assert_eq!(world.int("b", "hits"), 1);
    // A node that imports `b` and not `a`
    let (mut c, _) = hosting("service unused {}").await;
    c.import("b", &world.addresses[0]);
    world.others.push(std::mem::replace(&mut world.a, c));
    let error = world.create_e().await.unwrap_err();
    assert!(error.contains(dependency), "{error}");
}

#[tokio::test]
async fn typed_at_the_repl() {
    let typed = "let n = 1; let h = fn (k: int) => k + n; let r = {f: 1};
        @b do (if h(r.f) == 2 then b.inc else b.dec);
        let m = fn () => action { do b.inc; }; @b do m();";
    for apart in [false, true] {
        let (mut world, stmts) = World::new(apart, false, typed).await.unwrap();
        let (mut env, mut clock) = (Vec::new(), VClock::new());
        let mut code_history = CodeVersions::new();
        for stmt in &stmts {
            let run = world.a.execute_statement(
                Symbol::empty(),
                stmt,
                &mut env,
                &mut clock,
                &mut code_history,
            );
            serving(&mut world.others, run).await.unwrap();
        }
        for more in [
            // An action typed here has no home, so `b` cannot run it
            "let act = action { do b.inc; }; @b do act;",
            // A function typed here has no members to write
            "let w = fn (hits: int) => action { hits = hits + 1; }; @b do w(3);",
        ] {
            for (i, stmt) in parse(&mut world.a, more).unwrap().iter().enumerate() {
                let run = (world.a).execute_statement(
                    Symbol::empty(),
                    stmt,
                    &mut env,
                    &mut clock,
                    &mut code_history,
                );
                let run = tokio::time::timeout(Duration::from_secs(1), run);
                let result = serving(&mut world.others, run).await.expect("no answer");
                assert_eq!(result.is_err(), i == 1, "apart={apart} {more}");
            }
        }
        world.assert_clean().await.unwrap();
        assert_eq!(world.int("b", "hits"), 2, "apart={apart}");
    }
}
