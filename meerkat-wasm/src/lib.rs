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
use meerkat_lib::runtime::manager::{local_service_names, Manager};
use meerkat_lib::runtime::{nameres, parser};
use std::cell::RefCell;
use wasm_bindgen::prelude::*;

/// The session clicks submit their actions on
const CLICKS: u64 = 0;
type EventClosure = Closure<dyn FnMut(web_sys::Event)>;

fn js_err<E: std::fmt::Display>(e: E) -> JsValue {
    JsValue::from_str(&e.to_string())
}

/// What the page holds for the load that owns it
#[derive(Default)]
struct PageState {
    /// The current load's number: loads count up as each takes over the
    /// page, and an earlier load's renderer and clicks stop writing to it
    load: u64,
    /// The current load's runtime, stopped when a later load takes over
    runtime: Option<RuntimeHandle>,
    /// The current load's summary, which a render puts back in `out`
    summary: String,
    /// Whether `out` shows a render diagnostic in place of the summary
    diagnosed: bool,
    /// Clicks submitted, finished and failed, for the page and its tests:
    /// the body's `data-clicks-*` attributes
    clicks: [u32; 3],
    /// #153: the current render's event closures, kept alive until the next
    /// render or load replaces their DOM nodes, so rerenders do not leak closures
    handlers: Vec<EventClosure>,
    rendering: bool,
}

thread_local! {
    static PAGE: RefCell<PageState> = RefCell::new(PageState::default());
}

/// Run `f` on the page's state. It must make no DOM call and drop no
/// closure: either could re-enter and find the state borrowed
fn page<R>(f: impl FnOnce(&mut PageState) -> R) -> R {
    PAGE.with(|p| f(&mut p.borrow_mut()))
}

/// Whether `load` still owns the page
fn current(load: u64) -> bool {
    page(|p| p.load) == load
}

fn document() -> Option<web_sys::Document> {
    web_sys::window().and_then(|w| w.document())
}

/// Write an HTML string into the element with id `render`.
fn render_to_dom(html: &str) {
    if let Some(el) = document().and_then(|d| d.get_element_by_id("render")) {
        el.set_inner_html(html);
    }
}

fn write_out(msg: &str) {
    if let Some(el) = document().and_then(|d| d.get_element_by_id("out")) {
        el.set_text_content(Some(msg));
    }
}

/// Write a status line into the element with id `out`.
fn status(msg: &str) {
    page(|p| p.diagnosed = false);
    write_out(msg);
}

/// Report why nothing can be rendered: in `out`, and on the status screen,
/// which is all a page loaded from URL parameters shows until a render,
/// with its spinner stopped. On a page already rendered, the status screen
/// is shown again above the last render
fn report(msg: &str) {
    write_out(msg);
    page(|p| p.diagnosed = true);
    let Some(doc) = document() else { return };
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
    let summary = page(|p| std::mem::replace(&mut p.diagnosed, false).then(|| p.summary.clone()));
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
    let service = *loaded
        .iter()
        .find(|service| declares(service))
        .or(loaded.first())?;
    Some(Expr::ServiceAccess {
        service,
        member: html,
    })
}

/// Count a click as submitted (0), finished (1) or failed (2)
fn count_click(which: usize) {
    let counts = page(|p| {
        p.clicks[which] += 1;
        p.clicks
    });
    let Some(body) = document().and_then(|d| d.body()) else {
        return;
    };
    for (name, n) in ["submitted", "finished", "failed"].iter().zip(counts) {
        let _ = body.set_attribute(&format!("data-clicks-{}", name), &n.to_string());
    }
}

