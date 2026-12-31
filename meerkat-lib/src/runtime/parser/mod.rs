pub mod lex;

// LALRPOP-generated parser
#[allow(clippy::all)]
#[allow(unused)]
pub mod meerkat {
    include!(concat!(env!("OUT_DIR"), "/runtime/parser/meerkat.rs"));
}

/// Result of attempting to parse a `REPL` input buffer using `ReplParseResult`
pub enum ReplParseResult {
    /// Input parsed successfully into one or more statements
    Complete(Vec<crate::ast::Stmt>),
    /// Input is syntactically incomplete (e.g., an open brace with no matching close)
    ///
    /// The `REPL` should prompt for more input and append it to the buffer
    Incomplete,
    /// Input has a real syntax error that won't be resolved by adding more text
    Error(String),
}

use crate::ast::Stmt;
use crate::runtime::interner::Interner;
use crate::runtime::limits::{MAX_IDENTIFIER_LENGTH, MAX_STRING_LITERAL_LENGTH};
use logos::Logos;

/// Parse a string input into a vector of statements
///
/// Args:
///     `input` (`&str`): The raw string input to parse
///     `interner` (`&mut Interner`): The string interner instance
///
/// Returns:
///     `Result<Vec<Stmt>, String>`: The parsed statements, or an error string
/// #39: Lex `src` into a token stream, enforcing the identifier and string
/// literal length limits. Shared by the top-level parse paths and html
/// interpolation parsing so the checks cannot drift out of sync.
fn build_validated_lex_stream(src: &str) -> Result<Vec<(usize, lex::Token<'_>, usize)>, String> {
    let mut lex_stream = Vec::new();
    for (t, span) in lex::Token::lexer(src).spanned() {
        match t {
            lex::Token::Ident(name) | lex::Token::AtIdent(name)
                if name.len() > MAX_IDENTIFIER_LENGTH =>
            {
                return Err(format!(
                    "Parse error: identifier exceeds maximum length of {} characters",
                    MAX_IDENTIFIER_LENGTH
                ));
            }
            lex::Token::StrLit(val) if val.len() > MAX_STRING_LITERAL_LENGTH => {
                return Err(format!(
                    "Parse error: string literal exceeds maximum length of {} characters",
                    MAX_STRING_LITERAL_LENGTH
                ));
            }
            _ => {}
        }
        lex_stream.push((span.start, t, span.end));
    }
    Ok(lex_stream)
}

pub fn parse_string(input: &str, interner: &mut Interner) -> Result<Vec<Stmt>, String> {
    let lex_stream = build_validated_lex_stream(input)?;

    meerkat::ProgParser::new()
        .parse(input, interner, lex_stream)
        .map_err(|e| format!("Parse error: {:?}", e))
}

/// Parse a file path into a vector of statements
///
/// Args:
///     `filename` (`&str`): The path of the file to parse
///     `interner` (`&mut Interner`): The string interner instance
///
/// Returns:
///     `Result<Vec<Stmt>, String>`: The parsed statements, or an error string
pub fn parse_file(filename: &str, interner: &mut Interner) -> Result<Vec<Stmt>, String> {
    let content =
        std::fs::read_to_string(filename).map_err(|e| format!("Failed to read file: {}", e))?;
    parse_string(&content, interner)
}

