// L1 Compiler
//! Lexer
// Author: Miles Conn <mconn@andrew.cmu.edu>

// Update this file to lex the necessary keywords and other tokens
// in order to make the grammar forward compatible with C0.
// Note this project relies on logos 0.12.1 see docs [here]
// (https://docs.rs/logos/0.12.1/logos/index.html)

#![allow(clippy::upper_case_acronyms)]
use enum_as_inner::EnumAsInner;
use logos::{Lexer, Logos, Skip};
use std::fmt;
use strum_macros::AsRefStr;

fn from_num<'b>(lex: &mut Lexer<'b, Token<'b>>) -> Result<i32, String> {
    let slice = lex.slice();

    let out: i64 = match slice.parse() {
        Ok(val) => val,
        Err(e) => return Err(format!("Parsing failed with Error {:?}", e)),
    };
    if out > i32::MAX as i64 {
        // All numbers are positive because - is lexed separately
        return Err(format!("Number {} is out of bounds", out));
    }

    Ok(out as i32) // returning i32 since numbers are defined as i32
}

fn skip_multi_line_comments<'b>(lex: &mut Lexer<'b, Token<'b>>) -> Skip {
    use logos::internal::LexerInternal;
    let mut balanced_comments: isize = 1;
    if lex.slice() == "/*" {
        loop {
            // Read the current value
            let x: Option<u8> = lex.read();
            match x {
                // Some(0) => panic!("Reached end of file or not?"),
                Some(b'*') => {
                    lex.bump_unchecked(1);
                    if let Some(b'/') = lex.read() {
                        lex.bump_unchecked(1);
                        balanced_comments -= 1;
                        if balanced_comments == 0 {
                            // No more comments
                            break;
                        }
                    }
                }
                Some(b'/') => {
                    lex.bump(1);
                    if let Some(b'*') = lex.read() {
                        lex.bump_unchecked(1);
                        // We just started a new comment
                        balanced_comments += 1;
                    }
                }
                None => break,
                _ => {
                    lex.bump_unchecked(1);
                }
            }
        }
    }
    Skip
}

pub(super) enum InterpolationScan {
    Closed(usize),
    ClosingParen(usize),
    UnterminatedString,
    Unterminated,
    InvalidToken,
}

// Find the closing brace by tokenizing the expression. This keeps strings,
// comments, and nested HTML literals out of the brace count.
pub(super) fn find_interpolation_end(src: &str) -> InterpolationScan {
    let mut lexer = Token::lexer(src);
    let mut depth = 1usize;
    let mut paren_depth = 0usize;
    let mut unterminated_string = false;
    while let Some(token) = lexer.next() {
        let end = lexer.span().end;
        match token {
            Token::LBrace => depth += 1,
            Token::RBrace => {
                if depth == 1 {
                    return if unterminated_string {
                        InterpolationScan::UnterminatedString
                    } else {
                        InterpolationScan::Closed(end)
                    };
                }
                depth -= 1;
            }
            Token::LParen => paren_depth += 1,
            Token::RParen if paren_depth > 0 => paren_depth -= 1,
            Token::RParen => {
                return if unterminated_string {
                    InterpolationScan::UnterminatedString
                } else {
                    InterpolationScan::ClosingParen(end)
                };
            }
            Token::Error if lexer.slice().starts_with('"') => unterminated_string = true,
            Token::Error if unterminated_string => {}
            Token::Error => return InterpolationScan::InvalidToken,
            _ => {}
        }
    }
    if unterminated_string {
        InterpolationScan::UnterminatedString
    } else {
        InterpolationScan::Unterminated
    }
}

// #39: Lex an html literal of the form `( <...> )`. The opening `(` and the
// following `<` have already been consumed by the token regex. Starting with
// paren depth 1 (for that `(`), scan markup until the matching `)`. Each
// interpolation is tokenized separately so comments, strings, and nested HTML
// literals cannot affect the outer delimiter.
fn lex_html_literal<'b>(lex: &mut Lexer<'b, Token<'b>>) -> Option<&'b str> {
    let rem = lex.remainder();
    let mut depth: isize = 1;
    let bytes = rem.as_bytes();
    let mut consumed = 0;
    while consumed < bytes.len() {
        match bytes[consumed] {
            b'{' => match find_interpolation_end(&rem[consumed + 1..]) {
                InterpolationScan::Closed(end) => consumed += end + 1,
                InterpolationScan::ClosingParen(end) => {
                    depth -= 1;
                    let close_end = consumed + end + 1;
                    if depth == 0 {
                        lex.bump(close_end);
                        let full = lex.slice();
                        return Some(&full[1..full.len() - 1]);
                    }
                    consumed = close_end;
                }
                _ => return None,
            },
            b'(' => {
                depth += 1;
                consumed += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    // Extend the token through the closing `)` (a byte count;
                    // `)` is ASCII so this lands on a char boundary).
                    lex.bump(consumed + 1);
                    // The token slice is now `( ... )`; the body is the slice
                    // with the outer parens stripped.
                    let full = lex.slice();
                    return Some(&full[1..full.len() - 1]);
                }
                consumed += 1;
            }
            _ => consumed += 1,
        }
    }
    None // unterminated html literal
}

