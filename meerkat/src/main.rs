mod repl;

use clap::Parser;
use meerkat_lib::net::types::NodeType;
use meerkat_lib::net::NetworkActor;
use meerkat_lib::net::{Address, NetworkCommand, NetworkReply};
use meerkat_lib::runtime::ast::{AstPrinter, Expr, Stmt};
use meerkat_lib::runtime::driver::{Command, Output, Runtime, RuntimeHandle};
use meerkat_lib::runtime::interner::Symbol;
use meerkat_lib::runtime::interpreter::EvalError;
#[cfg(test)]
use meerkat_lib::runtime::parser;
use meerkat_lib::runtime::{Manager, Node};
use repl::CONSOLE;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use tokio::sync::mpsc;

#[cfg(debug_assertions)]
use meerkat_lib::net::types::LockGroup;
#[cfg(debug_assertions)]
use meerkat_lib::net::MeerkatMessage;
#[cfg(debug_assertions)]
use meerkat_lib::runtime::interner::Interner;
#[cfg(debug_assertions)]
use meerkat_lib::runtime::txn::TxnId;

/// #151: load a persistent libp2p identity keypair from `path`, or create and
/// save one if the file does not yet exist. Using the same file across runs
/// keeps the node's Peer ID stable, so a web page can embed a fixed server
/// address. The keypair is stored in libp2p's protobuf encoding.
///
/// The file holds a private key, so on Unix it is created atomically with
/// owner-only (0600) permissions using `create_new`; this leaves no window in
/// which the key is world-readable and avoids a check-then-write race.
fn load_or_create_identity(
    path: &std::path::Path,
) -> Result<meerkat_lib::net::identity::Keypair, Box<dyn Error>> {
    use meerkat_lib::net::identity::Keypair;
    // Try to load an existing key first; only generate one if it is absent.
    // Reading first (rather than checking `exists()`) avoids a time-of-check
    // to time-of-use gap between the check and the write.
    match std::fs::read(path) {
        Ok(bytes) => Ok(Keypair::from_protobuf_encoding(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let keypair = Keypair::generate_ed25519();
            let bytes = keypair.to_protobuf_encoding()?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            use std::io::Write;
            // `create_new` fails with AlreadyExists if another process created
            // the file in the window since our read above; in that case just
            // load the key it wrote rather than failing startup.
            match options.open(path) {
                Ok(mut file) => {
                    file.write_all(&bytes)?;
                    Ok(keypair)
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let bytes = std::fs::read(path)?;
                    Ok(Keypair::from_protobuf_encoding(&bytes)?)
                }
                Err(e) => Err(Box::new(e)),
            }
        }
        Err(e) => Err(Box::new(e)),
    }
}

#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Input file to run. Omit to launch the interactive REPL.
    #[arg(short = 'f', long = "file")]
    input_file: Option<String>,

    #[arg(short = 'v', long = "verbose", default_value_t = false)]
    verbose: bool,

    /// Server mode: start a server providing the services in the input file
    #[arg(short = 's', long = "server", default_value_t = false)]
    server: bool,

    /// Remote service URLs: -i <url> maps the service slug to a remote address
    #[arg(short = 'i', long = "import-url")]
    import_urls: Vec<String>,

    /// Port to listen on in server mode (default: 9000)
    #[arg(short = 'p', long = "port", default_value_t = 9000)]
    port: u16,

    /// #39: WebSocket port for browser (wasm) clients in server mode.
    /// Browsers cannot dial a raw TCP multiaddr, so the server listens on a
    /// second, WebSocket address. Defaults to `port + 1`.
    #[arg(long = "ws-port")]
    ws_port: Option<u16>,

    /// #151: path to a persistent identity keypair. If the file exists it is
    /// loaded, giving a stable Peer ID across restarts; otherwise a new keypair
    /// is generated and saved there. Omit for an ephemeral random identity.
    #[arg(long = "identity")]
    identity: Option<std::path::PathBuf>,

    /// Bind to loopback/localhost only (force 127.0.0.1 instead of public IP)
    #[arg(long = "local", default_value_t = false)]
    local: bool,

    /// Perform static checks and terminate immediately
    #[arg(long = "check", default_value_t = false)]
    check_only: bool,

    /// Emit AST to `stdout`
    #[arg(long = "ast", default_value_t = false)]
    ast: bool,

    /// Watch mode: subscribe to cross-service dependencies and print change
    /// notifications asynchronously as they arrive (issue #24)
    #[arg(long = "watch", default_value_t = false)]
    watch: bool,

    /// Read REPL input after starting the input file. A server keeps serving
    /// while a line is partly typed, and after input ends; a client exits
    /// when input ends
    #[arg(long = "interactive", default_value_t = false)]
    interactive: bool,

    /// Run lock group cascade test client (debug builds only).
    /// Accepts a test case name; requires -i flags to resolve
    /// remote service addresses.
    #[cfg(debug_assertions)]
    #[arg(long = "test-locks")]
    test_locks: Option<String>,
}

/// Build the slug -> remote address map the runtime registers `-i` flags from.
///
/// A service URL is a node address with the service's slug appended, so the
/// final path segment names the service the URL serves.
///
/// Args:
///     import_urls (&[String]): Raw `-i <url>` values.
///
/// Returns:
///     HashMap<String, String>: Service slug to the URL serving it.
fn remote_url_map(import_urls: &[String]) -> HashMap<String, String> {
    import_urls
        .iter()
        .filter_map(|url| Some((url.split('/').next_back()?.to_string(), url.clone())))
        .collect()
}

