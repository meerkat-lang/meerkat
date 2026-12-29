//! Structured HTML templates and values. Literal markup determines the tree;
//! interpolated strings remain text or attribute data, and handlers belong to
//! the element that declares them. Text formatting never includes handlers.

use std::fmt;
mod tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventPayload {
    None,
    String,
    Bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HtmlAttribute {
    Text {
        name: String,
        value: String,
    },
    Handler {
        event: String,
        payload: EventPayload,
        value: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HtmlNode {
    Text(String),
    Element {
        tag: String,
        attributes: Vec<HtmlAttribute>,
        children: Vec<HtmlNode>,
    },
}

use crate::runtime::ast::{Expr, Value};
use crate::runtime::interner::Interner;

/// An evaluated HTML value
///
/// The internal representation is deliberately private. See the module
/// documentation for the rationale behind treating HTML as an abstract
/// data type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Html {
    /// The rendered markup
    ///
    /// Private on purpose: no code outside this module may depend on HTML
    /// being represented as a string.
    rendered: String,
    nodes: Vec<HtmlNode>,
    /// #153: event handlers bound to elements, as (event name, action value)
    /// pairs. These are not part of the rendered string; the client attaches
    /// them as real listeners. Empty for HTML with no handlers.
    handlers: Vec<(String, Value)>,
}

impl Html {
    /// Construct an `Html` value from already-rendered markup
    ///
    /// Args:
    ///     `rendered` (`String`): The rendered markup text
    ///
    /// Returns:
    ///     `Html`: The constructed HTML value
    pub fn from_rendered(rendered: String) -> Self {
        let parts = vec![HtmlPart::Text(rendered.clone())];
        let nodes = tree::parse(&parts)
            .ok()
            .and_then(|nodes| tree::render(&nodes, &[], &Interner::new()))
            .unwrap_or_else(|| vec![HtmlNode::Text(rendered.clone())]);
        Self::from_nodes(nodes)
    }

    pub fn nodes(&self) -> &[HtmlNode] {
        &self.nodes
    }

    fn from_nodes(nodes: Vec<HtmlNode>) -> Self {
        let nodes = normalize(nodes);
        let mut rendered = String::new();
        let mut handlers = Vec::new();
        format_nodes(&nodes, &mut rendered, &mut handlers);
        Self {
            rendered,
            nodes,
            handlers,
        }
    }

    /// Flattened handler values for name-resolution validation. Rendering uses
    /// `nodes()` so each handler stays attached to its declaring element.
    pub fn handlers(&self) -> &[(String, Value)] {
        &self.handlers
    }

    /// Borrow the rendered markup as a string slice
    ///
    /// This is the read accessor used by the printer and the network codec.
    /// It exposes the rendered content without revealing that the value is
    /// stored as a string.
    ///
    /// Returns:
    ///     `&str`: The rendered markup
    pub fn as_str(&self) -> &str {
        &self.rendered
    }
}

/// Implement the `Display` trait for the `Html` type
///
/// Prints the rendered markup.
impl fmt::Display for Html {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.rendered)
    }
}

/// A single part of an HTML template: literal markup text or an embedded
/// expression to be evaluated and rendered in place.
///
/// This type is internal to the html module. Outside code never sees that an
/// HTML template is a sequence of text and expressions; it works through
/// [`HtmlTemplate`]'s interface. Keeping this private is what allows a future
/// structured representation to remain private while validation applies to
/// templates and rendering uses the evaluated tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum HtmlPart {
    Text(String),
    Expr(Box<Expr>),
    /// #153: an event handler bound to an `on*` attribute. `event` is the
    /// attribute name (e.g. "onclick"); `expr` evaluates to an action value.
    Handler {
        event: String,
        /// Quote around the handler in the source, if any. `format_with` emits
        /// it on both sides, and it is never part of the surrounding text.
        quote: Option<char>,
        expr: Box<Expr>,
    },
}

/// The representation of an HTML template expression, before evaluation.
///
/// The internal structure (a list of text and embedded expressions) is
/// private. Callers construct a template by parsing, reach the embedded
/// expressions through [`HtmlTemplate::embedded_exprs`] /
/// [`HtmlTemplate::embedded_exprs_mut`] (for dependency analysis and alpha
/// renaming), and render it through [`HtmlTemplate::render`]. This mirrors the
/// [`Html`] value ADT. The parser validates the literal tree before accepting
/// a template.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HtmlTemplate {
    parts: Vec<HtmlPart>,
    nodes: Result<Vec<tree::TemplateNode>, String>,
}