/// Try to parse accumulated `REPL` input, distinguishing incomplete input from real errors
///
/// Returns `Incomplete` when the grammar signals `UnrecognizedEof`, meaning the user
/// is mid-statement and the `REPL` should collect more lines before evaluating
///
/// Args:
///     `input` (`&str`): The accumulated REPL input buffer
///     `interner` (`&mut Interner`): The string interner instance
///
/// Returns:
///     `ReplParseResult`: The parsed result status
pub fn parse_repl(input: &str, interner: &mut Interner) -> ReplParseResult {
    use lalrpop_util::ParseError;

    if input.trim().is_empty() {
        return ReplParseResult::Incomplete;
    }

    let mut lex_stream = Vec::new();
    for (t, span) in lex::Token::lexer(input).spanned() {
        match t {
            lex::Token::Ident(name) | lex::Token::AtIdent(name)
                if name.len() > MAX_IDENTIFIER_LENGTH =>
            {
                return ReplParseResult::Error(format!(
                    "Parse error: identifier exceeds maximum length of {} characters",
                    MAX_IDENTIFIER_LENGTH
                ));
            }
            lex::Token::StrLit(val) if val.len() > MAX_STRING_LITERAL_LENGTH => {
                return ReplParseResult::Error(format!(
                    "Parse error: string literal exceeds maximum length of {} characters",
                    MAX_STRING_LITERAL_LENGTH
                ));
            }
            _ => {}
        }
        lex_stream.push((span.start, t, span.end));
    }

    let parser = meerkat::ProgParser::new();
    match parser.parse(input, interner, lex_stream) {
        Ok(stmts) => match stmts.first() {
            Some(_) => ReplParseResult::Complete(stmts),
            None => ReplParseResult::Incomplete,
        },
        Err(ParseError::UnrecognizedEof { .. }) => ReplParseResult::Incomplete,
        Err(e) => ReplParseResult::Error(format!("{:?}", e)),
    }
}

/// #39: Parse the raw body of an HTML literal into an `HtmlTemplate`.
///
/// Lives in `runtime::parser` because it interns (via the expression parser),
/// and only `parser`/`net::codec` may write to the append-only interner. The
/// template representation itself is owned by `runtime::html`; this function
/// builds one through the html builder without naming its internal parts.
///
/// Literal text is copied verbatim; each brace-delimited `{ ... }`
/// interpolation is parsed as an expression through the public `Expr` rule.
/// A `{` with no matching `}` is a parse error.
/// #153: if `text` ends with an event-attribute prefix like `onclick=` or
/// `onclick="` (optionally with a quote), return the event name and the byte
/// offset where the attribute begins, so the caller can strip it from the
/// literal text and treat the following `{expr}` as an event handler rather
/// than interpolated content. Only names beginning with `on` qualify.
fn trailing_event_attr(text: &str) -> Option<(String, usize, Option<char>)> {
    let bytes = text.as_bytes();
    let mut i = bytes.len();
    // optional opening quote right before the `{`
    let mut quote = None;
    if i > 0 && (bytes[i - 1] == b'"' || bytes[i - 1] == b'\'') {
        quote = Some(bytes[i - 1] as char);
        i -= 1;
    }
    // require an `=`
    if i == 0 || bytes[i - 1] != b'=' {
        return None;
    }
    i -= 1;
    let name_end = i;
    // attribute name: ascii letters/digits/-, scanning left
    while i > 0 {
        let b = bytes[i - 1];
        if b.is_ascii_alphanumeric() || b == b'-' {
            i -= 1;
        } else {
            break;
        }
    }
    let name = &text[i..name_end];
    // the char before the name must be whitespace or `<` (attribute boundary)
    let boundary_ok = i == 0 || {
        let pb = bytes[i - 1];
        pb.is_ascii_whitespace() || pb == b'<'
    };
    if boundary_ok && name.len() > 2 && name.starts_with("on") {
        Some((name.to_string(), i, quote))
    } else {
        None
    }
}

