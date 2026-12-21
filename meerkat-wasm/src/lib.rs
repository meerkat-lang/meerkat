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

thread_local! {
    /// The current load, counted: an earlier load's renderer stops writing
    /// to the page once a later load succeeds
    static LOAD: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The current load's runtime, stopped when a later load succeeds
    static RUNTIME: RefCell<Option<RuntimeHandle>> = const { RefCell::new(None) };
    /// The current load's summary, and whether `out` shows a render
    /// diagnostic instead, for a render to put the summary back
    static SUMMARY: RefCell<(String, bool)> = const { RefCell::new((String::new(), false)) };
}

fn write_out(msg: &str) {
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("out"))
    {
        el.set_text_content(Some(msg));
    }
}

/// Write a status line into the element with id `out`.
fn status(msg: &str) {
    SUMMARY.with(|s| s.borrow_mut().1 = false);
    write_out(msg);
}

/// Report why nothing can be rendered: in `out`, and on the status screen,
/// which is all a page loaded from URL parameters shows until a render,
/// with its spinner stopped. On a page already rendered, the status screen
/// is shown again above the last render
fn report(msg: &str) {
    write_out(msg);
    SUMMARY.with(|s| s.borrow_mut().1 = true);
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    if let Some(el) = doc.get_element_by_id("status-text") {
        el.set_text_content(Some(msg));
    }
    if let Ok(Some(spinner)) = doc.query_selector("#status .spinner") {
        spinner.remove();
    }
    if let Some(el) = doc.get_element_by_id("status") {
        let _ = el.remove_attribute("style");
    }
}

/// After a render, replace a render diagnostic in `out` with the summary.
/// An action's failure, written since, stays
fn recovered() {
    let summary = SUMMARY.with(|s| {
        let mut s = s.borrow_mut();
        std::mem::replace(&mut s.1, false).then(|| s.0.clone())
    });
    if let Some(summary) = summary {
        write_out(&summary);
    }
}

/// The `html` def to render: that of the first service `loaded` (in
/// declaration order) that declares one, or else the first service's, which
/// renders if a code update adds it. Imported services run on the server,
/// so they are not among these
fn html_def(manager: &mut Manager, loaded: &[Symbol]) -> Option<Expr> {
    let html = manager.interner.insert("html");
    let declares = |service: &Symbol| {
        manager
            .services
            .get(service)
            .is_some_and(|svc| svc.vars.contains_key(&html))
    };
    let service_name = *loaded
        .iter()
        .find(|service| declares(service))
        .or(loaded.first())?;
    Some(Expr::MemberAccess {
        service_name,
        member_name: html,
    })
}

thread_local! {
    /// Clicks submitted, finished, and failed, for the page and its tests:
    /// recorded as the `data-clicks-*` attributes of the document's body
    static CLICK_COUNTS: std::cell::Cell<[u32; 3]> = const { std::cell::Cell::new([0; 3]) };
}

/// Count a click as submitted (0), finished (1) or failed (2)
fn count_click(which: usize) {
    let counts = CLICK_COUNTS.with(|c| {
        let mut counts = c.get();
        counts[which] += 1;
        c.set(counts);
        counts
    });
    let Some(body) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.body())
    else {
        return;
    };
    for (name, n) in ["submitted", "finished", "failed"].iter().zip(counts) {
        let _ = body.set_attribute(&format!("data-clicks-{}", name), &n.to_string());
    }
}

