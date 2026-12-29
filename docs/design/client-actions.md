# Design for triggering actions from the client

## Motivation

A Meerkat service renders HTML through its `html` definition. Browser events
invoke actions, whose writes propagate back into the page. HTML values carry
an element tree, with handlers attached to the element that declares them.

This document describes a language extension that lets a service bind an action
to a user interface event, so that clicking a button in the browser runs an
action -- on the client, or on the server that the client is connected to.

## What already exists

Three pieces of the mechanism are already in place.

Actions are first class values.  `Value::ActionClosure` holds the statements of
an action together with a captured environment, so an action can be produced by
an expression and invoked later rather than only at its definition site.

An action closure knows where it belongs.  It carries a `ServiceNetId`, which
records the owning node's address.  The comment on that field notes that this
lets the action be executed even if its service is not imported into the scope
where the closure is later used.  That is exactly the browser's situation: the
page holds a handler for an action whose service lives on the server.

Remote invocation already exists.  `remote_action` accepts a `ServiceNetId`, the
action's statements, and an environment -- the same three things an
`ActionClosure` stores.

Source templates bind these actions to elements; evaluated HTML retains the
bindings beside its text and attributes.

## Syntax

An event attribute in an HTML template takes an interpolated expression that
evaluates to an action:

```meerkat
service counter {
    var n = 0;
    pub def bump = action { n = n + 1; };
    pub def html = (<button onclick={bump}>increment</button>);
}
```

This reuses the existing `{expr}` interpolation form rather than introducing
new syntax.  The difference is only in what the expression evaluates to: an
action value instead of an integer or a string.

The rule is general.  An attribute whose name begins with `on` is an event
attribute, and its interpolated expression must evaluate to an action.  Any
other attribute keeps its current meaning, where the interpolated value is
rendered as text.

Because an action closure carries its own service identity, the action need not
belong to the service that renders the markup:

```meerkat
import s1

service counter_ui {
    pub def z = s1.y * 2;
    pub def html = (<div><p>z = {z}</p><button onclick={s1.inc_x}>+</button></div>);
}
```

## Semantics

Evaluating an event attribute produces an action value rather than text.  The
value is not rendered into the markup; it is attached to the element.

When the corresponding event fires, the runtime invokes the action.  If the
action's `ServiceNetId` names the local node, it runs locally through the
ordinary action path.  If it names another node, it is sent there through
`remote_action`.  The captured environment and service identity supply the
execution context, so no new capture or scoping rules are required.

What the page actually holds for a handler, and therefore what a click sends
back, is left open below; see the section on the browser trust boundary.

Any state the action changes propagates through the existing reactive
machinery.  In the example above, clicking the button increments `x` on the
server, which recomputes `s1.y`, which pushes an update to the subscribed
client, which recomputes `z` and re-renders `html`.  The click is the only new
step; everything after it already works.

## Structured HTML representation

`HtmlTemplate` keeps its embedded expressions for name resolution and effects
analysis, and a parsed tree whose interpolation slots refer to those
expressions. `Html` contains evaluated text nodes and elements with ordinary
attributes or event handlers. The WASM renderer creates DOM nodes and
attaches each listener to its own element. A reactive replacement rebuilds
both markup and handlers; handler values participate in HTML equality even
when the visible text is unchanged. Focus and input/textarea selection, including
direction, are restored at the same element-tree position when that control is
replaced. Text-node changes do not shift this position. The renderer suppresses
change/blur events caused by replacement and the single queued select event
caused by restoring a selection; later user selections still invoke actions.
This is positional restoration, not a keyed DOM diff.

Interpolated strings become text content or attribute values, never markup.
Interpolated `Html` values contribute their already-structured nodes. Display
and `as_str` serialize escaped markup without handlers. String interpolation
now displays the string contents without the quotes used by general value
display. Other values retain their interner-aware formatting.

The initial parser accepts explicitly nested elements, void elements,
self-closing tags, comments, quoted or unquoted attributes, and ordinary text.
It checks matching tags, duplicate attributes, and nesting depth. Literal
`amp`, `lt`, `gt`, `quot`, `apos`, `nbsp`, and numeric character references
are decoded. It does not implement the browser's optional-end-tag repair or
the complete HTML named-entity catalogue. Source markup must state its tree.
Interpolated expressions support line comments and nested block comments.
Script elements are rejected: constructing live script nodes would execute
code that was inert in the previous string renderer. SVG elements use the SVG
namespace, preserve case-sensitive names such as `viewBox`, and switch back
to the HTML namespace inside `foreignObject`.