pub fn parse_template(
    raw: &str,
    interner: &mut Interner,
) -> Result<crate::runtime::html::HtmlTemplate, String> {
    let mut builder = crate::runtime::html::HtmlTemplateBuilder::new();
    let mut text = String::new();
    let mut cursor = 0;

    while let Some(relative_open) = raw[cursor..].find('{') {
        let open = cursor + relative_open;
        text.push_str(&raw[cursor..open]);
        // #153: detect an event-attribute prefix so the following
        // interpolation becomes a handler, not rendered content.
        let handler_event = trailing_event_attr(&text);
        if let Some((_, start, _)) = &handler_event {
            text.truncate(*start);
        }
        builder.push_text(std::mem::take(&mut text).as_str());

        let expression_start = open + 1;
        let end = match lex::find_interpolation_end(&raw[expression_start..]) {
            lex::InterpolationScan::Closed(end) => end,
            error => {
                return Err(match error {
                    lex::InterpolationScan::UnterminatedString => {
                        "Parse error: unterminated string literal in html interpolation".to_string()
                    }
                    lex::InterpolationScan::Unterminated => {
                        "Parse error: unterminated { } interpolation in html literal".to_string()
                    }
                    lex::InterpolationScan::ClosingParen(_) => {
                        "Parse error: unexpected ) in html interpolation".to_string()
                    }
                    lex::InterpolationScan::InvalidToken => {
                        "Parse error: invalid token in html interpolation".to_string()
                    }
                    lex::InterpolationScan::Closed(_) => unreachable!(),
                });
            }
        };
        let close = expression_start + end - 1;
        let expr = parse_expr_fragment(raw[expression_start..close].trim(), interner)?;
        cursor = expression_start + end;

        match handler_event {
            Some((event, _, quote)) => {
                // The quotes belong to the handler, so the closing one must
                // not end up in the following literal text.
                if let Some(quote) = quote {
                    if !raw[cursor..].starts_with(quote) {
                        return Err(format!(
                            "Parse error: expected closing {quote} after {event} handler in html literal"
                        ));
                    }
                    cursor += quote.len_utf8();
                }
                builder.push_handler_with_quote(event, quote, expr);
            }
            None => builder.push_expr(expr),
        }
    }
    text.push_str(&raw[cursor..]);
    builder.push_text(text.as_str());
    Ok(builder.build())
}