/// Render each value of the `html` def the runtime sends, as it arrives,
/// with its handlers attached. Ends when the runtime shuts down, or when a
/// later load owns the page
async fn render(mut html: Observations, actions: RuntimeHandle, load: u64) {
    while let Some(observed) = html.next().await {
        if !current(load) {
            return;
        }
        match observed {
            Ok(Value::Html(h)) => match render_html(&actions, &h, load) {
                Ok(()) => recovered(),
                Err(e) => report(&format!(
                    "cannot render html: {}",
                    e.as_string().unwrap_or_else(|| format!("{e:?}"))
                )),
            },
            Ok(other) => report(&format!("html is not HTML: {:?}", other)),
            Err(e) => report(&format!("html has no value: {}", e)),
        }
    }
}

/// Drop the current render's event closures, outside the state's borrow
fn drop_handlers() {
    drop(page(|p| std::mem::take(&mut p.handlers)));
}

/// Build a new tree off the page. Only a successful render replaces the old
/// nodes and listeners; interpolated values never pass through an HTML parser.
fn render_html(
    actions: &RuntimeHandle,
    html: &meerkat_lib::runtime::html::Html,
    load: u64,
) -> Result<(), JsValue> {
    let doc = document().ok_or_else(|| js_err("no document"))?;
    let root = doc
        .get_element_by_id("render")
        .ok_or_else(|| js_err("no render root"))?;
    let fragment = doc.create_document_fragment();
    let mut handlers = Vec::new();
    append_nodes(
        &doc,
        fragment.as_ref(),
        html.nodes(),
        actions,
        load,
        &mut handlers,
        false,
    )?;
    let focus = focused_control(&doc, &root);
    // Removing a focused dirty input can synchronously fire change/blur.
    // Those events belong to the renderer, not another user action.
    page(|p| p.rendering = true);
    root.set_text_content(None);
    let appended = root.append_child(&fragment);
    if appended.is_ok() {
        restore_focus(&root, focus);
    }
    page(|p| p.rendering = false);
    appended?;
    drop_handlers();
    page(|p| p.handlers = handlers);
    Ok(())
}
#[derive(PartialEq, Eq)]
struct Selection {
    start: u32,
    end: u32,
    direction: String,
}
fn selection(element: &web_sys::Element) -> Option<Selection> {
    let (start, end, direction) =
        if let Some(input) = element.dyn_ref::<web_sys::HtmlInputElement>() {
            (
                input.selection_start(),
                input.selection_end(),
                input.selection_direction(),
            )
        } else {
            let area = element.dyn_ref::<web_sys::HtmlTextAreaElement>()?;
            (
                area.selection_start(),
                area.selection_end(),
                area.selection_direction(),
            )
        };
    Some(Selection {
        start: start.ok()??,
        end: end.ok()??,
        direction: direction.ok()??,
    })
}
struct FocusedControl {
    path: Vec<u32>,
    tag: String,
    selection: Option<Selection>,
}
fn focused_control(doc: &web_sys::Document, root: &web_sys::Element) -> Option<FocusedControl> {
    let focused = doc.active_element()?;
    let mut node = focused.clone();
    let mut path = Vec::new();
    while !node.is_same_node(Some(root.as_ref())) {
        let parent = node.parent_element()?;
        // Text interpolation can add/remove text nodes without moving controls.
        let children = parent.children();
        path.push((0..children.length()).find(|&i| {
            children
                .item(i)
                .is_some_and(|child| child.is_same_node(Some(node.as_ref())))
        })?);
        node = parent;
    }
    Some(FocusedControl {
        path,
        tag: focused.tag_name(),
        selection: selection(&focused),
    })
}
fn restore_focus(root: &web_sys::Element, focus: Option<FocusedControl>) {
    let Some(focus) = focus else { return };
    let mut node = root.clone();
    for i in focus.path.into_iter().rev() {
        let Some(child) = node.children().item(i) else {
            return;
        };
        node = child;
    }
    let Some(element) = node.dyn_ref::<web_sys::HtmlElement>() else {
        return;
    };
    if element.tag_name() != focus.tag {
        return;
    }
    let _ = element.focus();
    if let Some(desired) = focus.selection {
        let before = selection(&node);
        let result = if let Some(input) = node.dyn_ref::<web_sys::HtmlInputElement>() {
            input.set_selection_range_with_direction(desired.start, desired.end, &desired.direction)
        } else if let Some(area) = node.dyn_ref::<web_sys::HtmlTextAreaElement>() {
            area.set_selection_range_with_direction(desired.start, desired.end, &desired.direction)
        } else {
            return;
        };
        if result.is_ok() && selection(&node) != before {
            // Changing selection queues a select event (HTML's selection algorithm).
            // Consume just that event on this new node, before its action listeners;
            // subsequent user selections must still run their handlers.
            let suppress =
                Closure::once_into_js(|event: web_sys::Event| event.stop_immediate_propagation());
            let options = web_sys::AddEventListenerOptions::new();
            options.set_capture(true);
            options.set_once(true);
            let _ = node.add_event_listener_with_callback_and_add_event_listener_options(
                "select",
                suppress.unchecked_ref(),
                &options,
            );
        }
    }
}

