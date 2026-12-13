//! #39: WebAssembly browser client for Meerkat. Connects to a Meerkat server
//! over libp2p WebSocket, fetches a `.mkt` file by path, parses it, and
//! instantiates its services. Imported services are registered as remote
//! (they live on the server), so their defs are live network lookups that
//! drive reactive updates. A background loop re-renders the `html` def to the
//! DOM as Update messages arrive.
//!
//! The node runs on a `Runtime`, spawned on the browser's executor (#213).
//! A click submits its handler as a `Command::Action`, which runs beside any
//! other, so a slow server action does not freeze unrelated controls.

use meerkat_lib::net::{Address, NetworkActor, NodeType};
use meerkat_lib::runtime::ast::{ActionStmt, Expr, Stmt, Value};
use meerkat_lib::runtime::driver::{Command, Runtime, RuntimeHandle};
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

/// Read the current rendered value of any loaded service's `html` def.
fn current_html(manager: &Manager, html_sym: Symbol) -> Option<String> {
    for svc in manager.services.values() {
        if let Some(vs) = svc.vars.get(&html_sym) {
            if let Value::Html(h) = &vs.value {
                return Some(h.to_string());
            }
        }
    }
    None
}

/// #153: read the event handlers bound in the current `html` value, as
/// (event, action-value) pairs. Returns an owned copy so no borrow of the
/// manager is held while listeners are attached.
fn current_handlers(manager: &Manager, html_sym: Symbol) -> Vec<(String, Value)> {
    for svc in manager.services.values() {
        if let Some(vs) = svc.vars.get(&html_sym) {
            if let Value::Html(h) = &vs.value {
                return h.handlers().to_vec();
            }
        }
    }
    Vec::new()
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
/// then run the node, with a background loop that re-renders the `html` def
/// as reactive updates arrive. Returns once loading is done; the node and the
/// loop keep running.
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

    let html_sym = runtime.with(|m| m.interner.insert("html"));
    let mut view = runtime.fork();
    let actions = runtime.handle();
    wasm_bindgen_futures::spawn_local(runtime.run());

    // Initial render, then attach click listeners for any handlers.
    let mut last = view.with(|m| current_html(m, html_sym));
    if let Some(html) = &last {
        render_to_dom(html);
        attach_handlers(&actions, view.with(|m| current_handlers(m, html_sym)));
    }

    // 4. Background render loop: re-render the html def whenever reactive
    //    Update messages, which the runtime applies, change it. Push-based
    //    rendering is slice W of the event-loop plan.
    wasm_bindgen_futures::spawn_local(async move {
        loop {
            // Wasm-safe yield (no tokio timer in the browser).
            gloo_timers::future::TimeoutFuture::new(100).await;
            let now = view.with(|m| current_html(m, html_sym));
            if now != last {
                if let Some(html) = &now {
                    render_to_dom(html);
                    // #153: re-attach listeners; set_inner_html replaced the
                    // DOM nodes, so previous listeners are gone with them.
                    attach_handlers(&actions, view.with(|m| current_handlers(m, html_sym)));
                }
                last = now;
            }
        }
    });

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