/// Render each value of the `html` def the runtime sends, as it arrives,
/// with its handlers attached. Ends when the runtime shuts down
async fn render(mut html: Observations, actions: RuntimeHandle, load: u64) {
    while let Some(observed) = html.next().await {
        if LOAD.with(|l| l.get()) != load {
            // A later load owns the page
            return;
        }
        match observed {
            Ok(Value::Html(h)) => {
                render_to_dom(h.as_str());
                // #153: set_inner_html replaced the DOM nodes, so the
                // previous render's listeners went with them
                attach_handlers(&actions, h.handlers().to_vec());
                recovered();
            }
            Ok(other) => report(&format!("html is not HTML: {:?}", other)),
            Err(e) => report(&format!("html has no value: {}", e)),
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
            count_click(0);
            match actions.submit(CLICKS, run) {
                Ok(outcome) => wasm_bindgen_futures::spawn_local(async move {
                    let failure = match outcome.await {
                        Ok(Ok(_)) => None,
                        Ok(Err(e)) => Some(e.to_string()),
                        Err(_) => Some("the runtime stopped".to_string()),
                    };
                    if let Some(e) = failure {
                        status(&format!("action failed: {}", e));
                        count_click(2);
                    }
                    count_click(1);
                }),
                Err(e) => {
                    status(&format!("action failed: {}", e));
                    count_click(2);
                    count_click(1);
                }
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
    let (summary, loaded) = runtime
        .serve_until(async move { load(&mut handle, &path, server_addr).await })
        .await
        .map_err(js_err)?;

    // This load now owns the page: an earlier one's renderer stops writing
    // to it, and its runtime shuts down. A failed load above leaves the
    // earlier one running
    let load = LOAD.with(|l| {
        l.set(l.get() + 1);
        l.get()
    });
    if let Some(body) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.body())
    {
        let _ = body.set_attribute("data-load", &load.to_string());
    }
    let actions = runtime.handle();
    if let Some(earlier) = RUNTIME.with(|r| r.replace(Some(actions.clone()))) {
        let _ = earlier.stop();
        // Its view goes with it: controls left behind would submit to a
        // stopped runtime if this load cannot render
        render_to_dom("");
        HANDLER_CLOSURES.with(|c| c.borrow_mut().clear());
    }
    SUMMARY.with(|s| s.borrow_mut().0 = summary.clone());
    status(&summary);

    // The runtime sends the html def's current value at once, then each
    // change as the commit or delivery that makes it is handled
    let html = match runtime.with(|m| html_def(m, &loaded)) {
        Some(def) => match runtime.observe(def) {
            Ok(html) => Some(html),
            Err(e) => {
                report(&format!("cannot render html: {}", e));
                None
            }
        },
        None => {
            report("nothing to render: the file declares no service");
            None
        }
    };
    wasm_bindgen_futures::spawn_local(runtime.run());
    if let Some(html) = html {
        wasm_bindgen_futures::spawn_local(render(html, actions, load));
    }

    Ok(summary)
}

/// Fetch the `.mkt` at `path` from `server_addr`, parse it, and load it:
/// its imports are registered as remote, and its services instantiated,
/// subscribing to what they read. Returns a summary of what was loaded, and
/// the services instantiated, in declaration order
async fn load(
    handle: &mut ManagerHandle,
    path: &str,
    server_addr: Address,
) -> Result<(String, Vec<Symbol>), meerkat_lib::runtime::interpreter::EvalError> {
    // 1. Fetch source.
    let source = handle
        .fetch_service_source(path, server_addr.clone())
        .await?;

    // 2. Parse.
    let stmts = handle
        .with(|m| parser::parse_string(&source, &mut m.interner))
        .map_err(meerkat_lib::runtime::interpreter::EvalError::RuntimeError)?;

    // 3. Load: imports -> remote, services -> instantiate (auto-subscribes).
    //    A service the file declares is served here, never registered as
    //    remote, as for a native node's `-i` imports
    let local: std::collections::HashSet<Symbol> = stmts
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::Service { name, .. } => Some(*name),
            _ => None,
        })
        .collect();
    let mut summary = String::new();
    let mut loaded = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Import {
                path: _,
                service_name,
            } => {
                let name = handle.with(|m| m.interner.get(service_name).to_string());
                if local.contains(&service_name) {
                    summary.push_str(&format!(
                        "import {} ignored: the file declares it, so it runs here\n",
                        name
                    ));
                    continue;
                }
                handle.with(|m| {
                    m.remote_services.insert(service_name, server_addr.clone());
                });
                summary.push_str(&format!("import {} (remote)\n", name));
            }
            Stmt::Service { name, decls } => {
                handle.create_service(name, decls).await?;
                loaded.push(name);
                let name = handle.with(|m| m.interner.get(name).to_string());
                summary.push_str(&format!("service {} instantiated\n", name));
            }
            _ => {}
        }
    }
    if summary.is_empty() {
        summary.push_str("(no services or imports found)");
    }
    Ok((summary, loaded))
}