pub fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    // One thread runs the runtime and the swarm; REPL input blocks on a
    // thread of its own
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(tokio::task::LocalSet::new().run_until(run(args)))
}

async fn run(args: Args) -> Result<(), Box<dyn Error>> {
    // Intercept normal node execution to run the transitive
    // lock-group test client. Only compiled in debug builds;
    // the flag does not exist in release binaries.
    #[cfg(debug_assertions)]
    if let Some(ref test_case) = args.test_locks {
        return run_lock_test_client(test_case, &args.import_urls).await;
    }

    let log_level = if args.verbose {
        log::LevelFilter::Info
    } else {
        log::LevelFilter::Warn
    };
    env_logger::Builder::from_default_env()
        .filter_level(log_level)
        .target(env_logger::Target::Pipe(Box::new(repl::LogWriter)))
        .init();

    let mut remote_url_map = remote_url_map(&args.import_urls);

    let mut node = Node::new();

    match args.input_file {
        Some(ref file) => {
            let prog = node
                .load_file(file)
                .map_err(|e| format!("Parse error: {}", e))?;

            // This must appear prior to `check_only` or it will never
            // print. These modes are designed to work both in
            // isolation and in tandem
            if args.ast {
                let printer = AstPrinter::new(&node.interner);
                printer.print_program(&prog);
            }

            let mut opt_server_net: Option<NetworkActor> = None;
            let mut opt_server_addr: Option<String> = None;

            if args.server {
                // #151: a persistent identity keeps the Peer ID stable
                let identity = args
                    .identity
                    .as_deref()
                    .map(load_or_create_identity)
                    .transpose()?;
                let mut net = NetworkActor::new_with_identity(NodeType::Server, identity).await?;
                let mut probe = Manager::default();
                probe.local = args.local;
                let listen_addr = format!("/ip4/{}/tcp/{}", listen_ip(args.local), args.port);
                let node_ip = probe.get_node_ip();
                opt_server_addr = Some(listen(&mut net, listen_addr, &node_ip).await?);
                opt_server_net = Some(net);
            }

            // Perform static validation checks on the parsed program
            // statements before executing or starting the server
            node.resolve_imports_with_net(
                file,
                remote_url_map.clone(),
                opt_server_net.as_mut(),
                opt_server_addr.as_deref(),
            )
            .await
            .map_err(|e| format!("Import error: {}", e))?
            .static_checks()
            .map_err(|e| format!("Static check error: {}", e))?;

            // `prog` stays the local program, which marks a service as locally
            // declared. This is that program after name resolution.
            let prog = node.resolved_local_program();

            // `run_server` and `run_client` build their `Manager` directly
            // rather than through `Node::on_manager_startup`, so they need
            // the peers discovered during resolution merged in here.
            node.merge_discovered_remote_services(&mut remote_url_map);

            // This mode must appear before `server` args check in
            // order to properly stop execution. Logic for static
            // checks must not occur in this branch, as the intent
            // of this mode is to simply halt after the static
            // semantics phase of the interpreter/compiler. See
            // also: above comment(s)
            if args.check_only {
                return Ok(());
            }

            match (opt_server_net, opt_server_addr) {
                (Some(net), Some(full_addr)) => {
                    let config = ServerConfig {
                        port: args.port,
                        ws_port: args.ws_port,
                        local: args.local,
                        interactive: args.interactive,
                    };
                    run_server(node, prog, file, remote_url_map, config, net, full_addr).await
                }
                _ => {
                    let client = ClientConfig {
                        local: args.local,
                        watch: args.watch,
                        interactive: args.interactive,
                    };
                    run_client(node, prog, remote_url_map, client).await
                }
            }
        }
        None => {
            if args.server || args.check_only || args.ast || args.watch {
                return Err("Expected a .mkt file (-f) for --server, --check, \
                     --ast, or --watch mode."
                    .into());
            }
            let mut manager = node.start();
            manager.local = args.local;
            if !remote_url_map.is_empty() {
                connect(&mut manager).await?;
            }
            let mut runtime = Runtime::new(manager).with_import_urls(remote_url_map);
            let outputs = runtime.attach(CONSOLE);
            serve(runtime, outputs, true, true, None).await?;
            Ok(())
        }
    }
}

fn listen_ip(local: bool) -> &'static str {
    if local {
        "127.0.0.1"
    } else {
        "0.0.0.0"
    }
}

/// Listen on `addr`, returning the address peers dial to reach it there:
/// with `node_ip` in place of a loopback or unspecified IP, and the Peer ID
async fn listen(
    net: &mut NetworkActor,
    addr: String,
    node_ip: &str,
) -> Result<String, Box<dyn Error>> {
    let reply = net
        .handle_command(NetworkCommand::Listen {
            addr: Address::new(addr),
        })
        .await;
    let actual = listen_success_addr(reply)?
        .0
        .replace("0.0.0.0", node_ip)
        .replace("127.0.0.1", node_ip);
    Ok(format!("{}/p2p/{}", actual, net.local_peer_id()))
}

/// Give a client a network listening on an ephemeral port, so that peers can
/// answer it and send it updates
async fn connect(manager: &mut Manager) -> Result<(), Box<dyn Error>> {
    let mut net = NetworkActor::new(NodeType::Server)
        .await
        .map_err(|e| format!("Network error: {}", e))?;
    let addr = format!("/ip4/{}/tcp/0", listen_ip(manager.local));
    let address = listen(&mut net, addr, &manager.get_node_ip()).await?;
    manager.network = Some(net);
    // A canonical address keeps service identities stable for the life of
    // the process
    manager.set_local_address(address);
    Ok(())
}

