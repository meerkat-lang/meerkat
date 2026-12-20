//! #39: WebAssembly browser client for Meerkat. Connects to a Meerkat server
//! over libp2p WebSocket, fetches a `.mkt` file by path, parses it, and
//! instantiates its services. Imported services are registered as remote
//! (they live on the server), so their defs are live network lookups that
//! drive reactive updates. The runtime pushes each new value of the `html` def
//! (`Runtime::observe`), which is rendered to the DOM as it arrives, with no
//! polling (#154).
//!
//! The node runs on a `Runtime`, spawned on the browser's executor (#213).
//! A click submits its handler as a `Command::Action`, which runs beside any
//! other, so a slow server action does not freeze unrelated controls.

use meerkat_lib::net::{Address, NetworkActor, NodeType};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Stmt, Value};
use meerkat_lib::runtime::driver::{Command, Observations, Runtime, RuntimeHandle};
use meerkat_lib::runtime::exec::ManagerHandle;
use meerkat_lib::runtime::interner::{Interner, Symbol};
use meerkat_lib::runtime::manager::Manager;
use meerkat_lib::runtime::parser;
use std::cell::RefCell;
use wasm_bindgen::prelude::*;

/// The session clicks submit their actions on
const CLICKS: u64 = 0;

fn js_err<E: std::fmt::Display>(e: E) -> JsValue {
    JsValue::from_str(&e.to_string())
}

/// Write an HTML string into the element with id `render`.
fn render_to_dom(html: &str) {
    if let Some(win) = web_sys::window() {
        if let Some(doc) = win.document() {
            if let Some(el) = doc.get_element_by_id("render") {
                el.set_inner_html(html);
            }
        }
    }
}

/// Write a status line into the element with id `out`.
fn status(msg: &str) {
    if let Some(win) = web_sys::window() {
        if let Some(doc) = win.document() {
            if let Some(el) = doc.get_element_by_id("out") {
                el.set_text_content(Some(msg));
            }
        }
    }
}

/// The `html` def to render: the first loaded service that declares one.
/// Imported services run on the server, so they are not among these
fn html_def(manager: &mut Manager) -> Option<Expr> {
    let html = manager.interner.insert("html");
    manager
        .services
        .iter()
        .find(|(_, svc)| svc.vars.contains_key(&html))
        .map(|(&service_name, _)| Expr::MemberAccess {
            service_name,
            member_name: html,
        })
}

/// Render each value of the `html` def the runtime sends, as it arrives,
/// with its handlers attached. Ends when the runtime shuts down
async fn render(mut html: Observations, actions: RuntimeHandle) {
    while let Some(observed) = html.recv().await {
        match observed {
            Ok(Value::Html(h)) => {
                render_to_dom(h.as_str());
                // #153: set_inner_html replaced the DOM nodes, so the
                // previous render's listeners went with them
                attach_handlers(&actions, h.handlers().to_vec());
            }
            Ok(other) => status(&format!("html is not HTML: {:?}", other)),
            Err(e) => status(&format!("html has no value: {}", e)),
        }
    }
}

// #153: attach DOM click listeners for the current html value's handlers.
//
// For now this special-cases the single-button counter demo: each `onclick`
// handler is bound to the first `<button>` in the render target. General
// element-to-handler binding needs a full tree render on the wasm side and is
// tracked as a follow-up. On click, the handler's action value (an
// `ActionClosure`) is submitted to the runtime as an action of its own; a DOM
// listener is synchronous, so a task of its own awaits the outcome.

thread_local! {
    // #153: keep the current render's event closures alive. attach_handlers
    // clears this before each render, dropping the previous render's
    // closures, so repeated re-renders do not leak closures unboundedly
    // (set_inner_html has already discarded the DOM nodes they were on).
    static HANDLER_CLOSURES: RefCell<Vec<Closure<dyn FnMut()>>> =
        const { RefCell::new(Vec::new()) };
}

