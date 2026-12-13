//! Unit and integration tests for the Imports state machine.

use std::collections::HashMap;
use std::path::Path;

use meerkat_lib::runtime::ast::Stmt;
use meerkat_lib::runtime::imports::Imports;
use meerkat_lib::runtime::interner::Interner;
use meerkat_lib::runtime::parser;
use meerkat_lib::runtime::testing::TestNode;
use meerkat_lib::runtime::update::Transaction as CodeUpdate;

/// Test that local imports resolve transitively and circular
/// imports terminate cleanly without infinite recursion
#[test]
fn test_imports_local_resolution_and_circular_prevention() {
    let mut interner = Interner::new();
    let sym_b = interner.insert("B");
    let sym_a = interner.insert("A");
    let base_ast = vec![
        Stmt::Import {
            path: "B.mkt".to_string(),
            service_name: sym_b,
        },
        Stmt::Service {
            name: sym_a,
            decls: Vec::new(),
        },
    ];

    let mut remote_map = HashMap::new();
    remote_map.insert("B".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

    let (mut imports, initial_cmds) = Imports::new(
        &mut interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");

    assert_eq!(initial_cmds.len(), 1);
    assert!(!imports.is_done());

    // Feed remote source B which imports A (circular dependency)
    let source_b = "import A\nservice B {\n    var y = 0;\n}";
    let new_cmds = imports
        .on_recv_source(source_b, "B", Path::new(""))
        .expect("on_recv_source success");

    // Since A was registered in base_ast, circular import for A generates 0 new commands
    assert!(new_cmds.is_empty());
    assert!(imports.is_done());

    let (final_ast, _) = imports.finalize().expect("finalize");
    let has_service_b = final_ast.iter().any(|stmt| {
        if let Stmt::Service { name, .. } = stmt {
            interner.get(*name) == "B"
        } else {
            false
        }
    });

    assert!(has_service_b);
}

/// Test that remote imports mapped via remote_url_map queue network
/// commands instead of attempting local disk resolution
#[test]
fn test_imports_remote_queuing() {
    let mut interner = Interner::new();
    let sym_b = interner.insert("B");
    let base_ast = vec![Stmt::Import {
        path: "B.mkt".to_string(),
        service_name: sym_b,
    }];

    let mut remote_map = HashMap::new();
    remote_map.insert("B".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

    let (imports, initial_cmds) = Imports::new(
        &mut interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");

    assert!(!imports.is_done());
    assert_eq!(initial_cmds.len(), 1);
    assert_eq!(initial_cmds[0].1, "B");
}

/// Verify local resolution followed by static analysis checks
/// (name resolution and type checking) over the AST in memory
#[test]
fn test_imports_local_then_static_checks() {
    let mut node = meerkat_lib::runtime::node::Node::new();

    let source_a = "service A {\n    pub def val_a = B.val_b;\n}";
    let source_b = "service B {\n    pub def val_b = 42;\n}";

    let mut stmts = parser::parse_string(source_a, &mut node.interner).expect("parse source A");
    let stmts_b = parser::parse_string(source_b, &mut node.interner).expect("parse source B");
    stmts.extend(stmts_b);

    let res = node.run_static_checks(&stmts);
    assert!(res.is_ok());
}

/// Verify that `on_recv_source` dynamically parses remote source text,
/// merges it into the state machine, and passes static analysis checks
#[test]
fn test_imports_on_recv_source_merges_and_resolves() {
    let mut node = meerkat_lib::runtime::node::Node::new();
    let sym_b = node.interner.insert("B");
    let base_ast = vec![Stmt::Import {
        path: "B.mkt".to_string(),
        service_name: sym_b,
    }];

    let mut remote_map = HashMap::new();
    remote_map.insert("B".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

    let (mut imports, _initial_cmds) = Imports::new(
        &mut node.interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");

    let remote_source = "service B {\n    pub def count = 100;\n}";
    let new_cmds = imports
        .on_recv_source(remote_source, "B", Path::new(""))
        .expect("on_recv_source success");

    assert!(new_cmds.is_empty());
    assert!(imports.is_done());

    let (imported_ast, _) = imports.finalize().expect("finalize");
    let mut all_stmts = base_ast;
    all_stmts.extend(imported_ast);

    let res = node.run_static_checks(&all_stmts);
    assert!(res.is_ok());
}

/// Verify that multi-level transitive imports (A -> B -> C) resolve
/// and pass static analysis checks across all service boundaries
#[test]
fn test_imports_transitive_static_checks() {
    let mut node = meerkat_lib::runtime::node::Node::new();

    let source_a = "service A {\n    pub def get_c = B.val_c;\n}";
    let source_b = "service B {\n    pub def val_c = C.val_base;\n}";
    let source_c = "service C {\n    pub def val_base = 99;\n}";

    let mut stmts = parser::parse_string(source_a, &mut node.interner).expect("parse source A");
    let stmts_b = parser::parse_string(source_b, &mut node.interner).expect("parse source B");
    let stmts_c = parser::parse_string(source_c, &mut node.interner).expect("parse source C");
    stmts.extend(stmts_b);
    stmts.extend(stmts_c);

    let res = node.run_static_checks(&stmts);
    assert!(res.is_ok());
}

/// Verify that cross-service cyclic member dependencies are rejected by
/// static checks with a DependencyCycle error in memory without filesystem I/O
#[test]
fn test_imports_network_cycle_static_check_rejection() {
    let mut node = meerkat_lib::runtime::node::Node::new();

    let source_a = "service A {\n    pub def val_a = B.val_b;\n}";
    let source_b = "service B {\n    pub def val_b = A.val_a;\n}";

    let mut stmts =
        parser::parse_string(source_a, &mut node.interner).expect("failed to parse source A");
    let stmts_b =
        parser::parse_string(source_b, &mut node.interner).expect("failed to parse source B");
    stmts.extend(stmts_b);

    let res = node.run_static_checks(&stmts);
    let err_msg = res.expect_err("expected static check error").to_string();
    assert!(err_msg.contains("dependency cycle detected"));
}

/// Test that pending network entries are pruned on retry and when
/// source code is received, and stale send failures are ignored
#[test]
fn test_imports_pending_cleanup() {
    use meerkat_lib::net::MessageId;

    let mut interner = Interner::new();
    let sym_b = interner.insert("B");
    let base_ast = vec![Stmt::Import {
        path: "B.mkt".to_string(),
        service_name: sym_b,
    }];

    let mut remote_map = HashMap::new();
    remote_map.insert("B".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

    let (mut imports, _initial_cmds) = Imports::new(
        &mut interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");

    let msg1 = MessageId(101);
    let msg2 = MessageId(102);

    // Register initial request
    imports.register_sent_command(
        msg1,
        "B".to_string(),
        "/ip4/127.0.0.1/tcp/9000".to_string(),
        0,
    );

    // Register retry request for same service; msg1 should be pruned
    imports.register_sent_command(
        msg2,
        "B".to_string(),
        "/ip4/127.0.0.1/tcp/9000".to_string(),
        1,
    );

    // Assert that msg1 was pruned by registering msg2
    let retry1 = imports
        .on_send_failure(msg1, "test failure")
        .expect("on_send_failure ok");
    assert!(retry1.is_none());

    // Receive source for B; should remove pending entries for B
    let remote_source = "service B {\n    pub def count = 100;\n}";
    let _ = imports
        .on_recv_source(remote_source, "B", Path::new(""))
        .expect("on_recv_source success");

    // Stale failure notifications for completed service yield None
    let retry2 = imports
        .on_send_failure(msg2, "test failure")
        .expect("on_send_failure ok");
    assert!(retry2.is_none());
}

/// Verify that `decode_source_response` validates paths and enforces source
/// length limits, returning `Error::LimitExceeded` for invalid inputs
#[test]
fn test_decode_source_response_validation() {
    use meerkat_lib::net::codec::decode_source_response;
    use meerkat_lib::runtime::limits::MAX_NET_REQUEST_SOURCE_LENGTH;

    // Valid path and source
    let valid_res = decode_source_response("B.mkt", "service B {}");
    assert_eq!(valid_res.expect("valid source response"), "B");

    // Valid path without .mkt extension
    let valid_no_ext = decode_source_response("B", "service B {}");
    assert_eq!(
        valid_no_ext.expect("valid source response without ext"),
        "B"
    );

    // Invalid path containing path traversal
    let invalid_path = decode_source_response("../B.mkt", "service B {}");
    assert!(invalid_path.is_err());

    // Invalid path with bad characters
    let bad_chars = decode_source_response("B-invalid#.mkt", "service B {}");
    assert!(bad_chars.is_err());

    // Oversized source payload
    let oversized_source = "a".repeat(MAX_NET_REQUEST_SOURCE_LENGTH + 1);
    let oversized_res = decode_source_response("B.mkt", &oversized_source);
    assert!(oversized_res.is_err());
}

/// Verify that `on_recv_source` rejects imports exceeding the maximum
/// allowed service count limit with `Error::LimitExceeded`
#[test]
fn test_imports_max_imported_services_limit() {
    use meerkat_lib::runtime::limits::MAX_IMPORTED_SERVICES;

    let mut interner = Interner::new();
    let base_ast = Vec::new();

    // A network arrival is only recorded for a service fetched from a peer
    let remote_map: HashMap<String, String> = (0..MAX_IMPORTED_SERVICES)
        .map(|i| format!("S{}", i))
        .chain(std::iter::once("Overflow".to_string()))
        .map(|name| (name, "/ip4/127.0.0.1/tcp/9000".to_string()))
        .collect();

    let (mut imports, _initial_cmds) =
        Imports::new(&mut interner, remote_map, &base_ast, Path::new(""), "")
            .expect("Imports::new success");

    // Populate visited_services up to the limit
    for i in 0..MAX_IMPORTED_SERVICES {
        let src = format!("service S{} {{}}", i);
        let _ = imports.on_recv_source(&src, &format!("S{}", i), Path::new(""));
    }

    // Exceeding the limit should return Error::LimitExceeded
    let res = imports.on_recv_source("service Overflow {}", "Overflow", Path::new(""));
    assert!(res.is_err());
}

/// A private scratch directory for a test that resolves imports from disk.
fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meerkat_{}_{}_{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn duplicate_service_names_across_disk_imports_are_rejected() {
    let mut results = Vec::new();
    let mut expected = Vec::new();
    for (label, program, files, duplicate) in [
        (
            "duplicate_root_service",
            "import helper\nservice app { var x = 0; } @test(app) { assert(x == 0); }",
            vec![(
                "helper.mkt",
                "service helper { var v = 1; } service app { var y = 1; }",
            )],
            "app",
        ),
        (
            "duplicate_imported_service",
            "import a\nimport b\nservice app { var x = 0; } @test(shared) { assert(v == 2); }",
            vec![
                (
                    "a.mkt",
                    "service a { var q = 0; } service shared { var v = 1; }",
                ),
                (
                    "b.mkt",
                    "service b { var q = 0; } service shared { var v = 2; }",
                ),
            ],
            "shared",
        ),
    ] {
        let dir = unique_temp_dir(label);
        for (file, source) in files {
            std::fs::write(dir.join(file), source).unwrap();
        }
        let mut node = meerkat_lib::runtime::Node::new();
        let base = parser::parse_string(program, &mut node.interner).unwrap();
        let (imports, commands) =
            Imports::new(&mut node.interner, HashMap::new(), &base, &dir, "").unwrap();
        assert!(commands.is_empty());
        let (mut imported, _) = imports.finalize().unwrap();
        imported.extend(base);
        let result = node
            .run_static_checks(&imported)
            .map_err(|error| error.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        results.push(result);
        expected.push(Err(format!(
            "type check error: service '{duplicate}' is declared more than once."
        )));
    }
    assert_eq!(results, expected);
}

/// The service names in `unified_ast`, in order.
fn service_order(node: &meerkat_lib::runtime::Node) -> Vec<String> {
    node.unified_ast
        .iter()
        .filter_map(|s| match s {
            Stmt::Service { name, .. } => Some(node.interner.get(*name).to_string()),
            _ => None,
        })
        .collect()
}

/// The unified AST must place imported services before the importing program.
///
/// `tt::check` walks services in AST order and tracks initialized members in a
/// single flat set, so a member is only usable once its declaration has been
/// checked. An importing service depends on what it imports, never the reverse.
/// When imports were appended after the local program instead, any imported
/// service deriving a `def` from its own `var` failed static checks with a
/// spurious `IllegalDependency` -- which blocked every distributed CLI test.
#[tokio::test]
async fn test_imports_precede_local_program_in_unified_ast() {
    let dir = unique_temp_dir("import_order");

    // The imported service derives a `def` from its own `var`.
    std::fs::write(
        dir.join("dep.mkt"),
        "service dep {\n    var x = 0;\n    pub def y = x + 1;\n}\n",
    )
    .unwrap();
    let main_path = dir.join("main.mkt");
    std::fs::write(
        &main_path,
        "import dep\n\nservice app {\n    pub def z = dep.y * 2;\n}\n",
    )
    .unwrap();

    let mut node = meerkat_lib::runtime::Node::new();
    node.resolve_imports_with_net(main_path.to_str().unwrap(), HashMap::new(), None, None)
        .await
        .expect("imports resolve");

    assert_eq!(
        service_order(&node),
        vec!["dep".to_string(), "app".to_string()],
        "imported services must be checked before the program that imports them"
    );

    // And the ordering is what makes the static checks pass.
    node.static_checks()
        .expect("a def over the imported service's own var must type check");

    std::fs::remove_dir_all(&dir).ok();
}

/// Transitive imports must be ordered by dependency, not by arrival.
///
/// `Imports::on_recv_source` records a file before resolving that file's own
/// imports, so `main -> a -> b` accumulates as `[a, b]` -- the reverse of what
/// `tt::check` needs when `a` reads `b.y`. `finalize` therefore emits modules
/// in post-order over the import graph.
#[tokio::test]
async fn test_transitive_imports_are_dependency_ordered() {
    let dir = unique_temp_dir("nested_import");

    // b is the leaf; a reads b; main reads a.
    std::fs::write(
        dir.join("b.mkt"),
        "service b {\n    var n = 1;\n    pub def y = n + 1;\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("a.mkt"),
        "import b\n\nservice a {\n    pub def q = b.y * 10;\n}\n",
    )
    .unwrap();
    let main_path = dir.join("main.mkt");
    std::fs::write(
        &main_path,
        "import a\n\nservice main_s {\n    pub def r = a.q + 1;\n}\n",
    )
    .unwrap();

    let mut node = meerkat_lib::runtime::Node::new();
    node.resolve_imports_with_net(main_path.to_str().unwrap(), HashMap::new(), None, None)
        .await
        .expect("imports resolve");

    assert_eq!(
        service_order(&node),
        vec!["b".to_string(), "a".to_string(), "main_s".to_string()],
        "a transitive dependency must precede the module that imports it"
    );

    node.static_checks()
        .expect("a chain of imports must type check in dependency order");

    std::fs::remove_dir_all(&dir).ok();
}

/// Both entry points that assemble a unified AST must order imports first.
///
/// `resolve_imports_with_net` and `on_node_startup` build it separately, and
/// `run_static_checks_with_imports` runs the checks through the latter. Fixing
/// only one left the other rejecting the same programs.
#[tokio::test]
async fn test_on_node_startup_also_orders_imports_first() {
    let dir = unique_temp_dir("startup_order");
    std::fs::write(
        dir.join("dep.mkt"),
        "service dep {\n    var x = 0;\n    pub def y = x + 1;\n}\n",
    )
    .unwrap();
    let main_path = dir.join("main.mkt");
    std::fs::write(
        &main_path,
        "import dep\n\nservice app {\n    pub def z = dep.y * 2;\n}\n",
    )
    .unwrap();

    let mut node = meerkat_lib::runtime::Node::new();
    let result = node
        .run_static_checks_with_imports(main_path.to_str().unwrap(), &HashMap::new())
        .await;
    std::fs::remove_dir_all(&dir).ok();
    result.expect("static checks through on_node_startup must accept an imported def over a var");
}

/// The same ordering must hold when the modules arrive over the network.
///
/// Local disk resolution recurses through `record_source`, so the disk test
/// above already exercises the arrival order indirectly. Over the network the
/// replies arrive as separate events, which is the case `Imports` was actually
/// reported for: `main -> a -> b` is recorded as `[a, b]` because a file's own
/// imports are only resolved once that file has been recorded.
#[test]
fn test_network_imports_are_dependency_ordered_regardless_of_arrival() {
    let mut node = meerkat_lib::runtime::Node::new();
    let sym_a = node.interner.insert("a");
    let base_ast = vec![
        Stmt::Import {
            path: "a.mkt".to_string(),
            service_name: sym_a,
        },
        Stmt::Service {
            name: node.interner.insert("main_s"),
            decls: Vec::new(),
        },
    ];

    let mut remote_map = HashMap::new();
    remote_map.insert("a".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());
    remote_map.insert("b".to_string(), "/ip4/127.0.0.1/tcp/9001".to_string());

    let (mut imports, initial_cmds) = Imports::new(
        &mut node.interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_main",
    )
    .expect("Imports::new success");
    assert_eq!(initial_cmds.len(), 1, "only `a` is known at the start");

    // `a` arrives first and only then reveals that it imports `b`.
    let cmds = imports
        .on_recv_source(
            "import b\n\nservice a {\n    pub def q = b.y * 10;\n}",
            "a",
            Path::new(""),
        )
        .expect("on_recv_source a");
    assert_eq!(cmds.len(), 1, "receiving `a` must request `b`");

    let cmds = imports
        .on_recv_source(
            "service b {\n    var n = 1;\n    pub def y = n + 1;\n}",
            "b",
            Path::new(""),
        )
        .expect("on_recv_source b");
    assert!(cmds.is_empty());
    assert!(imports.is_done());

    let order: Vec<String> = imports
        .finalize()
        .expect("finalize")
        .0
        .iter()
        .filter_map(|s| match s {
            Stmt::Service { name, .. } => Some(node.interner.get(*name).to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        vec!["b".to_string(), "a".to_string()],
        "`b` arrived second but `a` reads it, so it must be checked first"
    );
}

/// A peer serves every service the module it sent declares, not just the one
/// that was asked for.
///
/// `-i <url>` names a single slug, so only that service is registered from the
/// command line. But the file the peer returns is the peer's own program: if
/// `a.mkt` declares `a` and `b`, the peer runs both. Nothing else fetches `b`
/// -- recording `a.mkt` marks it visited -- so without this its declarations
/// sit in the unified AST looking exactly like a local import, and startup
/// instantiates a second, divergent copy of a service the peer already serves.
#[test]
fn test_network_module_owns_every_service_it_declares() {
    let mut node = meerkat_lib::runtime::Node::new();
    let sym_a = node.interner.insert("a");
    let base_ast = vec![
        Stmt::Import {
            path: "a.mkt".to_string(),
            service_name: sym_a,
        },
        Stmt::Service {
            name: node.interner.insert("main_s"),
            decls: Vec::new(),
        },
    ];

    let mut remote_map = HashMap::new();
    remote_map.insert(
        "a".to_string(),
        "/ip4/127.0.0.1/tcp/9000/p2p/peer_a/a".to_string(),
    );

    let (mut imports, _cmds) = Imports::new(
        &mut node.interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_main",
    )
    .expect("Imports::new success");

    // One file, two services. Only `a` was ever requested.
    imports
        .on_recv_source(
            "service a {\n    pub def q = b.y * 10;\n}\n\nservice b {\n    pub def y = 2;\n}",
            "a",
            Path::new(""),
        )
        .expect("on_recv_source a");

    let owners = imports.remote_service_owners();

    assert_eq!(
        owners.get("a").map(String::as_str),
        Some("/ip4/127.0.0.1/tcp/9000/p2p/peer_a/a"),
        "the requested service keeps the URL it was registered with"
    );
    assert_eq!(
        owners.get("b").map(String::as_str),
        Some("/ip4/127.0.0.1/tcp/9000/p2p/peer_a/b"),
        "a sibling is served by the same peer, under its own slug"
    );
    assert_eq!(owners.len(), 2, "and nothing else is claimed as remote");
}

/// A name the root program declares itself is served here, whatever a peer's
/// module happens to declare.
///
/// The fetched file is the peer's own program, so it may name a service this
/// program also declares. Claiming that name for the peer would push an entry
/// the user never asked for into the `-i` map, where
/// `Manager::register_remote_services` discards it again -- but reports it as
/// an ignored `-i` flag, naming a URL that was never typed.
#[test]
fn test_root_declarations_are_not_claimed_by_a_peer() {
    let mut node = meerkat_lib::runtime::Node::new();
    let sym_a = node.interner.insert("a");
    let sym_b = node.interner.insert("b");
    let base_ast = vec![
        Stmt::Import {
            path: "a.mkt".to_string(),
            service_name: sym_a,
        },
        // The root program declares `b` itself, and the peer's module below
        // happens to declare a `b` too.
        Stmt::Service {
            name: sym_b,
            decls: Vec::new(),
        },
    ];

    let mut remote_map = HashMap::new();
    remote_map.insert(
        "a".to_string(),
        "/ip4/127.0.0.1/tcp/9000/p2p/peer_a/a".to_string(),
    );

    let (mut imports, _cmds) = Imports::new(
        &mut node.interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_main",
    )
    .expect("Imports::new success");

    imports
        .on_recv_source(
            "service a {\n    pub def q = 1;\n}\n\nservice b {\n    pub def y = 2;\n}",
            "a",
            Path::new(""),
        )
        .expect("on_recv_source a");

    let owners = imports.remote_service_owners();

    assert_eq!(
        owners.get("a").map(String::as_str),
        Some("/ip4/127.0.0.1/tcp/9000/p2p/peer_a/a"),
        "the requested service is still the peer's"
    );
    assert!(
        !owners.contains_key("b"),
        "this program declares `b`, so it is served here, not at the peer"
    );
    let (mut program, _) = imports.finalize().expect("finalize peer imports");
    program.extend(base_ast);
    node.run_static_checks(&program)
        .expect("the local declaration shadows the peer's copy");
}

/// A module read from local disk is served by this node, so it claims nothing.
#[test]
fn test_local_disk_modules_are_not_claimed_as_remote() {
    let dir = unique_temp_dir("local_owner");
    std::fs::write(
        dir.join("dep.mkt"),
        "service dep {\n    pub def x = 1;\n}\n\nservice sibling {\n    pub def z = 2;\n}",
    )
    .expect("write dep.mkt");

    let mut node = meerkat_lib::runtime::Node::new();
    let sym_dep = node.interner.insert("dep");
    let base_ast = vec![
        Stmt::Import {
            path: "dep.mkt".to_string(),
            service_name: sym_dep,
        },
        Stmt::Service {
            name: node.interner.insert("app"),
            decls: Vec::new(),
        },
    ];

    let (imports, _cmds) = Imports::new(
        &mut node.interner,
        HashMap::new(),
        &base_ast,
        dir.as_path(),
        "",
    )
    .expect("Imports::new success");

    assert!(
        imports.remote_service_owners().is_empty(),
        "a local disk import is served by this node, not a peer"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Resolving a local-only program must clear ownership discovered by an
/// earlier network resolution.
///
/// `unified_ast` is replaced on every resolution, so `discovered_remote_services`
/// has to be too, or the two describe different programs. A stale entry is not
/// merely cosmetic: `merge_discovered_remote_services` feeds it into the `-i`
/// map, and `register_and_instantiate_imports` then registers that name as
/// remote instead of instantiating the local file the program actually
/// imports.
#[tokio::test]
async fn test_local_only_resolution_clears_discovered_ownership() {
    let dir = unique_temp_dir("stale_owner");
    std::fs::write(
        dir.join("helper.mkt"),
        "service helper {\n    pub def factor = 5;\n}\n",
    )
    .expect("write helper.mkt");
    std::fs::write(
        dir.join("app.mkt"),
        "import helper\n\nservice app {\n    pub def v = 1;\n}\n",
    )
    .expect("write app.mkt");
    let app_path = dir.join("app.mkt");
    let app_path = app_path.to_str().expect("utf-8 path");

    let mut node = meerkat_lib::runtime::Node::new();

    // What an earlier network resolution on this `Node` would have left
    // behind: a peer claimed to serve `helper`.
    node.discovered_remote_services.insert(
        "helper".to_string(),
        "/ip4/127.0.0.1/tcp/9000/p2p/peer_a/helper".to_string(),
    );

    let local_prog = node.load_file(app_path).expect("app.mkt parses");
    node.resolve_imports_with_net(app_path, HashMap::new(), None, None)
        .await
        .expect("local-only resolution succeeds")
        .static_checks()
        .expect("static checks pass");

    let mut carried = HashMap::new();
    node.merge_discovered_remote_services(&mut carried);
    assert!(
        carried.is_empty(),
        "a local-only resolution owns no remote services, so nothing may be \
         carried over from a previous one: {:?}",
        carried
    );

    let helper = node.interner.insert("helper");
    let mut runtime = node
        .on_runtime_startup(true, None, HashMap::new(), &local_prog)
        .await
        .expect("startup succeeds");

    runtime.with(|manager| {
        assert!(
            !manager.remote_services.contains_key(&helper),
            "this program imports `helper` from local disk, so no peer owns it"
        );
        assert!(
            manager.services.contains_key(&helper),
            "and it must be instantiated here"
        );
    });

    std::fs::remove_dir_all(&dir).ok();
}

/// #204: when retries run out, the error says why the last attempt failed,
/// not just that it did
#[test]
fn test_import_retry_exhaustion_reports_the_cause() {
    use meerkat_lib::net::MessageId;
    use meerkat_lib::runtime::limits::MAX_IMPORT_RETRIES;

    // Parsed rather than built, so the test doesn't depend on the shape of
    // `Stmt::Import`
    let mut interner = Interner::new();
    let base_ast = parser::parse_string("import B\n", &mut interner).expect("parse import");
    let mut remote_map = HashMap::new();
    remote_map.insert("B".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());
    let (mut imports, _initial_cmds) = Imports::new(
        &mut interner,
        remote_map,
        &base_ast,
        Path::new(""),
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");

    let cause = "ProtocolError(\"Outgoing connection failed: WrongPeerId\")";
    let mut retry = 0;
    loop {
        let msg_id = MessageId(1000 + u64::from(retry));
        imports.register_sent_command(
            msg_id,
            "B".to_string(),
            "/ip4/127.0.0.1/tcp/9000".to_string(),
            retry,
        );
        match imports.on_send_failure(msg_id, cause) {
            Ok(Some((_, _, _, next))) => retry = next,
            Ok(None) => panic!("B is still pending, so a failure must be retried"),
            Err(e) => {
                assert_eq!(retry, MAX_IMPORT_RETRIES, "gave up early");
                let msg = e.to_string();
                assert!(
                    msg.contains("after") && msg.contains(cause),
                    "the error must name the last cause, got: {msg}"
                );
                break;
            }
        }
    }
}

/// The startup updates of a module fetched from a peer complete the peer's
/// declarations here, so the static checks and a local update see what the
/// peer serves; the peer's code itself is not run here, and a local module's
/// startup updates stay as they are
#[tokio::test]
async fn test_imports_fold_a_peers_startup_updates_into_its_declarations() {
    let dir = unique_temp_dir("peer_updates");
    std::fs::write(
        dir.join("helper.mkt"),
        "service helper { var v = 1; }\nupdate helper { pub def w = 2; }\n",
    )
    .unwrap();
    let mut node = meerkat_lib::runtime::Node::new();
    let base_ast = parser::parse_string(
        "import dep\nimport helper\nservice app { var x = 0; }\nupdate app { pub def z = dep.y; }",
        &mut node.interner,
    )
    .expect("program parses");
    let (dep, y, helper, w) = ["dep", "y", "helper", "w"]
        .map(|n| node.interner.insert(n))
        .into();
    let mut remote_map = HashMap::new();
    remote_map.insert("dep".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());
    let (mut imports, _) = Imports::new(
        &mut node.interner,
        remote_map,
        &base_ast,
        &dir,
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");
    imports
        .on_recv_source(
            "service dep { var x = 1; }\nupdate dep { pub def y = 2; }",
            "dep",
            &dir,
        )
        .expect("on_recv_source success");
    let (imported, local_imports) = imports.finalize().expect("the peer's update completes dep");

    let declares = |stmts: &[Stmt], service, member| {
        stmts.iter().any(|s| {
            matches!(s, Stmt::Service { name, decls } if *name == service && decls.iter().any(|d| d.name() == member))
        })
    };
    assert!(
        declares(&imported, dep, y),
        "dep.y must be part of dep's declarations"
    );
    assert!(
        !declares(&imported, helper, w),
        "helper's own update is not folded: this node runs it"
    );
    assert!(
        imported
            .iter()
            .any(|s| matches!(s, Stmt::Update { service_name, .. } if *service_name == helper)),
        "the local module's startup update stays for validation"
    );
    assert!(
        local_imports
            .iter()
            .any(|s| matches!(s, Stmt::Update { service_name, .. } if *service_name == helper)),
        "and is run at startup"
    );
    let mut all = imported;
    all.extend(base_ast.iter().cloned());
    node.run_static_checks(&all)
        .expect("static checks see dep.y");

    // The runtime validates the local update against the installed declarations
    let mut manager = meerkat_lib::runtime::Manager::new(node.interner);
    manager.remote_services.insert(
        dep,
        meerkat_lib::net::Address::new("/ip4/127.0.0.1/tcp/9000"),
    );
    manager.install_unified_ast(all.clone());
    let mut node = TestNode::from_manager(manager);
    for stmt in &all {
        if let Stmt::Service { name, decls } = stmt {
            if !node.with(|m| m.remote_services.contains_key(name)) {
                node.create_service(*name, decls.clone())
                    .await
                    .expect("local services start");
            }
        }
    }
    let update = all
        .iter()
        .find(|s| matches!(s, Stmt::Update { service_name, .. } if *service_name != helper))
        .cloned()
        .expect("the program's update");
    node.apply_update(&mut CodeUpdate::new(vec![update]))
        .await
        .expect("the update resolves dep.y, which the peer declares");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Resolve the imports of a program that imports `dep` from a peer and
/// `helper` from disk, with `peer_source` as the code the peer sends for
/// `dep`, and return what `finalize` reports
fn finalize_with_peer_source(label: &str, peer_source: &str) -> Result<(), String> {
    let dir = unique_temp_dir(label);
    std::fs::write(dir.join("helper.mkt"), "service helper { var v = 1; }\n").unwrap();
    let mut interner = Interner::new();
    let base_ast = parser::parse_string(
        "import dep\nimport helper\nservice app { var x = 0; }",
        &mut interner,
    )
    .expect("program parses");
    let mut remote_map = HashMap::new();
    remote_map.insert("dep".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());
    let (mut imports, _) = Imports::new(
        &mut interner,
        remote_map,
        &base_ast,
        &dir,
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");
    imports
        .on_recv_source(peer_source, "dep", &dir)
        .expect("on_recv_source success");
    let result = imports.finalize().map(|_| ()).map_err(|e| e.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// A module fetched from a peer may only update the services that peer
/// serves. One updating a service this node declares, in its own program or
/// in a module read from disk, is refused rather than folded into local code
#[test]
fn test_imports_refuse_a_peers_update_to_a_local_service() {
    for (label, target) in [
        ("peer_updates_root", "app"),
        ("peer_updates_disk", "helper"),
    ] {
        let source = format!("service dep {{ var x = 1; }}\nupdate {target} {{ pub def q = 2; }}");
        let error = finalize_with_peer_source(label, &source)
            .expect_err("a peer's update to a local service must be refused");
        assert!(
            error.contains(&format!(
                "updates service '{target}', which that peer does not serve"
            )),
            "unexpected error for '{target}': {error}"
        );
    }
    // The same update aimed at the peer's own service is folded as usual
    finalize_with_peer_source(
        "peer_updates_own",
        "service dep { var x = 1; }\nupdate dep { pub def q = 2; }",
    )
    .expect("a peer's update to its own service is folded");
}

/// Resolve the given program with the given files written in its directory,
/// and return what `finalize` reports
fn finalize_with_disk_module(
    label: &str,
    program: &str,
    files: &[(&str, &str)],
) -> Result<(), String> {
    let dir = unique_temp_dir(label);
    for (name, source) in files {
        std::fs::write(dir.join(name), source).unwrap();
    }
    let mut interner = Interner::new();
    let base_ast = parser::parse_string(program, &mut interner).expect("program parses");
    let (imports, _) = Imports::new(&mut interner, HashMap::new(), &base_ast, &dir, "")
        .expect("Imports::new success");
    let result = imports.finalize().map(|_| ()).map_err(|e| e.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// A module may not update a service declared by the program that imports it.
/// Startup runs the imported module first, so that service does not exist yet,
/// and the failure it causes names a missing service rather than the reversed
/// dependency. Refuse it at import resolution, naming the module and service
#[test]
fn test_imports_refuse_a_modules_update_to_its_importers_service() {
    for (label, helper) in [
        (
            "disk_module_updates_root",
            "service helper { var v = 1; }\nupdate app { pub def z = 1; }\n",
        ),
        (
            "disk_module_updates_root_atomically",
            "service helper { var v = 1; }\natomic {\n    update app { pub def z = 1; }\n}\n",
        ),
        // Declaring the root's service name does not make it this module's to
        // update: the root's declaration wins, so the name is the root's
        (
            "disk_module_updates_root_it_also_declares",
            "service helper { var v = 1; }\nservice app { var y = 1; }\nupdate app { pub def z = 1; }\n",
        ),
    ] {
        let error = finalize_with_disk_module(
            label,
            "import helper\nservice app { var x = 0; }",
            &[("helper.mkt", helper)],
        )
        .expect_err("a module's update to the importing program's service must be refused");
        assert!(
            error.contains("module 'helper'")
                && error.contains("service 'app'")
                && error.contains("importing program"),
            "unexpected error for {label}: {error}"
        );
    }
}

/// A module may not update a service declared by a sibling it does not import
/// either: nothing creates that service before the module's own startup. The
/// answer must not depend on the order the programs imports the two modules in
#[test]
fn test_imports_refuse_a_modules_update_to_a_sibling_service() {
    for (label, program) in [
        (
            "sibling_update_imports_a_then_b",
            "import a\nimport b\nservice root { var r = 0; }",
        ),
        (
            "sibling_update_imports_b_then_a",
            "import b\nimport a\nservice root { var r = 0; }",
        ),
    ] {
        let error = finalize_with_disk_module(
            label,
            program,
            &[
                ("a.mkt", "service a { var x = 0; }\n"),
                (
                    "b.mkt",
                    "service b { var v = 1; }\nupdate a { pub def z = 1; }\n",
                ),
            ],
        )
        .expect_err("a module's update to a sibling it does not import must be refused");
        assert!(
            error.contains("module 'b'")
                && error.contains("service 'a'")
                && error.contains("a module it does not import"),
            "unexpected error for {label}: {error}"
        );
    }
}

/// A module may not update a service declared by a module that imports it
/// either: that importer starts after it. The error says which way the
/// dependency points so the fix is obvious
#[test]
fn test_imports_refuse_a_modules_update_to_a_service_from_its_importer() {
    let error = finalize_with_disk_module(
        "disk_module_updates_importer",
        "import a\nservice root { var r = 0; }",
        &[
            ("a.mkt", "import b\nservice a { var x = 0; }\n"),
            (
                "b.mkt",
                "service b { var v = 1; }\nupdate a { pub def z = 1; }\n",
            ),
        ],
    )
    .expect_err("a module's update to a service from its importer must be refused");
    assert!(
        error.contains("module 'b'")
            && error.contains("service 'a'")
            && error.contains("imports it"),
        "unexpected error: {error}"
    );
}

/// A disk module declaring a name the root program also declares is recorded
/// in `owner`, but an import naming the root's service was resolved to no
/// module. Following that mapping would lend the shadowing module's services
/// to the importer and accept an unrelated update
#[test]
fn test_imports_do_not_follow_a_root_service_to_a_disk_shadow() {
    let error = finalize_with_disk_module(
        "disk_root_shadow_reachability",
        "import helper\nimport other\nservice app { var x = 0; }",
        &[
            (
                "helper.mkt",
                "import app\nservice helper { var v = 1; }\nupdate target { pub def z = 1; }\n",
            ),
            (
                "other.mkt",
                "service other { var o = 1; }\nservice app { var y = 2; }\nservice target { var t = 3; }\n",
            ),
        ],
    )
    .expect_err("an import of the root's service must not reach a disk module");
    assert!(
        error.contains("module 'helper'")
            && error.contains("service 'target'")
            && error.contains("a module it does not import"),
        "unexpected error: {error}"
    );
}

/// A module may not update a name it declares when `owner` attributes that
/// name to a module that declared it first: the first declaration is the
/// service, so the later declaration must not admit the update
#[test]
fn test_imports_refuse_a_modules_update_to_a_name_another_module_declared_first() {
    let error = finalize_with_disk_module(
        "disk_module_update_shadowed_declaration",
        "import a\nimport b\nservice root { var r = 0; }",
        &[
            (
                "a.mkt",
                "service a { var x = 0; }\nservice shared { var s = 1; }\n",
            ),
            (
                "b.mkt",
                "service b { var v = 1; }\nservice shared { var s = 2; }\nupdate shared { pub def q = 1; }\n",
            ),
        ],
    )
    .expect_err("a re-declared name is not this module's to update");
    assert!(
        error.contains("module 'b'")
            && error.contains("service 'shared'")
            && error.contains("a module it does not import"),
        "unexpected error: {error}"
    );
}

/// The dependency pointing the right way stays allowed: a module may update
/// its own services and the services of the modules it imports, at startup and
/// inside an atomic block
#[test]
fn test_imports_accept_a_modules_update_to_its_own_and_imported_services() {
    finalize_with_disk_module(
        "disk_module_own_updates",
        "import helper\nservice app { var x = 0; }",
        &[
            ("base.mkt", "service base { var v = 1; }\n"),
            (
                "helper.mkt",
                "import base\nservice helper { var w = 2; }\nupdate helper { pub def h = 1; }\natomic {\n    update base { pub def b = 3; }\n}\n",
            ),
        ],
    )
    .expect("a module may update its own services and those of the modules it imports");
}

/// A module may update a service declared by a module it imports transitively,
/// not only directly: the dependency chain still points the right way
#[test]
fn test_imports_accept_a_transitive_update_to_an_imported_service() {
    finalize_with_disk_module(
        "disk_module_transitive_updates",
        "import helper\nservice app { var x = 0; }",
        &[
            ("base.mkt", "service base { var v = 1; }\n"),
            ("middle.mkt", "import base\nservice middle { var m = 2; }\n"),
            (
                "helper.mkt",
                "import middle\nservice helper { var w = 3; }\nupdate base { pub def b = 4; }\n",
            ),
        ],
    )
    .expect("a module may update a service from a module it imports transitively");
}

/// A peer module may declare a name the root program also declares, but that
/// declaration is not the peer's on this node. A disk module importing the peer
/// may still not update the root's service of that name
#[test]
fn test_imports_refuse_a_root_service_a_peer_merely_shadows() {
    let dir = unique_temp_dir("disk_update_root_shadowed_by_peer");
    std::fs::write(
        dir.join("helper.mkt"),
        "import dep\nservice helper { var v = 1; }\nupdate app { pub def z = 2; }\n",
    )
    .unwrap();
    let mut interner = Interner::new();
    let base_ast = parser::parse_string(
        "import dep\nimport helper\nservice app { var x = 0; }",
        &mut interner,
    )
    .expect("program parses");
    let mut remote_map = HashMap::new();
    remote_map.insert("dep".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());
    let (mut imports, _) = Imports::new(
        &mut interner,
        remote_map,
        &base_ast,
        &dir,
        "/ip4/127.0.0.1/tcp/8000/p2p/peer_a",
    )
    .expect("Imports::new success");
    imports
        .on_recv_source(
            "service dep { var x = 1; }\nservice app { var y = 2; }",
            "dep",
            &dir,
        )
        .expect("on_recv_source success");
    let error = imports
        .finalize()
        .expect_err("the peer's shadow of app does not make app the peer's to update")
        .to_string();
    assert!(
        error.contains("module 'helper'")
            && error.contains("service 'app'")
            && error.contains("importing program"),
        "unexpected error: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
