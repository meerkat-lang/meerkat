//! Parse literal markup separately from interpolated values. An expression is
//! a token, so its result can never change the surrounding markup structure.
use super::{EventPayload, HtmlAttribute, HtmlNode, HtmlPart};
use crate::runtime::{ast::Value, interner::Interner};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Token {
    Char(char),
    Expr(usize),
    Handler(String, usize),
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Segment {
    Text(String),
    Expr(usize),
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Attribute {
    Value(String, Vec<Segment>),
    Handler(String, usize),
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum TemplateNode {
    Text(Vec<Segment>),
    Element {
        tag: String,
        attributes: Vec<Attribute>,
        children: Vec<TemplateNode>,
    },
}

pub(super) fn parse(parts: &[HtmlPart]) -> Result<Vec<TemplateNode>, String> {
    let mut tokens = Vec::new();
    let mut index = 0;
    for part in parts {
        match part {
            HtmlPart::Text(text) => tokens.extend(text.chars().map(Token::Char)),
            HtmlPart::Expr(_) => {
                tokens.push(Token::Expr(index));
                index += 1;
            }
            HtmlPart::Handler { event, .. } => {
                tokens.push(Token::Handler(event.to_ascii_lowercase(), index));
                index += 1;
            }
        }
    }
    Parser { tokens, at: 0 }.nodes(None, 0)
}
struct Parser {
    tokens: Vec<Token>,
    at: usize,
}
impl Parser {
    fn ch(&self) -> Option<char> {
        match self.tokens.get(self.at) {
            Some(Token::Char(c)) => Some(*c),
            _ => None,
        }
    }
    fn eat(&mut self, c: char) -> bool {
        if self.ch() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn space(&mut self) {
        while self.ch().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }
    fn name(&mut self) -> Result<String, String> {
        let mut name = String::new();
        while let Some(c) = self
            .ch()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        {
            name.push(c);
            self.at += 1;
        }
        if name.is_empty() {
            Err("expected an HTML tag or attribute name".into())
        } else {
            Ok(name)
        }
    }
    fn nodes(&mut self, closing: Option<&str>, depth: usize) -> Result<Vec<TemplateNode>, String> {
        if depth > crate::runtime::limits::MAX_ANALYSIS_DEPTH {
            return Err("HTML nesting limit exceeded".into());
        }
        let mut nodes = Vec::new();
        while self.at < self.tokens.len() {
            if !self.eat('<') {
                let mut segments = Vec::new();
                self.segments(&mut segments, |c, _| c == '<')?;
                nodes.push(TemplateNode::Text(segments));
                continue;
            }
            if self.eat('/') {
                let name = self.name()?;
                self.space();
                if !self.eat('>') || !closing.is_some_and(|tag| tag.eq_ignore_ascii_case(&name)) {
                    return Err(format!("unexpected HTML closing tag </{name}>"));
                }
                return Ok(nodes);
            }
            if self.eat('!') {
                if !self.eat('-') || !self.eat('-') {
                    return Err("expected an HTML comment".into());
                }
                let mut closed = false;
                while self.at < self.tokens.len() {
                    if self.tokens.get(self.at..self.at + 3)
                        == Some(&[Token::Char('-'), Token::Char('-'), Token::Char('>')])
                    {
                        self.at += 3;
                        closed = true;
                        break;
                    }
                    if !matches!(self.tokens[self.at], Token::Char(_)) {
                        return Err("interpolation inside an HTML comment is unsupported".into());
                    }
                    self.at += 1;
                }
                if !closed {
                    return Err("unterminated HTML comment".into());
                }
                continue;
            }
            let tag = self.name()?;
            // Creating live DOM script nodes would execute text which the old
            // innerHTML renderer kept inert. Templates have no script escape hatch.
            if tag
                .rsplit(':')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("script"))
            {
                return Err("script elements are not supported in HTML templates".into());
            }
            let mut attributes = Vec::new();
            let self_closing;
            loop {
                self.space();
                if self.eat('>') {
                    self_closing = false;
                    break;
                }
                if self.eat('/') {
                    if !self.eat('>') {
                        return Err("expected /> in HTML".into());
                    }
                    self_closing = true;
                    break;
                }
                let attr =
                    if let Some(Token::Handler(event, index)) = self.tokens.get(self.at).cloned() {
                        self.at += 1;
                        Attribute::Handler(event, index)
                    } else {
                        let name = self.name()?;
                        self.space();
                        let mut value = Vec::new();
                        if self.eat('=') {
                            self.space();
                            let quote = self.ch().filter(|c| matches!(c, '\'' | '"'));
                            if let Some(q) = quote {
                                self.at += 1;
                                self.segments(&mut value, |c, _| c == q)?;
                                if !self.eat(q) {
                                    return Err("unterminated HTML attribute".into());
                                }
                            } else {
                                self.segments(&mut value, |c, next| {
                                    c.is_whitespace() || c == '>' || (c == '/' && next == Some('>'))
                                })?;
                                if value.is_empty() {
                                    return Err("expected an HTML attribute value".into());
                                }
                            }
                        }
                        if name.to_ascii_lowercase().starts_with("on") {
                            let [Segment::Expr(index)] = value.as_slice() else {
                                return Err(
                                    "HTML event attributes require one interpolated handler".into(),
                                );
                            };
                            Attribute::Handler(name.to_ascii_lowercase(), *index)
                        } else {
                            Attribute::Value(name, value)
                        }
                    };
                let name = match &attr {
                    Attribute::Value(name, _) | Attribute::Handler(name, _) => name,
                };
                if attributes.iter().any(|a| match a {
                    Attribute::Value(n, _) | Attribute::Handler(n, _) => {
                        n.eq_ignore_ascii_case(name)
                    }
                }) {
                    return Err(format!("duplicate HTML attribute {name}"));
                }
                attributes.push(attr);
            }
            if tag.eq_ignore_ascii_case("input") && attributes.iter().any(|a| matches!(a, Attribute::Handler(event, _) if event == "onchange"))
                && attributes.iter().any(|a| matches!(a, Attribute::Value(name, parts) if name.eq_ignore_ascii_case("type") && parts.iter().any(|p| matches!(p, Segment::Expr(_))))) {
                return Err("an input with onchange needs a literal type attribute so its event payload type is known".into());
            }
            let children = if self_closing || is_void(&tag) {
                Vec::new()
            } else {
                self.nodes(Some(&tag), depth + 1)?
            };
            nodes.push(TemplateNode::Element {
                tag,
                attributes,
                children,
            });
        }
        if let Some(tag) = closing {
            Err(format!("missing HTML closing tag </{tag}>"))
        } else {
            Ok(nodes)
        }
    }
    fn segments(
        &mut self,
        result: &mut Vec<Segment>,
        stop: impl Fn(char, Option<char>) -> bool,
    ) -> Result<(), String> {
        let mut text = String::new();
        while let Some(token) = self.tokens.get(self.at) {
            match token {
                Token::Char(c)
                    if stop(
                        *c,
                        match self.tokens.get(self.at + 1) {
                            Some(Token::Char(next)) => Some(*next),
                            _ => None,
                        },
                    ) =>
                {
                    break
                }
                Token::Char(c) => text.push(*c),
                Token::Expr(index) => {
                    if !text.is_empty() {
                        result.push(Segment::Text(entities(&text)));
                        text.clear();
                    }
                    result.push(Segment::Expr(*index));
                }
                Token::Handler(..) => {
                    return Err("an HTML handler must belong to an element's opening tag".into())
                }
            }
            self.at += 1;
        }
        if !text.is_empty() {
            result.push(Segment::Text(entities(&text)));
        }
        Ok(())
    }
}
pub(super) fn is_void(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}
// Decode literal references before creating text/attribute DOM nodes. Dynamic
// text is already data and never passes through this decoder.
fn entities(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(end) = rest
            .find(['&', ';'])
            .filter(|&end| rest.as_bytes()[end] == b';')
        {
            let name = &rest[..end];
            let decoded = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|n| u32::from_str_radix(n, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|n| n.parse().ok()))
                    .and_then(char::from_u32),
            };
            if let Some(c) = decoded {
                out.push(c);
                rest = &rest[end + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}
fn value_text(value: &Value, interner: &Interner) -> String {
    match value {
        Value::String { val } => val.clone(),
        other => other.display(interner).to_string(),
    }
}
fn render_segments(parts: &[Segment], values: &[Value], interner: &Interner) -> Option<String> {
    let mut text = String::new();
    for part in parts {
        match part {
            Segment::Text(s) => text.push_str(s),
            Segment::Expr(i) => text.push_str(&value_text(values.get(*i)?, interner)),
        }
    }
    Some(text)
}
fn payload(tag: &str, event: &str, attributes: &[Attribute]) -> EventPayload {
    match event {
        "oninput" => EventPayload::String,
        "onchange" => {
            let checkbox = tag.eq_ignore_ascii_case("input") && attributes.iter().any(|a| matches!(a, Attribute::Value(name, parts) if name.eq_ignore_ascii_case("type") && matches!(parts.as_slice(), [Segment::Text(t)] if t.eq_ignore_ascii_case("checkbox"))));
            if checkbox {
                EventPayload::Bool
            } else {
                EventPayload::String
            }
        }
        _ => EventPayload::None,
    }
}
pub(super) fn handlers(nodes: &[TemplateNode], out: &mut Vec<(usize, EventPayload)>) {
    for node in nodes {
        if let TemplateNode::Element {
            tag,
            attributes,
            children,
            ..
        } = node
        {
            for attr in attributes {
                if let Attribute::Handler(event, index) = attr {
                    out.push((*index, payload(tag, event, attributes)));
                }
            }
            handlers(children, out);
        }
    }
}
pub(super) fn render(
    nodes: &[TemplateNode],
    values: &[Value],
    interner: &Interner,
) -> Option<Vec<HtmlNode>> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            TemplateNode::Text(parts) => {
                for part in parts {
                    match part {
                        Segment::Text(text) => out.push(HtmlNode::Text(text.clone())),
                        Segment::Expr(index) => match values.get(*index)? {
                            Value::Html(html) => out.extend(html.nodes().iter().cloned()),
                            value => out.push(HtmlNode::Text(value_text(value, interner))),
                        },
                    }
                }
            }
            TemplateNode::Element {
                tag,
                attributes,
                children,
            } => {
                let mut attrs = Vec::new();
                for attr in attributes {
                    attrs.push(match attr {
                        Attribute::Value(name, parts) => {
                            let boolean = matches!(
                                name.to_ascii_lowercase().as_str(),
                                "checked"
                                    | "disabled"
                                    | "selected"
                                    | "multiple"
                                    | "required"
                                    | "readonly"
                                    | "hidden"
                                    | "autofocus"
                                    | "open"
                            );
                            let value = if boolean {
                                if let [Segment::Expr(index)] = parts.as_slice() {
                                    match values.get(*index)? {
                                        Value::Bool { val: false } => continue,
                                        Value::Bool { val: true } => String::new(),
                                        _ => render_segments(parts, values, interner)?,
                                    }
                                } else {
                                    render_segments(parts, values, interner)?
                                }
                            } else {
                                render_segments(parts, values, interner)?
                            };
                            HtmlAttribute::Text {
                                name: name.clone(),
                                value,
                            }
                        }
                        Attribute::Handler(event, index) => HtmlAttribute::Handler {
                            event: event.clone(),
                            payload: payload(tag, event, attributes),
                            value: values.get(*index)?.clone(),
                        },
                    });
                }
                out.push(HtmlNode::Element {
                    tag: tag.clone(),
                    attributes: attrs,
                    children: render(children, values, interner)?,
                });
            }
        }
    }
    Some(out)
}