Boolean-valued interpolations in boolean attributes such as `checked`,
`disabled` and `selected` add or omit that attribute. An input with `onchange`
must have a literal `type` if it specifies one, so its bool/string payload
contract is known during checking. Invalid handler values are reported during
browser rendering rather than silently ignored.

## Handlers and the browser trust boundary

Sending an action to another node currently means sending its statements and
captured environment, and every node that receives them is another Meerkat
process.  Binding a handler into a page changes that: the receiving side is a
browser, and whatever it holds can be inspected and altered before it is sent
back.  If a click returns the statements it was given, a client could return
different ones, and the server would execute them.

This is a variant of a problem the system already has -- a peer supplying its
own return route is tracked in #118 -- but the browser makes it sharper, because
the handler is handed out deliberately rather than merely accepted on arrival.
It is also not answered by the earlier decision that a browser client trusts the
server it loaded its code from: that decision runs in the other direction.

An alternative is for the handler in the page to be an opaque reference rather
than the action itself.  The node that renders the markup keeps the closure and
gives the page an identifier for it; a click sends the identifier back, and the
owning node resolves it to the closure it issued and runs that.  Nothing
executable crosses the boundary, and the page cannot name an action it was never
given.  The cost is that identifiers have to be issued, scoped to a particular
page's session, and eventually discarded.

Resolution: this is a real concern, but its architecture is more global than
this feature -- it is really about mobile code in Meerkat as a whole -- so it is
tracked as a separate issue rather than settled here. For now, actions and
lambdas are passed to and from the client over the wire and executed under the
normal execution semantics, with the tampering question deferred to that issue.

## Extending to other inputs

The general rule extends to inputs that carry a value. A checkbox or a text
field wants to hand the action what the user typed or toggled, so the handler
takes that value as an argument:

```meerkat
pub def html = (<input type="text" oninput={fn(s: string) => set_name(s)} />);
```

Resolution: the expression for an event attribute is either an action, or a
lambda that takes one argument and returns an action. The lambda's argument
receives the value the event supplies, and its type is checked against what the
event provides. A plain action is used where the event carries no value (a
click); a lambda is used where it does (a text input).

The value-carrying events, and the type each supplies, form the initial
supported subset:

| Event | Payload | Handler expression |
| --- | --- | --- |
| `onclick` | none | an action |
| `oninput` | string | a lambda from string to action |
| `onchange` (text) | string | a lambda from string to action |
| `onchange` (checkbox) | bool | a lambda from bool to action |

Any other attribute beginning with `on` is accepted with a no-argument action.
An attribute in the value-carrying subset requires a lambda whose argument type
matches the payload, and the compiler rejects a mismatch. The lambda form uses
Meerkat's existing `fn` expression syntax.

This subsumes the earlier question of how an event value reaches the action: it
arrives as the lambda's argument, needing no change to how actions themselves
are represented.

Radio buttons are a further step.  A group of radio buttons naturally maps to a
choice among named alternatives, which Meerkat cannot currently express.  They
are better revisited once the language has enumerations.

## Resolved questions

Attribute scope: any attribute whose name begins with `on` accepts a
no-argument action. A designated subset of supported event attributes may
additionally accept an action that takes an argument (via the lambda form
above), and the compiler typechecks that the argument has the type the event
supplies. This keeps the common case open-ended while giving the value-carrying
events a checked contract.

Passing an event's value to an action: resolved by the lambda form described
under "Extending to other inputs" above.

In-flight feedback: showing the user something while a remote action is in
flight is out of scope for now; the reactive update arriving later is treated as
sufficient. A future approach might use compound actions -- a non-transactional
action composed of transactional parts, where an early part shows an in-flight
indicator and the rest carries out the command -- but that is left to a separate
issue.

## Reactivity of handler bindings

Actions are often bound in local defs or variables rather than named inline, so
a handler that references one must update inside the rendered HTML when that
definition changes, exactly as any other interpolated value does. The structured
HTML representation should carry handler bindings in a way that preserves this,
so that reactivity extends to the handler an element is bound to, not only to
the text it displays.

## Test case

`meerkat/tests/client_button.mkt` demonstrates the design.  It defines a service
whose `html` renders a value together with a button bound to an action on an
imported service.  It works in the browser client, and `scripts/test_browser.py`
clicks its button in headless Chromium. `client_controls.mkt` adds separate
local and server buttons, text inputs, a textarea, a checkbox, and SVG. The
browser regression checks their distinct actions, reactive rebinding, focus
and caret preservation during typing, selection-event counts, SVG namespaces,
and text/attribute interpolation.