fn listen_success_addr(reply: NetworkReply) -> Result<Address, Box<dyn Error>> {
    match reply {
        NetworkReply::ListenSuccess { addr } => Ok(addr),
        NetworkReply::Failure(e) => Err(e.into()),
        NetworkReply::MessageSent { .. } | NetworkReply::LocalAddresses { .. } => {
            Err("Unexpected reply".into())
        }
    }
}

/// #151: server runtime configuration, grouped so related settings share a
/// single home and `run_server` keeps a small, readable signature.
struct ServerConfig {
    port: u16,
    ws_port: Option<u16>,
    local: bool,
    interactive: bool,
}

struct ClientConfig {
    local: bool,
    watch: bool,
    interactive: bool,
}

/// Start a program through the runtime's command entry point: install it
/// with everything it imports, register the `-i` remotes, instantiate the
/// imports this node runs, then run its declarations and, with `tests`, its
/// `@test` blocks, in program order.
///
/// Its own function so that startup can be tested without standing up a
/// network or serving. Attach the network to `runtime` first: instantiating a
/// service may issue a remote lookup.
///
/// `full_ast` is the dependency-ordered AST of this program plus everything it
/// imports, and must be kept distinct from `prog`. Server mode once passed the
/// program alone whenever any `-i` flag was present, which silently dropped
/// every import and left services that read one failing with `ServiceNotFound`.
/// `imports` is the part of it this node runs, `Node::local_imports`.
async fn start_program(
    mut runtime: Runtime,
    full_ast: Vec<Stmt>,
    imports: Vec<Stmt>,
    prog: &[Stmt],
    remote_url_map: HashMap<String, String>,
    tests: bool,
) -> Result<Runtime, Box<dyn Error>> {
    let bootstrap = Command::Imports {
        ast: full_ast,
        imports,
        program: prog.to_vec(),
        remotes: remote_url_map,
    };
    runtime = runtime
        .bootstrap(CONSOLE, bootstrap)
        .await
        .map_err(|e| format!("Import service error: {}", e))?;

    let mut session = CONSOLE;
    for stmt in prog {
        match stmt {
            Stmt::Service { .. } | Stmt::Update { .. } | Stmt::Atomic { .. } => {
                let declaration = Command::Declaration(stmt.clone());
                runtime = runtime
                    .bootstrap(CONSOLE, declaration)
                    .await
                    .map_err(|e| match e {
                        EvalError::RuntimeError(message) => message,
                        e => e.to_string(),
                    })?;
            }
            Stmt::Test {
                service_name,
                stmts,
            } if tests => {
                // A session of its own: the block starts with no bindings
                // and an empty clock
                session += 1;
                let test = Command::Statements {
                    service: *service_name,
                    statements: stmts.clone(),
                };
                let name = runtime.manager().interner.get(*service_name).to_string();
                runtime = runtime
                    .bootstrap(session, test)
                    .await
                    .map_err(|e| format!("Test failed in '{}': {}", name, e))?;
                println!("@test({}) passed", name);
            }
            _ => {}
        }
    }
    Ok(runtime)
}

/// The services this node advertises a `Service URL` for.
///
/// Driven by the services the manager actually instantiated, not by the
/// program text: a locally resolved import is served here and so is
/// advertised, while a service an `-i` flag points at a peer is not. Server
/// mode once listed the root program alone, which left an imported service
/// reachable but undiscoverable -- `scripts/mkn.py` learns a node's services
/// from these lines and nothing else, so a topology whose server hosts a
/// service via its own `import` failed to launch.
///
/// Walked in `unified_ast` order -- imports first, then the program's own
/// services -- so the output is deterministic for those scrapers.
///
/// Args:
///     manager (&Manager): Manager whose services have been instantiated.
///
/// Returns:
///     Vec<Symbol>: Services to advertise, in advertisement order.
fn advertised_services(manager: &Manager) -> Vec<Symbol> {
    let mut seen = HashSet::new();
    manager
        .unified_ast()
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::Service { name, .. } => Some(*name),
            _ => None,
        })
        .filter(|name| manager.services.contains_key(name) && seen.insert(*name))
        .collect()
}

/// Print a `Service URL` line for each of `advertised_services`.
fn print_service_urls(manager: &Manager, full_addr: &str) {
    for name in advertised_services(manager) {
        println!("Service URL: {}/{}", full_addr, manager.interner.get(name));
    }
}