fn attach_handlers(actions: &RuntimeHandle, handlers: Vec<(String, Value)>) {
    use wasm_bindgen::JsCast;
    let Some(win) = web_sys::window() else { return };
    let Some(doc) = win.document() else { return };
    let Some(root) = doc.get_element_by_id("render") else {
        return;
    };
    // #153: drop the previous render's closures before creating this render's.
    HANDLER_CLOSURES.with(|c| c.borrow_mut().clear());
    for (event, action) in handlers {
        // #153: map an on* attribute to a DOM event name by dropping "on"
        // (onclick -> click, oninput -> input). Bind onclick to a button and
        // other events to an input, if present under the render root.
        let Some(dom_event) = event.strip_prefix("on") else {
            continue;
        };
        let dom_event = dom_event.to_string();
        let selector = if dom_event == "click" {
            "button"
        } else {
            "input"
        };
        let Ok(Some(target)) = root.query_selector(selector) else {
            continue;
        };
        let actions = actions.clone();
        let closure = Closure::<dyn FnMut()>::new(move || {
            // Only ActionClosure is runnable in this slice (no-argument
            // actions). Lambda-valued handlers for value-carrying events are a
            // planned follow-up.
            if !matches!(action, Value::ActionClosure { .. }) {
                return;
            }
            let run = Command::Action {
                service: Symbol::empty(),
                statements: vec![ActionStmt::Do(Expr::Literal {
                    val: action.clone(),
                })],
                env: Vec::new(),
            };
            match actions.submit(CLICKS, run) {
                Ok(outcome) => wasm_bindgen_futures::spawn_local(async move {
                    if let Ok(Err(e)) = outcome.await {
                        status(&format!("action failed: {}", e));
                    }
                }),
                Err(e) => status(&format!("action failed: {}", e)),
            }
        });
        let _ = target
            .dyn_ref::<web_sys::EventTarget>()
            .unwrap()
            .add_event_listener_with_callback(&dom_event, closure.as_ref().unchecked_ref());
        // #153: retain this render's closure (dropped on the next render's
        // clear) rather than leaking it with forget().
        HANDLER_CLOSURES.with(|c| c.borrow_mut().push(closure));
    }
}

/// Connect to `server_ws_addr`, fetch and instantiate the `.mkt` at `path`,
/// then run the node, rendering the `html` def each time the runtime pushes
/// a new value. Returns once loading is done; the node and the rendering keep
/// running.
#[wasm_bindgen]
pub async fn load_service(server_ws_addr: String, path: String) -> Result<String, JsValue> {
    console_error_panic_hook::set_once();

    let net = NetworkActor::new(NodeType::Server).await.map_err(js_err)?;
    let peer_id = net.local_peer_id();

    let mut manager = Manager::new(Interner::new());
    manager.network = Some(net);
    manager.set_local_address(format!("/p2p/{}", peer_id));

    // Browsers can only dial WebSocket transports. Reject a non-ws multiaddr
    // early (e.g. the TCP "Server listening at" address) with a clear message.
    if !server_ws_addr.contains("/ws") {
        return Err(js_err(
            "Expected a WebSocket address containing /ws, e.g. /ip4/127.0.0.1/tcp/9001/ws/p2p/<peer_id>",
        ));
    }
    let server_addr = Address::new(server_ws_addr);

    let mut runtime = Runtime::new(manager);
    let mut handle = runtime.fork();
    let summary = runtime
        .serve_until(async move { load(&mut handle, &path, server_addr).await })
        .await
        .map_err(js_err)?;
    status(&summary);

    // The runtime sends the html def's current value at once, then each
    // change as the commit or delivery that makes it is handled
    let html = match runtime.with(html_def) {
        Some(def) => Some(runtime.observe(def).map_err(js_err)?),
        None => None,
    };
    let actions = runtime.handle();
    wasm_bindgen_futures::spawn_local(runtime.run());
    if let Some(html) = html {
        wasm_bindgen_futures::spawn_local(render(html, actions));
    }

    Ok(summary)
}

/// Fetch the `.mkt` at `path` from `server_addr`, parse it, and load it:
/// its imports are registered as remote, and its services instantiated,
/// subscribing to what they read. Returns a summary of what was loaded
async fn load(
    handle: &mut ManagerHandle,
    path: &str,
    server_addr: Address,
) -> Result<String, meerkat_lib::runtime::interpreter::EvalError> {
    // 1. Fetch source.
    let source = handle
        .fetch_service_source(path, server_addr.clone())
        .await?;

    // 2. Parse.
    let stmts = handle
        .with(|m| parser::parse_string(&source, &mut m.interner))
        .map_err(meerkat_lib::runtime::interpreter::EvalError::RuntimeError)?;

    // 3. Load: imports -> remote, services -> instantiate (auto-subscribes).
    let mut summary = String::new();
    for stmt in stmts {
        match stmt {
            Stmt::Import {
                path: _,
                service_name,
            } => {
                let name = handle.with(|m| {
                    m.remote_services.insert(service_name, server_addr.clone());
                    m.interner.get(service_name).to_string()
                });
                summary.push_str(&format!("import {} (remote)\n", name));
            }
            Stmt::Service { name, decls } => {
                handle.create_service(name, decls).await?;
                let name = handle.with(|m| m.interner.get(name).to_string());
                summary.push_str(&format!("service {} instantiated\n", name));
            }
            _ => {}
        }
    }
    if summary.is_empty() {
        summary.push_str("(no services or imports found)");
    }
    Ok(summary)
}