/// #39: Parse a single interpolation fragment into an `Expr` using the public
/// `Expr` grammar rule, reusing the same lexer and parser as top-level code.
/// The identifier and string-literal length limits enforced by the top-level
/// parser are applied here too, so interpolations cannot bypass those limits.
fn parse_expr_fragment(src: &str, interner: &mut Interner) -> Result<crate::ast::Expr, String> {
    let lex_stream = build_validated_lex_stream(src)?;
    meerkat::ExprParser::new()
        .parse(src, interner, lex_stream)
        .map_err(|e| format!("Parse error in html interpolation: {:?}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::interner::Interner;

    #[test]
    fn record_fields_take_full_expressions() {
        let mut interner = Interner::new();
        for value in [
            "1 + 2",
            "2 * 3",
            "1 == 1",
            "0..3",
            "if true then 1 else 2",
            "-1",
            "{g: 2 + 3}.g",
        ] {
            let expected = format!("{{f: ({value}), next: 4}}");
            let source = format!("{{f: {value}, next: 4,}}");
            assert_eq!(
                parse_expr_fragment(&source, &mut interner).unwrap(),
                parse_expr_fragment(&expected, &mut interner).unwrap(),
                "{source}"
            );
        }
    }

    #[test]
    fn field_labels_are_only_allowed_in_braces() {
        let mut interner = Interner::new();
        for source in ["f: 1", "[f: 1]", "call(f: 1)", "{f: g: 1}"] {
            assert!(
                parse_expr_fragment(source, &mut interner).is_err(),
                "{source}"
            );
        }
    }

    /// Verify that parsing an identifier exceeding the limit
    /// returns an error
    #[test]
    fn test_parse_oversized_identifier() {
        let mut interner = Interner::new();
        let long_ident = "a".repeat(MAX_IDENTIFIER_LENGTH + 1);
        for input in [
            format!("let {} = 42;", long_ident),
            format!("@{} do act;", long_ident),
        ] {
            let error = parse_string(&input, &mut interner).unwrap_err();
            assert!(error.contains("identifier exceeds maximum length"));
            let ReplParseResult::Error(error) = parse_repl(&input, &mut interner) else {
                panic!("the REPL accepts {input}");
            };
            assert!(error.contains("identifier exceeds maximum length"));
        }
    }

    /// Verify that parsing a string literal exceeding the limit
    /// returns an error
    #[test]
    fn test_parse_oversized_string_literal() {
        let mut interner = Interner::new();
        let long_str = "a".repeat(MAX_STRING_LITERAL_LENGTH + 1);
        let input = format!("let x = \"{}\";", long_str);
        let res = parse_string(&input, &mut interner);
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .contains("string literal exceeds maximum length"));
    }
    /// Verify that parsing an assertion captures the correct
    /// raw string
    #[test]
    fn test_parse_assert_captures_string() {
        use crate::ast::{ActionStmt, Stmt};

        let mut interner = Interner::new();
        let input = "assert (x == 5);";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok());
        let ast = res.unwrap();
        assert_eq!(ast.len(), 1);
        match &ast[0] {
            Stmt::ActionStmt(ActionStmt::Assert(_, text)) => {
                assert_eq!(text, "x == 5");
            }
            _ => panic!("Expected ActionStmt::Assert"),
        }
    }

    #[test]
    fn test_parse_update_block() {
        use crate::ast::Stmt;
        let mut interner = Interner::new();
        let input = "update MyService { var x = 5; }";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok(), "Failed to parse update block: {:?}", res);
        let ast = res.unwrap();
        assert_eq!(ast.len(), 1);
        match &ast[0] {
            Stmt::Update {
                service_name,
                decls,
            } => {
                assert_eq!(interner.get(*service_name), "MyService");
                assert_eq!(decls.len(), 1);
            }
            _ => panic!("Expected Stmt::Update"),
        }
    }

    /// Verify that parsing an assertion exceeding length
    /// limit fails
    #[test]
    fn test_parse_oversized_assert() {
        let mut interner = Interner::new();
        let limit = MAX_STRING_LITERAL_LENGTH;
        let long_expr = "1+".repeat((limit / 2) + 1) + "1";
        let input = format!("assert ({});", long_expr);
        let res = parse_string(&input, &mut interner);
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .contains("Assertion text exceeds maximum length"));
    }

    /// Verify that parsing an `assert` exceeding the length limit
    /// returns a `ParseError::User` error variant
    #[test]
    fn test_parse_oversized_assert_error_type() {
        use lalrpop_util::ParseError;
        let mut interner = Interner::new();
        let limit = MAX_STRING_LITERAL_LENGTH;
        let half_limit = limit / 2;
        let repeat_count = half_limit + 1;
        let repeated = "1+".repeat(repeat_count);
        let long_expr = format!("{}1", repeated);
        let input = format!("assert ({});", long_expr);
        let mut lex_stream = Vec::new();
        for (t, span) in lex::Token::lexer(&input).spanned() {
            lex_stream.push((span.start, t, span.end));
        }
        let parser = meerkat::ProgParser::new();
        let res = parser.parse(&input, &mut interner, lex_stream);
        assert!(matches!(
            res,
            Err(ParseError::User { ref error }) if error.contains("Assertion text exceeds maximum length")
        ));
    }

    /// Verify that parsing a table declaration with unified `int` type
    /// is successful
    #[test]
    fn test_parse_table_definition() {
        use crate::ast::{Decl, Stmt, TableType};

        let mut interner = Interner::new();
        let input = "service test_srv { \
            table test_tbl { \
                id: int, \
                name: string, \
                active: bool, \
            }; \
        }";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok());
        let ast = res.unwrap();
        assert_eq!(ast.len(), 1);
        if let Stmt::Service { decls, .. } = &ast[0] {
            assert_eq!(decls.len(), 1);
            if let Decl::TableDecl { fields, .. } = &decls[0] {
                assert_eq!(fields.len(), 3);
                assert_eq!(fields[0].ty, TableType::Int);
                assert_eq!(fields[1].ty, TableType::String);
                assert_eq!(fields[2].ty, TableType::Bool);
            } else {
                panic!("Expected TableDecl");
            }
        } else {
            panic!("Expected Service Stmt");
        }
    }

    /// Parse a `map` projection over a table with a named-record body
    #[test]
    fn test_parse_map_expression() {
        use crate::ast::{Decl, Expr, Stmt};

        let mut interner = Interner::new();
        let input = "service board { \
            table tasks { id: int, done: bool, }; \
            def open = map (m in tasks where !m.done) { id: m.id }; \
        }";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok(), "{:?}", res.err());
        let ast = res.unwrap();
        if let Stmt::Service { decls, .. } = &ast[0] {
            let Decl::DefDecl { val, .. } = &decls[1] else {
                panic!("Expected DefDecl");
            };
            assert!(
                matches!(val, Expr::Map { .. }),
                "expected Map, got {:?}",
                val
            );
        } else {
            panic!("Expected Service Stmt");
        }
    }

    /// #39: parse_template splits literal text and interpolations, exposing the
    /// embedded expression through the template interface.
    #[test]
    fn test_parse_template_interpolation() {
        use crate::ast::Expr;
        let mut interner = Interner::new();
        let template =
            parse_template("The count is {count}.", &mut interner).expect("should parse");
        let exprs: Vec<&Expr> = template.embedded_exprs().collect();
        assert_eq!(exprs.len(), 1, "expected one embedded expression");
        assert!(
            matches!(exprs[0], Expr::Variable { .. }),
            "expected Variable, got {:?}",
            exprs[0]
        );
    }

    /// #39: a template with no interpolation exposes no embedded expressions.
    #[test]
    fn test_parse_template_text_only() {
        let mut interner = Interner::new();
        let template = parse_template("<p>hello</p>", &mut interner).expect("should parse");
        assert_eq!(template.embedded_exprs().count(), 0);
    }

    /// #153: an `on*` attribute interpolation becomes a handler part, and
    /// the `on...=` prefix is stripped from the literal text.
    #[test]
    fn test_event_attr_becomes_handler() {
        let mut interner = Interner::new();
        let template = parse_template("<button onclick={bump}>go</button>", &mut interner).unwrap();
        // the handler's expr is still an embedded expr (so deps track it)
        assert_eq!(template.embedded_exprs().count(), 1);
        // and it is recorded as a handler, not content: rendering it with a
        // placeholder value must not put the value inside the markup.
        let printed = format!("{:?}", template);
        assert!(
            printed.contains("Handler"),
            "expected a Handler part, got {}",
            printed
        );
        assert!(
            !printed.contains("onclick="),
            "onclick= prefix should be stripped from literal text: {}",
            printed
        );
    }

    /// #393: neither quote of a quoted handler attribute is rendered, and
    /// formatting the template restores both.
    #[test]
    fn test_quoted_event_attr_consumes_both_quotes() {
        use crate::ast::Value;
        for (source, markup) in [
            (
                "<button onclick=\"{bump}\">go</button>",
                "<button >go</button>",
            ),
            (
                "<button onclick='{bump}' class=\"wide\">go</button>",
                "<button  class=\"wide\">go</button>",
            ),
        ] {
            let mut interner = Interner::new();
            let template = parse_template(source, &mut interner).unwrap();
            let html = template
                .render(&[Value::Int { val: 1 }], &interner)
                .expect("the handler has a value");
            assert_eq!(html.as_str(), markup);

            let formatted =
                crate::runtime::update::format_expr(&crate::ast::Expr::Html(template), &interner);
            assert_eq!(formatted, format!("({source})"));
        }
    }

    /// #393: a quoted handler must end with the quote it started with.
    #[test]
    fn test_quoted_event_attr_requires_matching_closing_quote() {
        for source in [
            "<button onclick=\"{bump}>go</button>",
            "<button onclick=\"{bump}'>go</button>",
            "<button onclick='{bump}",
        ] {
            let mut interner = Interner::new();
            let error = parse_template(source, &mut interner).unwrap_err();
            assert!(error.contains("expected closing"), "unexpected: {error}");
        }
    }

    /// #39: an unterminated interpolation is an error, not a panic.
    #[test]
    fn test_parse_template_unterminated() {
        let mut interner = Interner::new();
        let res = parse_template("count is {count", &mut interner);
        assert!(res.is_err());
    }

    #[test]
    fn test_parse_template_ignores_delimiters_in_strings() {
        use crate::ast::{Expr, Value};
        for (source, expected) in [
            (r#"<p>{"}"}</p>"#, "}"),
            (r#"<p>{"{"}</p>"#, "{"),
            (r#"<p>{"})"}</p>"#, "})"),
            (r#"<p>{"a\"}</p>"#, r#"a\"#),
        ] {
            let mut interner = Interner::new();
            let template = parse_template(source, &mut interner).unwrap();
            let exprs: Vec<&Expr> = template.embedded_exprs().collect();
            assert_eq!(exprs.len(), 1, "{source}");
            assert_eq!(
                exprs[0],
                &Expr::Literal {
                    val: Value::String {
                        val: expected.to_string(),
                    },
                },
                "{source}"
            );
        }

        // Matching Token::StrLit (`"[^"]*"`), `\` does not escape `"`.
        let mut interner = Interner::new();
        let template = parse_template(r#"<p>{"a\"}"}</p>"#, &mut interner).unwrap();
        assert_eq!(
            template.embedded_exprs().collect::<Vec<_>>(),
            vec![&Expr::Literal {
                val: Value::String {
                    val: r#"a\"#.to_string(),
                },
            }]
        );
        let html = template
            .render(
                &[Value::String {
                    val: r#"a\"#.into(),
                }],
                &interner,
            )
            .unwrap();
        assert_eq!(html.as_str(), r#"<p>"a\""}</p>"#);
    }

    #[test]
    fn test_parse_template_ignores_comments_and_nested_html_context() {
        use crate::ast::Expr;

        for source in [
            r#"<p>{ /* say " } ) /* nested */ */ 1 }</p>"#,
            concat!("<p>{ 1 // say \" }", "\n + 2 }</p>"),
            r#"<p>{ "/* } */" }</p>"#,
            r#"<p>{ "// } /*" }</p>"#,
        ] {
            let mut interner = Interner::new();
            let template = parse_template(source, &mut interner).unwrap();
            assert_eq!(template.embedded_exprs().count(), 1, "{source}");
        }

        for source in [
            r#"<div>{(<p>5" tall</p>)}</div>"#,
            r#"<div>{(<p title="x">text</p>)}</div>"#,
            r#"<div>{(<p>{")"}</p>)}</div>"#,
        ] {
            let mut interner = Interner::new();
            let template = parse_template(source, &mut interner).unwrap();
            let expressions: Vec<&Expr> = template.embedded_exprs().collect();
            assert_eq!(expressions.len(), 1, "{source}");
            assert!(matches!(expressions[0], Expr::Html(_)), "{source}");
        }
    }

    #[test]
    fn test_parse_template_handler_with_string_delimiters() {
        use crate::ast::Expr;
        for source in [
            r#"<button onclick={action { let s = "})"; }}>go</button>"#,
            r#"<button onclick="{action { let s = "})"; }}">go</button>"#,
            r#"<button onclick='{action { let s = "})"; }}'>go</button>"#,
        ] {
            let mut interner = Interner::new();
            let template = parse_template(source, &mut interner).unwrap();
            let exprs: Vec<&Expr> = template.embedded_exprs().collect();
            assert_eq!(exprs.len(), 1, "{source}");
            assert!(matches!(exprs[0], Expr::Action(_)), "{source}");
            let formatted = crate::runtime::update::format_expr(&Expr::Html(template), &interner);
            assert!(formatted.contains("onclick="), "{source}: {formatted}");
        }
    }

    #[test]
    fn test_parse_template_unterminated_string_in_interpolation() {
        let mut interner = Interner::new();
        let err = parse_template(r#"<p>{"unterminated</p>"#, &mut interner).unwrap_err();
        assert!(err.contains("unterminated string"), "unexpected: {err}");
    }

    #[test]
    fn test_parse_string_html_literal_with_string_delimiters() {
        for source in [
            r#"service s { pub def h = (<p>{")"}</p>); }"#,
            r#"service s { pub def h = (<p>{"})"}</p>); }"#,
            r#"service s { pub def h = (<button onclick="{action { let s = "})"; }}">go</button>); }"#,
            r#"service s { pub def h = (<p>{"a\"}</p>); }"#,
        ] {
            let mut interner = Interner::new();
            assert!(parse_string(source, &mut interner).is_ok(), "{source}");
        }

        let mut interner = Interner::new();
        assert!(parse_string(
            r#"service s { pub def h = (<p>{"unterminated)</p>); }"#,
            &mut interner
        )
        .is_err());
    }

    /// #39: the html literal lexes and parses through to an Expr::Html node.
    #[test]
    fn test_html_literal_parses() {
        use crate::ast::{Decl, Expr, Stmt};
        let mut interner = Interner::new();
        let input = "service s { pub def h = (<p>hi</p>); }";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok(), "parse failed: {:?}", res);
        let ast = res.unwrap();
        match &ast[0] {
            Stmt::Service { decls, .. } => match &decls[0] {
                Decl::DefDecl { val, .. } => {
                    assert!(
                        matches!(val, Expr::Html(_)),
                        "expected Expr::Html, got {:?}",
                        val
                    );
                }
                other => panic!("expected DefDecl, got {:?}", other),
            },
            other => panic!("expected Service, got {:?}", other),
        }
    }

    /// #39: the full pipeline parses an html def with an interpolation; the
    /// template exposes the parsed embedded expression through its interface.
    #[test]
    fn test_html_literal_full_parse() {
        use crate::ast::{Decl, Expr, Stmt};
        let mut interner = Interner::new();
        let input = "service webClient { pub def html = (<p>The count is {count}.</p>); }";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok(), "parse failed: {:?}", res);
        let ast = res.unwrap();
        let template = match &ast[0] {
            Stmt::Service { decls, .. } => match &decls[0] {
                Decl::DefDecl {
                    val: Expr::Html(template),
                    ..
                } => template,
                other => panic!("expected DefDecl with Expr::Html, got {:?}", other),
            },
            other => panic!("expected Service, got {:?}", other),
        };
        let exprs: Vec<&Expr> = template.embedded_exprs().collect();
        assert_eq!(exprs.len(), 1, "expected one embedded expression");
        assert!(
            matches!(exprs[0], Expr::Variable { .. }),
            "expected Variable, got {:?}",
            exprs[0]
        );
    }

    /// Verify that an `atomic` block containing valid `update` statements
    /// parses successfully into `Stmt::Atomic`
    #[test]
    fn test_parse_atomic_block() {
        use crate::ast::Stmt;
        let mut interner = Interner::new();
        let input = "atomic { update S1 { var x = 5; } update S2 { var y = 10; } }";
        let res = parse_string(input, &mut interner);
        assert!(res.is_ok(), "Failed to parse atomic block: {:?}", res);
        let ast = res.expect("parse string failed");
        assert_eq!(ast.len(), 1);
        match &ast[0] {
            Stmt::Atomic { updates } => {
                assert_eq!(updates.len(), 2);
                match &updates[0] {
                    Stmt::Update { service_name, .. } => {
                        assert_eq!(interner.get(*service_name), "S1");
                    }
                    other => panic!("expected Stmt::Update, got {:?}", other),
                }
                match &updates[1] {
                    Stmt::Update { service_name, .. } => {
                        assert_eq!(interner.get(*service_name), "S2");
                    }
                    other => panic!("expected Stmt::Update, got {:?}", other),
                }
            }
            other => panic!("expected Stmt::Atomic, got {:?}", other),
        }
    }

    /// Verify that an `atomic` block containing invalid nested statements
    /// is syntactically rejected at parse time
    #[test]
    fn test_parse_atomic_block_negative() {
        let mut interner = Interner::new();
        let input = "atomic { watch x; }";
        let res = parse_string(input, &mut interner);
        assert!(
            res.is_err(),
            "Expected syntax error for invalid atomic content"
        );
    }
}