async fn run_server(
    node: Node,
    prog: Vec<Stmt>,
    input_file: &str,
    remote_url_map: HashMap<String, String>,
    config: ServerConfig,
    mut net: NetworkActor,
    full_addr: String,
) -> Result<(), Box<dyn Error>> {
    // #39: the directory the server was started from is the root for serving
    // `.mkt` files: a ServiceCodeRequest names a file by path, which is
    // resolved (safely) against this base directory and read on demand.
    let served_base_dir = std::path::Path::new(input_file)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();

    let mut manager = Manager::new(node.interner);
    manager.local = config.local;
    manager.served_base_dir = Some(served_base_dir);

    println!("Server listening at: {}", full_addr);

    // #39: browser (wasm) clients can only speak WebSocket, so listen on a
    // second address for them. The TCP address above stays canonical: native
    // peers dial it, and it is what service URLs and reply addresses use.
    let ws_port = match config.ws_port {
        Some(p) => p,
        None => config
            .port
            .checked_add(1)
            .ok_or("port 65535 has no room for a default WebSocket port; pass --ws-port")?,
    };
    let ws_addr = format!("/ip4/{}/tcp/{}/ws", listen_ip(config.local), ws_port);
    let ws_full_addr = listen(&mut net, ws_addr, &manager.get_node_ip()).await?;
    println!("Browser clients connect at: {}", ws_full_addr);

    // Wire network into manager so server can also do remote lookups
    manager.network = Some(net);
    // Record the canonical address so service identities are stable and match
    // the advertised Service URLs below.
    manager.set_local_address(full_addr.clone());

    // The runtime receives from here on, serving what arrives during service
    // initialization's remote lookups
    let mut runtime = Runtime::new(manager);
    let outputs = runtime.attach(CONSOLE);
    let runtime = start_program(
        runtime,
        node.unified_ast,
        node.local_imports,
        &prog,
        remote_url_map,
        false,
    )
    .await?;

    print_service_urls(runtime.manager(), &full_addr);

    let ready = "Server running, press Ctrl+C to stop...";
    serve(runtime, outputs, config.interactive, false, Some(ready)).await?;
    Ok(())
}

/// Serve until the runtime stops: with REPL input if `interactive`,
/// otherwise printing what the console session is shown, such as `--watch`
/// changes. With `stop_at_end`, the end of REPL input stops the runtime;
/// otherwise the process serves until it is ended.
async fn serve(
    runtime: Runtime,
    mut outputs: mpsc::UnboundedReceiver<Output>,
    interactive: bool,
    stop_at_end: bool,
    ready: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    // Announce readiness only once a signal would reach the shutdown path
    stop_on_signal(runtime.handle())?;
    if let Some(ready) = ready {
        println!("{ready}");
    }
    if interactive {
        let frontend = repl::run(runtime.handle(), outputs, stop_at_end);
        let ((), result) = tokio::join!(runtime.run(), frontend);
        result?;
    } else {
        let print = async {
            while let Some(output) = outputs.recv().await {
                repl::print(output);
            }
        };
        tokio::join!(runtime.run(), print);
    }
    Ok(())
}

