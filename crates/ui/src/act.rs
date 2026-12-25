//! The Datastar expressions that sit in `data-on:*`, `data-effect` and `data-attr:*`.
//! Every value goes into the script as a quoted literal (`sse::js_string`) and maud
//! escapes the whole expression as an attribute, so data can never become code. Signal
//! names, verbs and fixed expressions are `&'static str` for the same reason.

use std::fmt::{self, Write as _};

use maud::Render;

use crate::sse::js_string;

/// An expression, built left to right. Put it in an attribute: `"data-on:click"=(js)`.
#[derive(Clone)]
pub struct Js(String);

impl Js {
	/// The next statement.
	fn push(mut self, statement: fmt::Arguments<'_>) -> Self {
		if !self.0.is_empty() {
			self.0.push_str("; ");
		}
		let _ = self.0.write_fmt(statement);
		self
	}

	/// `$signal = 'value'`.
	#[must_use]
	pub fn set(self, signal: &'static str, value: &str) -> Self {
		self.push(format_args!("${signal} = {}", js_string(value)))
	}

	/// `$signal = <expression>`.
	#[must_use]
	pub fn set_to(self, signal: &'static str, value: &Self) -> Self {
		self.push(format_args!("${signal} = {}", value.0))
	}

	/// What runs after this.
	#[must_use]
	pub fn then(self, next: &Self) -> Self {
		self.push(format_args!("{}", next.0))
	}

	/// Opens the dialog `id`, last. The fallback for browsers without invoker commands:
	/// where `command="show-modal"` already opened it, this does nothing.
	#[must_use]
	pub fn open(self, id: &str) -> Self {
		self.push(format_args!(
			"el.commandForElement || document.getElementById({}).showModal()",
			js_string(id)
		))
	}

	/// Puts the cursor in the element `id`.
	#[must_use]
	pub fn focus(self, id: &str) -> Self {
		self.push(format_args!(
			"document.getElementById({}).focus()",
			js_string(id)
		))
	}

	/// Asks the browser's yes or no first.
	#[must_use]
	pub fn confirmed(self, question: &str) -> Self {
		Self(format!("if (confirm({})) {}", js_string(question), self.0))
	}
}

impl fmt::Display for Js {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl Render for Js {
	fn render_to(&self, out: &mut String) {
		self.0.render_to(out);
	}
}

/// Nothing yet: the start of a chain.
fn new() -> Js {
	Js(String::new())
}

/// `$signal = 'value'`, to go on with `.set`, `.then` or `.open`.
#[must_use]
pub fn set(signal: &'static str, value: &str) -> Js {
	new().set(signal, value)
}

/// `$signal = <expression>`, like [`set`].
#[must_use]
pub fn set_to(signal: &'static str, value: &Js) -> Js {
	new().set_to(signal, value)
}

/// A fixed expression written in the source.
#[must_use]
pub fn fixed(js: &'static str) -> Js {
	Js(js.to_owned())
}

/// `@get` of `url`.
#[must_use]
pub fn get(url: &str) -> Js {
	Js(format!("@get({})", js_string(url)))
}

/// `@post` to `url`.
#[must_use]
pub fn post(url: &str) -> Js {
	Js(format!("@post({})", js_string(url)))
}

/// A form's `data-on:submit`: posts to `url` instead of submitting.
#[must_use]
pub fn submit(url: &str) -> Js {
	on_submit(&post(url))
}

/// `action` as a form's `data-on:submit`.
#[must_use]
pub fn on_submit(action: &Js) -> Js {
	Js(format!("evt.preventDefault(); {action}"))
}

/// `@post` to `base/<$id>/verb`: the row that `$id` names.
#[must_use]
pub fn post_row(base: &str, id: &'static str, verb: &'static str) -> Js {
	Js(format!(
		"@post({} + ${id} + '/{verb}')",
		js_string(&format!("{base}/"))
	))
}

/// `@post` to `<$base>/path`, for dialogs shared by several resources.
#[must_use]
pub fn post_at(base: &'static str, path: &'static str) -> Js {
	Js(format!("@post(${base} + '/{path}')"))
}

/// [`post_row`] below `<$base>`.
#[must_use]
pub fn post_row_at(base: &'static str, id: &'static str, verb: &'static str) -> Js {
	Js(format!("@post(${base} + '/' + ${id} + '/{verb}')"))
}

/// `$signal`'s entry in `json`, an object written by the server.
#[must_use]
pub fn lookup(json: &str, signal: &'static str) -> Js {
	Js(format!("JSON.parse({})[${signal}]", js_string(json)))
}

/// True until `$signal` holds exactly `value`: a button that stays off until a name is typed.
#[must_use]
pub fn differs(signal: &'static str, value: &str) -> Js {
	Js(format!("${signal} !== {}", js_string(value)))
}

/// Either `$signal`, or `other`.
#[must_use]
pub fn busy_or(signal: &str, other: &Js) -> Js {
	Js(format!("${signal} || {other}"))
}

/// A `data-effect` that closes the dialog around it when the server sets `$signal` to `id`.
#[must_use]
pub fn close_when(signal: &'static str, id: &str) -> Js {
	Js(format!(
		"if (${signal} === {}) {{ el.closest('dialog').close(); ${signal} = '' }}",
		js_string(id)
	))
}

#[cfg(test)]
mod tests {
	use super::*;
	use maud::html;

	const NASTY: &str = "a'b\"c\\d\ne</script>";
	/// `NASTY` as a script literal.
	const QUOTED: &str = r"'a\u0027b\u0022c\u005cd\u000ae\u003c/script\u003e'";

	#[test]
	fn every_value_stays_inside_its_literal() {
		for (js, expected) in [
			(post(NASTY), format!("@post({QUOTED})")),
			(get(NASTY), format!("@get({QUOTED})")),
			(
				submit(NASTY),
				format!("evt.preventDefault(); @post({QUOTED})"),
			),
			(set("x", NASTY), format!("$x = {QUOTED}")),
			(
				set("x", "1").set("y", NASTY),
				format!("$x = '1'; $y = {QUOTED}"),
			),
			(
				set("x", "").open(NASTY),
				format!(
					"$x = ''; el.commandForElement || document.getElementById({QUOTED}).showModal()"
				),
			),
			(
				set("x", "").focus(NASTY),
				format!("$x = ''; document.getElementById({QUOTED}).focus()"),
			),
			(
				post("/a").confirmed(NASTY),
				format!("if (confirm({QUOTED})) @post('/a')"),
			),
			(differs("x", NASTY), format!("$x !== {QUOTED}")),
			(lookup(NASTY, "k"), format!("JSON.parse({QUOTED})[$k]")),
			(
				close_when("c", NASTY),
				format!("if ($c === {QUOTED}) {{ el.closest('dialog').close(); $c = '' }}"),
			),
			(
				post_row(NASTY, "id", "delete"),
				format!("@post({}/' + $id + '/delete')", &QUOTED[..QUOTED.len() - 1]),
			),
		] {
			assert_eq!(js.to_string(), expected);
		}
	}

	#[test]
	fn an_attribute_is_escaped_once_more() {
		let html = html! { a "data-on:click"=(post("/x?a=1&b=2")) {} }.into_string();
		assert_eq!(html, r#"<a data-on:click="@post('/x?a=1&amp;b=2')"></a>"#);
	}
}