impl<'a> fmt::Display for Token<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#?}", self)
    }
}

#[allow(non_camel_case_types)]
#[derive(Clone, Logos, Debug, PartialEq, AsRefStr, EnumAsInner)]
#[logos(subpattern identifier = r"[A-Za-z_][A-Za-z0-9_]*")]
pub enum Token<'a> {
    #[regex(r#""[^"]*""#, |lex| lex.slice().trim_matches('"'))] // regex for string within ""
    StrLit(&'a str),
    // #39: html literal triggered by `(` + optional whitespace + `<`. Longer
    // than the bare `(` token, so logos prefers it only when a literal begins.
    #[regex(r"\(\s*<", lex_html_literal)]
    HtmlLit(&'a str),
    #[regex(r"(?&identifier)")]
    Ident(&'a str),

    #[regex(r"0|[1-9][0-9]*", from_num)]
    Number(i32),

    #[token("true")]
    TRUE,
    #[token("false")]
    FALSE,

    //Operators
    #[token("-")]
    Minus,
    #[token("+")]
    Plus,
    #[token("*")]
    Asterisk,
    #[token("/")]
    Div,
    #[token("=")]
    Assgn,
    #[token("=>")]
    Fn_Assgn,
    #[token("->")]
    Arrow,
    #[token("==")]
    EQ_EQ,
    #[token("<")]
    LT,
    #[token(">")]
    GT,
    #[token("&&")]
    AND_AND,
    #[token("||")]
    OR_OR,
    #[token("!")]
    NOT_NOT,

    //Punctuation
    #[token("(")]
    LParen,
    #[token(")")]
    RParen,
    #[token("{")]
    LBrace,
    #[token("}")]
    RBrace,
    #[token("[")]
    LSquare,
    #[token("]")]
    RSquare,
    #[token(";")]
    Semicolon,
    #[token(",")]
    Comma,
    #[token(":")]
    Colon,
    #[token(".")]
    Dot,

    // Reserved Keywords
    #[token("atomic")]
    ATOMIC_KW,
    #[token("update")]
    UPDATE_KW,
    #[token("service")]
    SERVICE,
    #[token("@test")]
    TEST_KW,
    /// `@name` in front of `do`: the service a statement runs at. The exact
    /// text `@test` stays the keyword above
    #[regex(r"@(?&identifier)", |lex| &lex.slice()[1..])]
    AtIdent(&'a str),
    #[token("do")]
    DO_KW,
    #[token("assert")]
    ASSERT_KW,
    #[token("import")]
    IMPORT_KW,
    #[token("var")]
    VAR_KW,
    #[token("pub")]
    PUB_KW,
    #[token("def")]
    DEF_KW,
    #[token("table")]
    TABLE_KW,
    #[token("insert")]
    INSERT_KW,
    #[token("where")]
    WHERE_KW,
    #[token("into")]
    INTO_KW,
    #[token("fold")]
    FOLD_KW,
    #[token("map")]
    MAP_KW,
    #[token("action")]
    ACTION_KW,
    #[token("fn")]
    FN_KW,
    #[token("then")]
    THEN_KW,
    #[token("if")]
    IF_KW,
    #[token("else")]
    ELSE_KW,
    #[token("string")]
    STRING_KW,
    #[token("bool")]
    BOOL_KW,
    #[token("let")]
    LET_KW,
    #[token("int")]
    INT_KW,
    #[token("unit")]
    UNIT_KW,
    #[token("watch")]
    WATCH_KW,
    #[token("list")]
    LIST_KW,
    #[token("for")]
    FOR_KW,
    #[token("in")]
    IN_KW,
    #[token("..")]
    DotDot,

    // Whitespace and single-line comments, in one regex: Clippy reports two
    // attributes with the same `logos::skip` callback as duplicates.
    #[regex(r#"\s*|//[^\n]*"#, logos::skip)]
    // Nested block comments need a callback to track their depth.
    #[token("/*", skip_multi_line_comments)] // Match start of multiline
    Comment,

    #[error]
    #[regex(r#"[^\x00-\x7F]"#)] // Error on non ascii characters
    Error,
}

#[cfg(test)]
mod html_lex_tests {
    use super::*;
    use logos::Logos;

    // #39: collect the tokens (and captured slices) for a source string.
    fn lex_all(src: &str) -> Vec<Token<'_>> {
        Token::lexer(src).collect::<Vec<_>>()
    }

    #[test]
    fn test_html_literal_basic() {
        let toks = lex_all("(<p>hello</p>)");
        assert_eq!(
            toks.len(),
            1,
            "expected a single HtmlLit token, got {:?}",
            toks
        );
        match &toks[0] {
            Token::HtmlLit(inner) => assert_eq!(*inner, "<p>hello</p>"),
            other => panic!("expected HtmlLit, got {:?}", other),
        }
    }

    #[test]
    fn test_html_literal_with_interpolation() {
        let toks = lex_all("(<p>The count is {count}.</p>)");
        assert_eq!(
            toks.len(),
            1,
            "expected a single HtmlLit token, got {:?}",
            toks
        );
        match &toks[0] {
            Token::HtmlLit(inner) => assert_eq!(*inner, "<p>The count is {count}.</p>"),
            other => panic!("expected HtmlLit, got {:?}", other),
        }
    }

    #[test]
    fn test_html_literal_ignores_balanced_parens_in_interpolation() {
        let toks = lex_all("(<p>{f(x)}</p>)");
        assert_eq!(
            toks.len(),
            1,
            "balanced parens inside must not end the literal: {:?}",
            toks
        );
        match &toks[0] {
            Token::HtmlLit(inner) => assert_eq!(*inner, "<p>{f(x)}</p>"),
            other => panic!("expected HtmlLit, got {:?}", other),
        }
    }

    #[test]
    fn test_html_literal_with_leading_whitespace() {
        // `(` then whitespace then `<` still triggers the literal.
        let toks = lex_all("(  <p>x</p>)");
        assert_eq!(
            toks.len(),
            1,
            "expected a single HtmlLit token, got {:?}",
            toks
        );
        match &toks[0] {
            Token::HtmlLit(inner) => assert_eq!(*inner, "  <p>x</p>"),
            other => panic!("expected HtmlLit, got {:?}", other),
        }
    }

    #[test]
    fn test_plain_paren_is_not_html() {
        // `(` not followed by `<` must remain an ordinary LParen, not html.
        let toks = lex_all("(1 + 2)");
        assert!(
            matches!(toks.first(), Some(Token::LParen)),
            "plain paren must lex as LParen, got {:?}",
            toks
        );
        assert!(
            !toks.iter().any(|t| matches!(t, Token::HtmlLit(_))),
            "no HtmlLit expected in a plain parenthesized expression: {:?}",
            toks
        );
    }

    // Whitespace and `//` comments share one skip regex; check both are still
    // skipped and that a lone `/` is still division.
    #[test]
    fn test_whitespace_and_line_comments_skipped() {
        assert_eq!(
            lex_all("a / b // note\n\t c // trailing"),
            vec![
                Token::Ident("a"),
                Token::Div,
                Token::Ident("b"),
                Token::Ident("c"),
            ]
        );
    }

    #[test]
    fn test_html_literal_ignores_delimiters_in_interpolation_strings() {
        for src in [
            r#"(<p>{")"}</p>)"#,
            r#"(<p>{"("}</p>)"#,
            r#"(<p>{"}"}</p>)"#,
            r#"(<p>{"{"}</p>)"#,
            r#"(<p>{"})"}</p>)"#,
            r#"(<p>{")"} {"("}</p>)"#,
            r#"(<button onclick={action { let s = "})"; }}>go</button>)"#,
            r#"(<button onclick="{action { let s = "})"; }}">go</button>)"#,
            r#"(<button onclick='{action { let s = "})"; }}'>go</button>)"#,
        ] {
            assert_eq!(
                lex_all(src),
                vec![Token::HtmlLit(&src[1..src.len() - 1])],
                "{src}"
            );
        }
    }

    #[test]
    fn test_html_literal_matches_strlit_backslash_and_markup_quotes() {
        // Token::StrLit is `"[^"]*"` (no backslash escapes), so `\` before `"`
        // is literal and the quote still closes the string.
        let trailing_bs = r#"(<p>{"a\"}</p>)"#;
        assert_eq!(
            lex_all(trailing_bs),
            vec![Token::HtmlLit(&trailing_bs[1..trailing_bs.len() - 1])]
        );

        let closed_before_paren = r#"(<p>{"a\")</p>)"#;
        let toks = lex_all(closed_before_paren);
        assert_eq!(toks.first(), Some(&Token::HtmlLit(r#"<p>{"a\""#)));

        let markup_quote = r#"(<p>5" tall</p>)"#;
        assert_eq!(
            lex_all(markup_quote),
            vec![Token::HtmlLit(&markup_quote[1..markup_quote.len() - 1])]
        );
    }

    #[test]
    fn test_html_literal_unterminated_string_in_interpolation() {
        let toks = lex_all(r#"(<p>{"unterminated)</p>)"#);
        assert!(
            !toks.iter().any(|t| matches!(t, Token::HtmlLit(_))),
            "unterminated string must not yield HtmlLit: {:?}",
            toks
        );
    }

    #[test]
    fn test_html_literal_interpolation_comments_and_nested_html() {
        for src in [
            r#"(<p>{ /* say " } ) /* nested */ */ 1 }</p>)"#,
            concat!("(<p>{ 1 // say \" }", "\n + 2 }</p>)"),
            r#"(<p>{ "/* } */" }</p>)"#,
            r#"(<p>{ "// } /*" }</p>)"#,
            r#"(<div>{(<p>5" tall</p>)}</div>)"#,
            r#"(<div>{(<p title="x">text</p>)}</div>)"#,
            r#"(<div>{(<p>{")"}</p>)}</div>)"#,
        ] {
            assert_eq!(
                lex_all(src),
                vec![Token::HtmlLit(&src[1..src.len() - 1])],
                "{src}"
            );
        }
    }
}
