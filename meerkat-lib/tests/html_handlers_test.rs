//! Structured HTML keeps handlers and data attached to their source elements.
use meerkat_lib::runtime::{
    ast::{Stmt, Value},
    html::{EventPayload, HtmlAttribute, HtmlNode},
    parser::{parse_string, parse_template},
    testing::TestNode,
    Interner, Node,
};

#[test]
fn text_and_attribute_values_cannot_create_markup() {
    let mut interner = Interner::new();
    let template = parse_template("<p title={x}>{x}</p>", &mut interner).unwrap();
    let injected = Value::String {
        val: "<input onclick='bad'>&\"".into(),
    };
    let html = template
        .render(&[injected.clone(), injected], &interner)
        .unwrap();
    let [HtmlNode::Element {
        attributes,
        children,
        ..
    }] = html.nodes()
    else {
        panic!("one element")
    };
    assert!(
        matches!(&attributes[0], HtmlAttribute::Text { name, value } if name == "title" && value == "<input onclick='bad'>&\"")
    );
    assert!(matches!(&children[0], HtmlNode::Text(text) if text == "<input onclick='bad'>&\""));
    assert!(!html.as_str().contains("<input"));
    assert!(html.as_str().contains("&quot;"));
}

#[test]
fn each_handler_keeps_its_element_and_payload_contract() {
    let mut interner = Interner::new();
    let template = parse_template("<div><button onclick={a}>a</button><button onclick = {b}>b</button><input type='checkbox' onchange={c}><input oninput={d}/></div>", &mut interner).unwrap();
    let values: Vec<_> = (0..4).map(|val| Value::Int { val }).collect();
    let html = template.render(&values, &interner).unwrap();
    let [HtmlNode::Element { children, .. }] = html.nodes() else {
        panic!("root")
    };
    for (index, expected) in [
        EventPayload::None,
        EventPayload::None,
        EventPayload::Bool,
        EventPayload::String,
    ]
    .into_iter()
    .enumerate()
    {
        let HtmlNode::Element { attributes, .. } = &children[index] else {
            panic!("element")
        };
        assert!(attributes.iter().any(|attr| matches!(attr, HtmlAttribute::Handler { payload, value, .. } if *payload == expected && *value == values[index])));
    }
}

fn check(source: &str) -> Result<(), String> {
    let mut node = Node::new();
    node.unified_ast = parse_string(source, &mut node.interner)?;
    node.static_checks().map_err(|e| e.to_string())
}
#[test]
fn event_payload_types_are_checked_without_evaluating_handlers() {
    for (attribute, parameter) in [
        ("oninput", "string"),
        ("type='checkbox' onchange", "bool"),
        ("onchange", "string"),
    ] {
        let source = format!("service s {{ var x = 0; pub def html = (<input {attribute}={{fn(v: {parameter}) => action {{ x = 1; }}}}/>); }}");
        check(&source).unwrap();
        let wrong = source.replace(&format!("v: {parameter}"), "v: int");
        assert!(check(&wrong).is_err(), "{wrong}");
    }
    assert!(check("service s { pub def html = (<button onclick={3}>bad</button>); }").is_err());
    assert!(check(
        "service s { pub def html = (<div>{(<button onclick={3}>bad</button>)}</div>); }"
    )
    .is_err());
}
#[test]
fn delimiters_in_handler_strings_and_interpolations_do_not_end_the_template() {
    check("service s { var text = \"\"; pub def html = (<button onclick={action { text = \"})\"; }}>go</button>); }").unwrap();
    let mut interner = Interner::new();
    let ast = parse_string(
        "service s { pub def html = (<p>{\"})\"}</p>); }",
        &mut interner,
    )
    .unwrap();
    assert!(matches!(ast[0], Stmt::Service { .. }));
}
#[tokio::test]
async fn a_changed_handler_is_part_of_the_reactive_html_value() {
    let mut node = TestNode::new("service s { var flag = false; var count = 0; pub def handler = if flag then action { count = count + 10; } else action { count = count + 1; }; pub def html = (<button onclick={handler}>go</button>); }").await;
    let [s, html, flag] = node.syms(["s", "html", "flag"]);
    let before = node.stored_value(s, html);
    node.execute_action(
        s,
        &[meerkat_lib::runtime::ast::ActionStmt::Assign {
            name: flag,
            expr: meerkat_lib::runtime::ast::Expr::Literal {
                val: Value::Bool { val: true },
            },
        }],
    )
    .await
    .unwrap();
    let after = node.stored_value(s, html);
    assert_ne!(before, after);
    let (Value::Html(before), Value::Html(after)) = (before, after) else {
        panic!("HTML")
    };
    assert_eq!(before.as_str(), after.as_str(), "only the handler changed");
    assert_ne!(before.handlers(), after.handlers());
}

#[test]
fn malformed_trees_and_ambiguous_event_attributes_are_rejected() {
    for markup in [
        "<div><span></div>",
        "<div>",
        "<input value='a' VALUE='b'>",
        "<button onclick='alert(1)'>bad</button>",
        "<button onclick='prefix {handler}'>bad</button>",
        "<input type={kind} onchange={handler}>",
        "<!-- {value} -->",
    ] {
        assert!(
            parse_template(markup, &mut Interner::new()).is_err(),
            "{markup}"
        );
    }
}

#[test]
fn literal_entities_nested_html_and_boolean_attributes_keep_their_structure() {
    let mut interner = Interner::new();
    let outer = parse_template("<div title='&quot;&amp;'><!--ignored-->{child}<input checked={flag}/>&#65;&#x42;&nbsp;</div>", &mut interner).unwrap();
    let child = parse_template("<b>child</b>", &mut interner)
        .unwrap()
        .render(&[], &interner)
        .unwrap();
    for enabled in [false, true] {
        let html = outer
            .render(
                &[Value::Html(child.clone()), Value::Bool { val: enabled }],
                &interner,
            )
            .unwrap();
        let [HtmlNode::Element {
            attributes,
            children,
            ..
        }] = html.nodes()
        else {
            panic!("root")
        };
        assert!(matches!(&attributes[0], HtmlAttribute::Text { value, .. } if value == "\"&"));
        assert!(matches!(&children[0], HtmlNode::Element { tag, .. } if tag == "b"));
        let HtmlNode::Element { attributes, .. } = &children[1] else {
            panic!("input")
        };
        assert_eq!(attributes.len(), usize::from(enabled));
        assert_eq!(children[2], HtmlNode::Text("AB\u{a0}".into()));
    }
}