impl HtmlTemplate {
    pub(crate) fn validate(&self) -> Result<(), String> {
        self.nodes.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// Event payload contracts, paired with the original handler expressions.
    pub(crate) fn handler_exprs(&self) -> Vec<(&Expr, EventPayload)> {
        let mut handlers = Vec::new();
        if let Ok(nodes) = &self.nodes {
            tree::handlers(nodes, &mut handlers);
        }
        let expressions: Vec<_> = self.embedded_exprs().collect();
        handlers
            .into_iter()
            .map(|(index, payload)| (expressions[index], payload))
            .collect()
    }

    /// Iterate the embedded expressions of this template, in order.
    ///
    /// Used by dependency analysis and alpha renaming so those passes can
    /// operate on the interpolated expressions without knowing how the
    /// template is represented.
    pub fn embedded_exprs(&self) -> impl Iterator<Item = &Expr> {
        self.parts.iter().filter_map(|p| match p {
            HtmlPart::Text(_) => None,
            HtmlPart::Expr(e) => Some(e.as_ref()),
            HtmlPart::Handler { expr, .. } => Some(expr.as_ref()),
        })
    }

    /// Mutable counterpart to [`HtmlTemplate::embedded_exprs`].
    pub fn embedded_exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.parts.iter_mut().filter_map(|p| match p {
            HtmlPart::Text(_) => None,
            HtmlPart::Expr(e) => Some(e.as_mut()),
            HtmlPart::Handler { expr, .. } => Some(expr.as_mut()),
        })
    }

    /// Format the template while delegating interpolated expressions.
    ///
    /// Event-handler attributes retain their original quote style.
    pub(crate) fn format_with(&self, mut format_expr: impl FnMut(&Expr) -> String) -> String {
        let mut formatted = String::new();

        for part in &self.parts {
            match part {
                HtmlPart::Text(text) => formatted.push_str(text),
                HtmlPart::Expr(expr) => {
                    formatted.push('{');
                    formatted.push_str(&format_expr(expr));
                    formatted.push('}');
                }
                HtmlPart::Handler { event, quote, expr } => {
                    formatted.push_str(event);
                    formatted.push('=');
                    if let Some(quote) = quote {
                        formatted.push(*quote);
                    }
                    formatted.push('{');
                    formatted.push_str(&format_expr(expr));
                    formatted.push('}');
                    if let Some(quote) = quote {
                        formatted.push(*quote);
                    }
                }
            }
        }

        formatted
    }

    /// #39: Print this template's AST structure via the given printer.
    ///
    /// The html module owns how a template is displayed, so the internal
    /// representation stays hidden even from the printer. Literal text is
    /// printed directly; embedded expressions are delegated back to the
    /// printer's `print_expr`.
    pub fn print_ast(&self, printer: &crate::runtime::ast::printer::AstPrinter, indent: usize) {
        for part in &self.parts {
            match part {
                HtmlPart::Text(t) => {
                    printer.print_indent(indent);
                    println!("Text: {:?}", t);
                }
                HtmlPart::Expr(e) => printer.print_expr(e, indent),
                HtmlPart::Handler { event, expr, .. } => {
                    printer.print_indent(indent);
                    println!("Handler({}):", event);
                    printer.print_expr(expr, indent + 1);
                }
            }
        }
    }

    /// Render the template into an [`Html`] value.
    ///
    /// The caller supplies the already-evaluated value for each embedded
    /// expression, in the same order as [`HtmlTemplate::embedded_exprs`]. The
    /// evaluator owns evaluation (it has the async context); this method owns
    /// building the evaluated tree. Strings become text or attribute data;
    /// nested HTML values contribute their existing nodes. Other values use
    /// their interner-aware display. The text serializer escapes values and
    /// omits event handlers.
    ///
    /// Returns `None` if `values` has fewer entries than there are embedded
    /// expressions (a caller bug).
    pub fn render(&self, values: &[Value], interner: &Interner) -> Option<Html> {
        let nodes = tree::render(self.nodes.as_ref().ok()?, values, interner)?;
        Some(Html::from_nodes(nodes))
    }
}

/// Builder for [`HtmlTemplate`].
///
/// The parser constructs a template through this builder, appending literal
/// text and embedded expressions, without naming the internal `HtmlPart`
/// representation. This keeps the template representation encapsulated in this
/// module while interning stays in `runtime::parser` (the interner is
/// append-only and only `parser`/`net::codec` may write to it).
#[derive(Debug, Default)]
pub struct HtmlTemplateBuilder {
    parts: Vec<HtmlPart>,
}

impl HtmlTemplateBuilder {
    /// Create an empty builder.
    pub fn new() -> Self {
        HtmlTemplateBuilder { parts: Vec::new() }
    }