fn append_nodes(
    doc: &web_sys::Document,
    parent: &web_sys::Node,
    nodes: &[meerkat_lib::runtime::html::HtmlNode],
    actions: &RuntimeHandle,
    load: u64,
    handlers: &mut Vec<EventClosure>,
    in_svg: bool,
) -> Result<(), JsValue> {
    use meerkat_lib::runtime::html::{HtmlAttribute, HtmlNode};
    for node in nodes {
        let child: web_sys::Node = match node {
            HtmlNode::Text(text) => doc.create_text_node(text).into(),
            HtmlNode::Element {
                tag,
                attributes,
                children,
            } => {
                let svg = in_svg || tag.eq_ignore_ascii_case("svg");
                let element = if svg {
                    doc.create_element_ns(Some("http://www.w3.org/2000/svg"), tag)?
                } else {
                    doc.create_element(tag)?
                };
                for attr in attributes {
                    match attr {
                        HtmlAttribute::Text { name, value } => {
                            element.set_attribute(name, value)?
                        }
                        HtmlAttribute::Handler {
                            event,
                            payload,
                            value,
                        } => {
                            let closure =
                                event_handler(actions.clone(), value.clone(), *payload, load)?;
                            let event = event
                                .strip_prefix("on")
                                .ok_or_else(|| js_err("invalid event name"))?;
                            element.add_event_listener_with_callback(
                                event,
                                closure.as_ref().unchecked_ref(),
                            )?;
                            handlers.push(closure);
                        }
                    }
                }
                append_nodes(
                    doc,
                    element.as_ref(),
                    children,
                    actions,
                    load,
                    handlers,
                    svg && !tag.eq_ignore_ascii_case("foreignObject"),
                )?;
                element.into()
            }
        };
        parent.append_child(&child)?;
    }
    Ok(())
}
fn event_value(
    event: &web_sys::Event,
    payload: meerkat_lib::runtime::html::EventPayload,
) -> Result<Option<Value>, String> {
    use meerkat_lib::runtime::html::EventPayload;
    if payload == EventPayload::None {
        return Ok(None);
    }
    let target = event
        .current_target()
        .ok_or("event has no current target")?;
    if let Some(input) = target.dyn_ref::<web_sys::HtmlInputElement>() {
        return Ok(Some(match payload {
            EventPayload::Bool => Value::Bool {
                val: input.checked(),
            },
            _ => Value::String { val: input.value() },
        }));
    }
    if payload == EventPayload::String {
        if let Some(input) = target.dyn_ref::<web_sys::HtmlTextAreaElement>() {
            return Ok(Some(Value::String { val: input.value() }));
        }
        if let Some(input) = target.dyn_ref::<web_sys::HtmlSelectElement>() {
            return Ok(Some(Value::String { val: input.value() }));
        }
    }
    Err("value-carrying event requires an input, textarea or select element".into())
}
fn event_handler(
    actions: RuntimeHandle,
    action: Value,
    payload: meerkat_lib::runtime::html::EventPayload,
    load: u64,
) -> Result<EventClosure, JsValue> {
    use meerkat_lib::runtime::html::EventPayload;
    match (&action, payload) {
        (Value::ActionClosure { .. }, EventPayload::None) => {}
        (Value::Closure { params, .. }, EventPayload::String | EventPayload::Bool)
            if params.len() == 1 && params[0].ty.as_ref().is_none_or(|ty| match payload {
                EventPayload::String => *ty == meerkat_lib::runtime::tt::Type::String,
                EventPayload::Bool => *ty == meerkat_lib::runtime::tt::Type::Bool,
                EventPayload::None => false,
            }) => {}
        _ => return Err(js_err("HTML handler must be an action, or a one-argument function returning an action for a value-carrying event")),
    }
    Ok(Closure::<dyn FnMut(web_sys::Event)>::new(
        move |event: web_sys::Event| {
            if !current(load) || page(|p| p.rendering) {
                return;
            }
            let payload = match event_value(&event, payload) {
                Ok(value) => value,
                Err(error) => {
                    report(&error);
                    return;
                }
            };
            let mut expr = Expr::Literal {
                val: action.clone(),
            };
            if let Some(value) = payload {
                expr = Expr::Call {
                    func: Box::new(expr),
                    args: vec![Expr::Literal { val: value }],
                };
            }
            let run = Command::Action {
                service: Symbol::empty(),
                statements: vec![ActionStmt::Do(expr)],
                env: Vec::new(),
            };
            count_click(0);
            let failed = move |e: String| {
                let msg = format!("action failed: {}", e);
                if current(load) {
                    status(&msg);
                } else {
                    web_sys::console::warn_1(&format!("earlier load's {}", msg).into());
                }
                count_click(2);
            };
            match actions.submit(CLICKS, run) {
                Ok(outcome) => wasm_bindgen_futures::spawn_local(async move {
                    match outcome.await {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => failed(e.to_string()),
                        Err(_) => failed("the runtime stopped".to_string()),
                    }
                    count_click(1);
                }),
                Err(e) => {
                    failed(e.to_string());
                    count_click(1);
                }
            }
        },
    ))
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

    // This load now owns the page: an earlier one's renderer and clicks stop
    // writing to it, its runtime shuts down, and its view and listeners go,
    // since controls left behind would submit to a stopped runtime if this
    // load cannot render. A failed load above leaves the earlier one running
    let actions = runtime.handle();
    let (load, earlier) = page(|p| {
        p.load += 1;
        p.summary = summary.clone();
        (p.load, p.runtime.replace(actions.clone()))
    });
    if let Some(body) = document().and_then(|d| d.body()) {
        let _ = body.set_attribute("data-load", &load.to_string());
    }
    if let Some(earlier) = earlier {
        let _ = earlier.stop();
        render_to_dom("");
        drop_handlers();
    }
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

    // 2. Parse, and resolve names, as static checks do: imports are services.
    //    Only the imports and services run here, so only they are resolved:
    //    a test of an imported service, say, is no reason to refuse the page
    let stmts = handle
        .with(|m| {
            let mut stmts = parser::parse_string(&source, &mut m.interner)?;
            stmts.retain(|stmt| matches!(stmt, Stmt::Import { .. } | Stmt::Service { .. }));
            nameres::resolve(&mut stmts).map_err(|e| e.message(&m.interner))?;
            Ok(stmts)
        })
        .map_err(meerkat_lib::runtime::interpreter::EvalError::RuntimeError)?;

    // 3. Load: imports -> remote, services -> instantiate (auto-subscribes).
    //    A service the file declares is served here, never registered as
    //    remote, as for a native node's `-i` imports
    let local = local_service_names(&stmts);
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