/// Ctrl-C outside the line editor, or SIGTERM, shuts the runtime down as
/// `Runtime::run` describes, finishing what peers are owed. A second signal
/// exits at once. The handlers are registered before this returns; while
/// rustyline is editing, Ctrl-C only clears the line.
fn stop_on_signal(handle: RuntimeHandle) -> std::io::Result<()> {
    #[cfg(unix)]
    let (mut interrupt, mut terminate) = {
        use tokio::signal::unix::{signal, SignalKind};
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    tokio::task::spawn_local(async move {
        for first in [true, false] {
            #[cfg(unix)]
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            if first {
                eprintln!("Shutting down; press Ctrl+C again to exit now");
                let _ = handle.stop();
            }
        }
        std::process::exit(130);
    });
    Ok(())
}

async fn run_client(
    node: Node,
    prog: Vec<Stmt>,
    remote_url_map: HashMap<String, String>,
    config: ClientConfig,
) -> Result<(), Box<dyn Error>> {
    let mut manager = Manager::new(node.interner);
    manager.local = config.local;
    // Watch mode needs the network to receive change notifications
    if config.watch || !remote_url_map.is_empty() {
        connect(&mut manager).await?;
    }
    let mut runtime = Runtime::new(manager);
    let outputs = runtime.attach(CONSOLE);
    // Watch mode only observes; it does not run @test actions
    let mut runtime = start_program(
        runtime,
        node.unified_ast,
        node.local_imports,
        &prog,
        remote_url_map,
        !config.watch,
    )
    .await?;

    let mut ready = None;
    if config.watch {
        ready = Some("Watching for changes, press Ctrl+C to stop...");
        for expr in watched(&prog, runtime.manager()) {
            runtime = runtime.bootstrap(CONSOLE, Command::Watch(expr)).await?;
        }
    } else if !config.interactive {
        // Done: shut down, finishing what peers are owed and what was sent
        runtime.handle().stop()?;
        runtime.run().await;
        return Ok(());
    }
    serve(runtime, outputs, config.interactive, true, ready).await?;
    Ok(())
}

/// What `--watch` shows: each def of the program's services, and each of its
/// `watch` statements
fn watched(prog: &[Stmt], manager: &Manager) -> Vec<Expr> {
    let mut watched = Vec::new();
    for stmt in prog {
        match stmt {
            Stmt::Service { name, .. } => {
                if let Some(service) = manager.services.get(name) {
                    let mut members: Vec<_> = service.defs.keys().copied().collect();
                    members.sort_by_key(|member| manager.interner.get(*member));
                    for member in members {
                        watched.push(Expr::ServiceAccess {
                            service: *name,
                            member,
                        });
                    }
                }
            }
            Stmt::Watch { expr } => watched.push(expr.clone()),
            _ => {}
        }
    }
    watched
}

/// Lock group cascade integration test client (debug builds only).
///
/// Drives the distributed transitive locking test suite from a
/// dedicated client process. Each test case establishes a set of
/// conflicting or cooperative lock states across the 6-node test
/// cluster and asserts the expected outcome from the lock protocol.
///
/// Args:
///     test_case (&str): Name of the test scenario to run.
///     import_urls (&[String]): Remote service URLs (from -i flags).
///
/// Returns:
///     Result<(), Box<dyn Error>>: Ok on success; Err on test failure.
#[cfg(debug_assertions)]
async fn run_lock_test_client(
    test_case: &str,
    import_urls: &[String],
) -> Result<(), Box<dyn Error>> {
    println!("Starting lock test client for case: {}", test_case);

    let mut net = NetworkActor::new(NodeType::Server).await?;
    let mut manager = Manager::new(Interner::new());
    manager.local = true;

    // Listen on an ephemeral port so we have a valid reply address.
    let listen_addr = Address::new("/ip4/127.0.0.1/tcp/0");
    let reply = net
        .handle_command(NetworkCommand::Listen { addr: listen_addr })
        .await;
    let actual_addr = listen_success_addr(reply)?;
    let peer_id = net.local_peer_id();
    let full_addr = format!("{}/p2p/{}", actual_addr.0, peer_id);
    manager.set_local_address(full_addr);

    manager.network = Some(net);

    // Register all remote service urls from the -i flags so the
    // manager can resolve service names to network addresses. This client
    // runs no program of its own, so no slug can collide with a local
    // declaration.
    manager.register_remote_services(&remote_url_map(import_urls), &HashSet::new());

    match test_case {
        // Test: cascade_lock_success
        // Verifies that a LockRequest arriving at Node A cascades
        // transitively through B/C, D/E, and down to F, and that
        // all transitive members are successfully read-locked.
        "cascade_lock_success" => {
            let svc_a_sym = manager.interner.insert("A");
            let addr_a = manager.remote_addr(svc_a_sym)?;

            let txn_id = TxnId::new(manager.node_id);
            let mut services = HashMap::new();
            services.insert(
                "A".to_string(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::from(["read_bc".to_string()]),
                    writes: HashSet::new(),
                },
            );

            println!("Sending LockRequest to Node A: {:?}", services);
            let reply_to = manager.local_reply_addr().await;
            let reply = manager
                .send_and_await_reply(
                    addr_a,
                    MeerkatMessage::LockRequest {
                        request_id: 1,
                        txn_id: txn_id.clone(),
                        services,
                        reply_to,
                    },
                    1,
                    "Timeout waiting for lock response from Node A".to_string(),
                )
                .await?;

            // Defensive post-condition: assert LockResponse was
            // received and indicates successful lock acquisition.
            match reply {
                MeerkatMessage::LockResponse { success, error, .. } => {
                    assert!(success, "Lock request failed: {:?}", error);
                    println!("PASS: lock cascaded successfully!");
                }
                other => panic!("Unexpected reply: {:?}", other),
            }
        }

        // Test: cascade_abort_wait_die
        // Verifies that a younger transaction starting a cascading
        // LockRequest immediately aborts (dies) when an older
        // transaction already holds a conflicting write lock on
        // Node F, per the wait-die deadlock prevention protocol.
        "cascade_abort_wait_die" => {
            let svc_f_sym = manager.interner.insert("F");
            let addr_f = manager.remote_addr(svc_f_sym)?;

            // Phase 1: Establish a high-priority (old) conflicting
            // write lock on Node F.
            let conflict_txn_id = TxnId {
                timestamp: 1,
                node_id: 999,
                iteration: 0,
            };
            let mut services_f = HashMap::new();
            services_f.insert(
                "F".to_string(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::new(),
                    writes: HashSet::from(["val_f".to_string()]),
                },
            );

            println!("Acquiring conflict write-lock on F...");
            let reply_to = manager.local_reply_addr().await;
            let reply = manager
                .send_and_await_reply(
                    addr_f.clone(),
                    MeerkatMessage::LockRequest {
                        request_id: 1,
                        txn_id: conflict_txn_id.clone(),
                        services: services_f,
                        reply_to,
                    },
                    1,
                    "Timeout write-locking val_f on F".to_string(),
                )
                .await?;
            // Defensive pre-condition: conflict lock must succeed
            // before testing that wait-die correctly aborts the
            // younger conflicting transaction.
            assert!(matches!(
                reply,
                MeerkatMessage::LockResponse { success: true, .. }
            ));

            // Phase 2: Start a low-priority (young) transaction on
            // Node A. It should cascade to F and abort immediately.
            let txn_id = TxnId {
                timestamp: 1000,
                node_id: 1,
                iteration: 0,
            };
            let svc_a_sym = manager.interner.insert("A");
            let addr_a = manager.remote_addr(svc_a_sym)?;

            let mut services_a = HashMap::new();
            services_a.insert(
                "A".to_string(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::from(["read_bc".to_string()]),
                    writes: HashSet::new(),
                },
            );

            println!(
                "Sending LockRequest to A (should conflict and \
                 wait-die)..."
            );
            let reply_to = manager.local_reply_addr().await;
            let reply = manager
                .send_and_await_reply(
                    addr_a,
                    MeerkatMessage::LockRequest {
                        request_id: 2,
                        txn_id: txn_id.clone(),
                        services: services_a,
                        reply_to,
                    },
                    2,
                    "Timeout waiting for lock response from Node A".to_string(),
                )
                .await?;

            // Defensive post-condition: assert the younger txn
            // was rejected with a wait-die abort error string.
            match reply {
                MeerkatMessage::LockResponse { success, error, .. } => {
                    assert!(
                        !success,
                        "Lock request should have failed due to \
                         wait-die"
                    );
                    let err_str = error.unwrap();
                    println!("Lock response failed as expected: {}", err_str);
                    assert!(err_str.contains("died contending"));
                    println!(
                        "PASS: lock cascaded and aborted \
                         successfully via wait-die!"
                    );
                }
                other => panic!("Unexpected reply: {:?}", other),
            }
        }

        // Test: cascade_lock_wait
        // Verifies that an older transaction that blocks on a
        // younger transaction's lock correctly parks and is woken
        // when the younger transaction commits.
        "cascade_lock_wait" => {
            let svc_f_sym = manager.interner.insert("F");
            let addr_f = manager.remote_addr(svc_f_sym)?;

            // Phase 1: Establish a low-priority (young) write lock
            // on Node F to create the blocking condition.
            let conflict_txn_id = TxnId {
                timestamp: 10000,
                node_id: 1,
                iteration: 0,
            };
            let mut services_f = HashMap::new();
            services_f.insert(
                "F".to_string(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::new(),
                    writes: HashSet::from(["val_f".to_string()]),
                },
            );

            println!("Acquiring younger write-lock on F...");
            let reply_to = manager.local_reply_addr().await;
            let reply = manager
                .send_and_await_reply(
                    addr_f.clone(),
                    MeerkatMessage::LockRequest {
                        request_id: 1,
                        txn_id: conflict_txn_id.clone(),
                        services: services_f,
                        reply_to,
                    },
                    1,
                    "Timeout write-locking val_f on F".to_string(),
                )
                .await?;
            // Defensive pre-condition: conflict lock must be held
            // before the older transaction attempts to cascade.
            assert!(matches!(
                reply,
                MeerkatMessage::LockResponse { success: true, .. }
            ));

            // Phase 2: Start a high-priority (old) transaction on
            // Node A that cascades to F and parks waiting.
            let txn_id = TxnId {
                timestamp: 5,
                node_id: 1,
                iteration: 0,
            };
            let svc_a_sym = manager.interner.insert("A");
            let addr_a = manager.remote_addr(svc_a_sym)?;

            let mut services_a = HashMap::new();
            services_a.insert(
                "A".to_string(),
                LockGroup {
                    service_level_lock: false,
                    reads: HashSet::from(["read_bc".to_string()]),
                    writes: HashSet::new(),
                },
            );

            // Phase 3: Spawn a background task that commits the
            // conflict transaction on F after a delay, releasing
            // the lock and waking the parked older transaction.
            let addr_f_clone = addr_f.clone();
            let conflict_txn_id_clone = conflict_txn_id.clone();
            let reply_to_addr = manager.local_reply_addr().await;
            tokio::spawn(async move {
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                println!(
                    "Background task: committing conflict \
                     transaction on F to wake older lock request..."
                );
                if let Ok(mut temp_net) = NetworkActor::new(NodeType::Server).await {
                    // The conflict transaction only holds a lock: nothing to stamp
                    let msg = MeerkatMessage::Commit {
                        request_id: 99,
                        txn_id: conflict_txn_id_clone,
                        reply_to: reply_to_addr,
                        clock: Vec::new(),
                    };
                    let _ = temp_net
                        .handle_command(NetworkCommand::SendMessage {
                            addr: addr_f_clone,
                            msg,
                        })
                        .await;
                }
            });

            println!(
                "Sending LockRequest to A (should block on F, \
                 then get woken up and succeed)..."
            );
            let reply_to = manager.local_reply_addr().await;
            let reply = manager
                .send_and_await_reply(
                    addr_a,
                    MeerkatMessage::LockRequest {
                        request_id: 2,
                        txn_id: txn_id.clone(),
                        services: services_a,
                        reply_to,
                    },
                    2,
                    "Timeout waiting for lock response from Node A".to_string(),
                )
                .await?;

            // Defensive post-condition: the older transaction must
            // have been woken successfully and its lock acquired.
            match reply {
                MeerkatMessage::LockResponse { success, error, .. } => {
                    assert!(success, "Lock request failed: {:?}", error);
                    println!(
                        "PASS: lock cascaded and succeeded after \
                         wait/wake!"
                    );
                }
                other => panic!("Unexpected reply: {:?}", other),
            }
        }

        _ => return Err(format!("Unknown lock test case: {}", test_case).into()),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use meerkat_lib::net::MessageId;
    use meerkat_lib::runtime::interner::Interner;
    use meerkat_lib::runtime::manager::ParkedRequest;
    use meerkat_lib::runtime::txn::{TxnId, WaitKey};

    #[test]
    fn listen_success_addr_returns_bound_address() {
        let addr = Address::new("/ip4/127.0.0.1/tcp/1234");

        let actual = listen_success_addr(NetworkReply::ListenSuccess { addr: addr.clone() })
            .expect("listen success should return the bound address");

        assert_eq!(actual, addr);
    }

    #[test]
    fn listen_success_addr_returns_listen_failure() {
        let err = listen_success_addr(NetworkReply::Failure("bind failed".to_string()))
            .expect_err("listen failure should become an error");

        assert_eq!(err.to_string(), "bind failed");
    }

    #[test]
    fn listen_success_addr_rejects_unexpected_replies() {
        let local_addresses_err =
            listen_success_addr(NetworkReply::LocalAddresses { addrs: Vec::new() })
                .expect_err("local addresses are not a Listen success");
        assert_eq!(local_addresses_err.to_string(), "Unexpected reply");

        let message_sent_err = listen_success_addr(NetworkReply::MessageSent {
            msg_id: MessageId(1),
        })
        .expect_err("message-sent replies are not a Listen success");
        assert_eq!(message_sent_err.to_string(), "Unexpected reply");
    }

    /// `-i` slugs come from the URL's final path segment, and each slug maps
    /// back to the whole URL.
    #[test]
    fn remote_url_map_keys_on_the_final_path_segment() {
        let urls = vec![
            "/ip4/127.0.0.1/tcp/9000/p2p/12D3xyz/s1".to_string(),
            "/ip4/127.0.0.1/tcp/9001/p2p/12D3abc/s2".to_string(),
        ];

        let map = remote_url_map(&urls);

        assert_eq!(map.get("s1"), Some(&urls[0]));
        assert_eq!(map.get("s2"), Some(&urls[1]));
        assert_eq!(map.len(), 2);
    }

    /// A server advertises a `Service URL` for the imports it resolved
    /// locally, not only for the services its own file declares.
    ///
    /// The regression this guards: `run_server` listed the root program while
    /// its startup went on creating the imports too, so an
    /// imported service was served and reachable but never announced.
    /// `scripts/mkn.py` discovers a node's services from those lines alone, so
    /// a topology whose server hosts a service via its own `import` stopped
    /// launching ("imports missing service ... from online node").
    #[tokio::test]
    async fn advertised_services_covers_locally_resolved_imports() {
        let mut interner = Interner::new();
        let (full, imports, prog) = server_asts(&mut interner);
        let app = interner.insert("app");
        let dep = interner.insert("dep");

        let runtime = started(interner, full, imports, &prog, HashMap::new()).await;

        assert_eq!(
            advertised_services(runtime.manager()),
            vec![dep, app],
            "both the import and the program's own service are served here, \
             and in dependency order"
        );
    }

    /// A service an `-i` flag points at a peer is served there, not here, so
    /// this node must not advertise a URL of its own for it.
    ///
    /// `app` does not read `dep` here: reading a remote service needs a live
    /// network layer, which this test deliberately does without.
    #[tokio::test]
    async fn advertised_services_omits_remotely_served_services() {
        let mut interner = Interner::new();
        let full = parser::parse_string(
            "service dep { var x = 1; } service app { var y = 2; }",
            &mut interner,
        )
        .expect("fixture parses");
        let prog = parser::parse_string("service app { var y = 2; }", &mut interner)
            .expect("fixture parses");
        let app = interner.insert("app");

        let mut remotes = HashMap::new();
        remotes.insert("dep".to_string(), "/ip4/127.0.0.1/tcp/9000/dep".to_string());

        let runtime = started(interner, full, Vec::new(), &prog, remotes).await;

        assert_eq!(
            advertised_services(runtime.manager()),
            vec![app],
            "a service the peer serves must not be advertised at this node"
        );
    }

    /// Start `prog` as a server does, without a network
    async fn started(
        interner: Interner,
        full: Vec<Stmt>,
        imports: Vec<Stmt>,
        prog: &[Stmt],
        remotes: HashMap<String, String>,
    ) -> Runtime {
        let mut manager = Manager::new(interner);
        manager.local = true;
        start_program(Runtime::new(manager), full, imports, prog, remotes, false)
            .await
            .expect("server startup succeeds")
    }

    /// Build the three ASTs `start_program` takes: the dependency-ordered
    /// program-plus-imports AST, the imports this node runs, and the root
    /// program on its own.
    fn server_asts(interner: &mut Interner) -> (Vec<Stmt>, Vec<Stmt>, Vec<Stmt>) {
        let full = parser::parse_string(
            "service dep { var x = 1; } service app { def y = dep.x + 1; }",
            interner,
        )
        .expect("fixture parses");
        let imports =
            parser::parse_string("service dep { var x = 1; }", interner).expect("fixture parses");
        let prog = parser::parse_string("service app { def y = dep.x + 1; }", interner)
            .expect("fixture parses");
        (full, imports, prog)
    }

    /// Server mode must instantiate a locally resolved import before the
    /// service that reads it.
    ///
    /// `run_server` had no instantiation step at all: it created only the
    /// services in `prog`, so `app`'s read of `dep` failed with
    /// `ServiceNotFound` before the server ever reached its event loop.
    #[tokio::test]
    async fn server_startup_instantiates_locally_resolved_imports() {
        let mut interner = Interner::new();
        let (full, imports, prog) = server_asts(&mut interner);
        let app = interner.insert("app");
        let dep = interner.insert("dep");

        let runtime = started(interner, full, imports, &prog, HashMap::new()).await;

        assert!(
            runtime.manager().services.contains_key(&dep),
            "the imported service must be instantiated"
        );
        assert!(runtime.manager().services.contains_key(&app));
    }

    /// The same, with an unrelated `-i` flag present.
    ///
    /// This is the configuration the deleted `target_ast` ternary broke: any
    /// `-i` flag made the caller pass the root program in place of the unified
    /// AST, dropping every import. A flag naming some other service must not
    /// change which services this program brings up.
    #[tokio::test]
    async fn server_startup_keeps_imports_when_an_unrelated_remote_is_configured() {
        let mut interner = Interner::new();
        let (full, imports, prog) = server_asts(&mut interner);
        let dep = interner.insert("dep");

        let mut remotes = HashMap::new();
        remotes.insert("far".to_string(), "/ip4/127.0.0.1/tcp/9000/far".to_string());

        let runtime = started(interner, full, imports, &prog, remotes).await;

        assert!(
            runtime.manager().services.contains_key(&dep),
            "an unrelated -i flag must not strip the program's imports"
        );
    }

    /// Server mode runs the program's own startup `update` statements, not
    /// only its `service` declarations
    #[tokio::test]
    async fn server_startup_runs_the_programs_startup_updates() {
        let mut interner = Interner::new();
        let full = parser::parse_string(
            "service dep { var x = 1; } service app { def y = dep.x + 1; } update app { pub def z = y + 1; }",
            &mut interner,
        )
        .expect("fixture parses");
        let imports = parser::parse_string("service dep { var x = 1; }", &mut interner)
            .expect("fixture parses");
        let prog = parser::parse_string(
            "service app { def y = dep.x + 1; } update app { pub def z = y + 1; }",
            &mut interner,
        )
        .expect("fixture parses");
        let app = interner.insert("app");
        let z = interner.insert("z");

        let runtime = started(interner, full, imports, &prog, HashMap::new()).await;

        assert_eq!(
            runtime.manager().services[&app].vars[&z].value,
            meerkat_lib::ast::Value::Int { val: 3 },
            "the startup update must be applied"
        );
        assert!(
            watched(&prog, runtime.manager()).contains(&Expr::ServiceAccess {
                service: app,
                member: z,
            }),
            "--watch must include defs introduced by startup updates"
        );
    }

    /// Build a single-node `Manager` from source, with no network layer.
    async fn manager_from(code: &str) -> Manager {
        let mut interner = Interner::new();
        let ast = parser::parse_string(code, &mut interner).expect("valid syntax");
        let mut node = Node::new();
        node.interner = interner;
        node.unified_ast = ast.clone();
        node.static_checks().expect("static checks must pass");
        let local_ast = node.unified_ast.clone();
        node.on_manager_startup(true, None, HashMap::new(), &local_ast)
            .await
            .expect("service init must succeed")
    }

    /// A read of `service.member` by some transaction, as it sits on the queue
    fn parked_lookup(manager: &Manager, service: Symbol, member: Symbol) -> ParkedRequest {
        ParkedRequest::Lookup {
            request_id: 1,
            reply_to: String::new(),
            service,
            member,
            tid: TxnId::new(manager.node_id),
        }
    }

    fn nothing_parked_on(manager: &Manager, key: &WaitKey) -> bool {
        manager.wait_queue.get(key).is_none_or(|w| w.is_empty())
    }

    /// A participant action that fails terminally releases its locks, so
    /// whatever was parked behind them has to be woken.
    ///
    /// The failure surfaces as an `EvalError`, with nowhere to return the freed
    /// keys; without the deferred queue the parked request would wait for the
    /// life of the process on a lock nobody holds.
    #[tokio::test]
    async fn test_terminal_participant_action_wakes_parked_requests() {
        use meerkat_lib::runtime::ast::{ActionStmt, Expr, Value};

        let mut manager = manager_from("service foo { var x = 0; }").await;
        let foo = manager.interner.insert("foo");
        let x = manager.interner.insert("x");
        let key = WaitKey::Member(manager.service_net_id_for_name(foo), x);
        let parked = parked_lookup(&manager, foo, x);
        manager.park_request_key(key.clone(), parked);

        // A composed action that write-locks `foo.x` and then fails terminally.
        let stmts = vec![
            ActionStmt::Assign {
                name: x,
                expr: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            ActionStmt::Assert(
                Expr::Literal {
                    val: Value::Bool { val: false },
                },
                "always fails".to_string(),
            ),
        ];
        let tid = TxnId::new(manager.node_id);
        let action = ParkedRequest::Action {
            request_id: 2,
            reply_to: String::new(),
            service: foo,
            stmts,
            env: Vec::new(),
            tid,
        };
        manager.run_and_reply_or_park(action).await;

        assert!(
            nothing_parked_on(&manager, &key),
            "the failed action released `foo.x`, so the request parked on it must \
             have been re-dispatched"
        );
    }

    /// The same for a read that dies under wait-die, on a different branch of
    /// the dispatcher: the transaction had already locked `foo.y` before the
    /// read of `foo.x` that killed it.
    #[tokio::test]
    async fn test_terminal_participant_lookup_wakes_parked_requests() {
        use meerkat_lib::runtime::txn::{Transaction, VarLock};

        let mut manager = manager_from("service foo { var x = 0; var y = 0; }").await;
        let foo = manager.interner.insert("foo");
        let x = manager.interner.insert("x");
        let y = manager.interner.insert("y");
        let foo_sid = manager.service_net_id_for_name(foo);

        // An older transaction holds `foo.x`, so a younger reader dies on it.
        let older = TxnId {
            timestamp: 1,
            node_id: manager.node_id,
            iteration: 0,
        };
        let vars = &mut manager.services.get_mut(&foo).unwrap().vars;
        vars.get_mut(&x).unwrap().lock = VarLock::WriteLocked(older);

        // Our transaction already holds `foo.y` from an earlier statement.
        let mine = TxnId::new(manager.node_id);
        vars.get_mut(&y).unwrap().lock = VarLock::WriteLocked(mine.clone());
        let mut txn = Transaction::new(mine.clone());
        txn.locked.insert((foo_sid.clone(), y));
        manager.pending_txns.insert(mine.clone(), txn);

        let key = WaitKey::Member(foo_sid, y);
        let parked = parked_lookup(&manager, foo, y);
        manager.park_request_key(key.clone(), parked);

        let read = ParkedRequest::Lookup {
            request_id: 2,
            reply_to: String::new(),
            service: foo,
            member: x,
            tid: mine,
        };
        manager.run_and_reply_or_park(read).await;

        assert!(
            nothing_parked_on(&manager, &key),
            "the dead read released `foo.y`, so the request parked on it must have \
             been re-dispatched"
        );
    }
}