    /// Append literal markup text (skips empty strings).
    pub fn push_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.parts.push(HtmlPart::Text(text.to_string()));
        }
    }

    /// Append an embedded (interpolated) expression.
    pub fn push_expr(&mut self, expr: Expr) {
        self.parts.push(HtmlPart::Expr(Box::new(expr)));
    }

    /// #153: append an event handler bound to an `on*` attribute.
    pub fn push_handler(&mut self, event: String, expr: Expr) {
        self.push_handler_with_quote(event, None, expr);
    }

    /// Append a handler expression, preserving the quote around it in the source.
    pub(crate) fn push_handler_with_quote(
        &mut self,
        event: String,
        quote: Option<char>,
        expr: Expr,
    ) {
        self.parts.push(HtmlPart::Handler {
            event,
            quote,
            expr: Box::new(expr),
        });
    }

    /// Finish building the template.
    pub fn build(self) -> HtmlTemplate {
        HtmlTemplate {
            nodes: tree::parse(&self.parts),
            parts: self.parts,
        }
    }
}

fn normalize(nodes: Vec<HtmlNode>) -> Vec<HtmlNode> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            HtmlNode::Text(text) => {
                if let Some(HtmlNode::Text(previous)) = out.last_mut() {
                    previous.push_str(&text);
                } else if !text.is_empty() {
                    out.push(HtmlNode::Text(text));
                }
            }
            HtmlNode::Element {
                tag,
                attributes,
                children,
            } => out.push(HtmlNode::Element {
                tag,
                attributes,
                children: normalize(children),
            }),
        }
    }
    out
}

fn escape(text: &str, out: &mut String, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}
fn format_nodes(nodes: &[HtmlNode], out: &mut String, handlers: &mut Vec<(String, Value)>) {
    for node in nodes {
        match node {
            HtmlNode::Text(text) => escape(text, out, false),
            HtmlNode::Element {
                tag,
                attributes,
                children,
            } => {
                out.push('<');
                out.push_str(tag);
                for attr in attributes {
                    match attr {
                        HtmlAttribute::Text { name, value } => {
                            out.push(' ');
                            out.push_str(name);
                            out.push_str("=\"");
                            escape(value, out, true);
                            out.push('"');
                        }
                        HtmlAttribute::Handler { event, value, .. } => {
                            handlers.push((event.clone(), value.clone()))
                        }
                    }
                }
                out.push('>');
                format_nodes(children, out, handlers);
                if !tree::is_void(tag) {
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify that an `Html` value round-trips its rendered content through
    /// the public accessor and `Display`.
    #[test]
    fn test_html_render_roundtrip() {
        let html = Html::from_rendered("<p>The count is 0.</p>".to_string());
        assert_eq!(html.as_str(), "<p>The count is 0.</p>");
        assert_eq!(html.to_string(), "<p>The count is 0.</p>");
    }

    /// Verify that equality is by rendered content.
    #[test]
    fn test_html_equality() {
        let a = Html::from_rendered("<b>x</b>".to_string());
        let b = Html::from_rendered("<b>x</b>".to_string());
        let c = Html::from_rendered("<b>y</b>".to_string());
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn test_html_render_uses_interner_and_preserves_other_values_and_handlers() {
        let mut interner = Interner::new();
        let entries = interner.insert("entries");
        let id = interner.insert("id");
        let record = Value::Record {
            fields: vec![(
                entries,
                Value::List {
                    vals: vec![Value::Record {
                        fields: vec![(id, Value::Int { val: 1 })],
                    }],
                },
            )],
        };
        let string = Value::String {
            val: "hello".to_string(),
        };
        let embedded_html = Value::Html(Html::from_rendered("<strong>ok</strong>".to_string()));
        let handler = Value::Int { val: 7 };

        let mut builder = HtmlTemplateBuilder::new();
        builder.push_text("<p>");
        builder.push_expr(Expr::Literal {
            val: record.clone(),
        });
        builder.push_text(" / ");
        builder.push_expr(Expr::Literal {
            val: string.clone(),
        });
        builder.push_text(" / ");
        builder.push_expr(Expr::Literal {
            val: embedded_html.clone(),
        });
        builder.push_text("</p><button ");
        builder.push_handler(
            "onclick".to_string(),
            Expr::Literal {
                val: handler.clone(),
            },
        );
        builder.push_text(">go</button>");

        let template = builder.build();
        let rendered = template
            .render(&[record, string, embedded_html, handler.clone()], &interner)
            .expect("all embedded expressions have values");

        assert_eq!(
            rendered.as_str(),
            "<p>{entries: [{id: 1}]} / hello / <strong>ok</strong></p><button>go</button>"
        );
        assert_eq!(rendered.handlers(), &[("onclick".to_string(), handler)]);
    }
}
