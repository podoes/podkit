//! Dialog: the native `<dialog>`, opened as a modal by an invoker button
//! (`command="show-modal" commandfor=<id>`). The browser makes the page inert, traps and
//! returns focus, closes on Esc and styles `::backdrop`; there is no focus-trap code here
//! and no `role="dialog"` or `aria-modal` (a native modal already has both).
//!
//! Browsers without invoker commands get the same open through a Datastar fallback on the
//! button (`data-on:click`) and through `page.js`; both do nothing where the command already
//! worked.
//!
//! Every dialog uses `closedby="any"`: Esc and a click outside both close it (`page.js` does
//! the click outside where the attribute is unsupported, by sending the same `cancel` event
//! Esc does). That includes a dialog with a form. When something typed in it has not been
//! submitted, `guard.js` (loaded by `dialog` itself) holds the close back and asks "Discard
//! changes?" (`discard_confirm`), so a stray click cannot lose input; the dialog's own Close
//! and Cancel buttons are deliberate and close at once.
//!
//! Put `autofocus` on the safe action (Cancel, Keep) of a destructive confirmation, or on
//! the first field of a form. Close with `dialog_cancel` (a `<form method="dialog">`) or
//! any `<form method="dialog">` button.

use maud::{Markup, PreEscaped, Render, html};

use super::button::{BUTTON_DANGER, Size, Variant, button_class};
use super::field::signal_error;
use super::icon::icon;
use crate::act::{self, Js};
use crate::assets::guard_script;
use crate::sse::js_string;

/// The button that opens the dialog `id`. `class` is a button class list.
pub fn dialog_open_button(id: &str, class: &str, label: &Markup) -> Markup {
	let fallback = format!(
		"el.commandForElement || document.getElementById({}).showModal()",
		js_string(id)
	);
	html! {
		button type="button" class=(class) command="show-modal" commandfor=(id) aria-haspopup="dialog" "data-on:click"=(fallback) {
			(label)
		}
	}
}

/// A button that closes the dialog around it without submitting anything.
pub fn dialog_cancel(class: &str, label: &Markup) -> Markup {
	html! {
		form method="dialog" {
			button class=(class) { (label) }
		}
	}
}

/// A modal dialog named by `title`. `body` is the content, `footer` the actions (usually
/// a `dialog_cancel` and one confirming button).
pub fn dialog(
	id: &str,
	title: &str,
	description: Option<&str>,
	body: &Markup,
	footer: &Markup,
) -> Markup {
	let title_id = format!("{id}-title");
	let description_id = format!("{id}-description");
	html! {
		dialog id=(id) class="ui-dialog" closedby="any" aria-labelledby=(title_id)
			aria-describedby=[description.map(|_| description_id.as_str())] {
			div class="ui-dialog-head" {
				div {
					h2 id=(title_id) class="ui-dialog-title" { (title) }
					@if let Some(description) = description {
						p id=(description_id) class="ui-dialog-desc" { (description) }
					}
				}
				form method="dialog" {
					button class="ui-icon-btn" aria-label="Close" { (icon("x")) }
				}
			}
			div class="ui-dialog-body" { (body) }
			@if !footer.0.is_empty() {
				div class="ui-dialog-foot" { (footer) }
			}
		}
		(guard_script())
	}
}

/// The "Discard changes?" question `guard.js` asks before a dialog with unsaved input is
/// closed by Esc or a click outside, or before the page is left with unsaved changes. One
/// per page, in the shell; it answers through its `returnValue` (`keep` or `discard`).
pub fn discard_confirm() -> Markup {
	html! {
		dialog id="discard-confirm" class="ui-dialog" closedby="any"
			aria-labelledby="discard-confirm-title" aria-describedby="discard-confirm-description" {
			div class="ui-dialog-head" {
				div {
					h2 id="discard-confirm-title" class="ui-dialog-title" { "Discard changes?" }
					p id="discard-confirm-description" class="ui-dialog-desc" { "What you changed has not been saved." }
				}
			}
			div class="ui-dialog-foot" {
				form method="dialog" { button value="keep" class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep editing" } }
				form method="dialog" { button value="discard" class=(button_class(Variant::Destructive, Size::Md)) { "Discard" } }
			}
		}
	}
}

/// A hidden element that closes the dialog `id` around it when the server sets `$signal` to
/// that id, so an action can close the form it came from.
#[must_use]
pub fn closer(signal: &'static str, id: &str) -> Markup {
	html! { span hidden "data-effect"=(act::close_when(signal, id)) {} }
}

/// The question before something is destroyed: a dialog with the safe answer (focused) and
/// the button that does it. Render it with `(Confirm::new(..))`.
///
/// `verb` names what the button does ("Delete registry") and `action` is its click. While
/// the request runs, `$_deleting` (or [`Confirm::busy`]) is true and the button is off.
pub struct Confirm<'a> {
	id: &'a str,
	title: &'a str,
	verb: &'a str,
	action: Js,
	description: Option<&'a str>,
	body: Markup,
	stacked: bool,
	closes_on: Option<&'static str>,
	error: Option<&'static str>,
	keep: &'a str,
	focus_keep: bool,
	on_keep: Option<Js>,
	quiet: bool,
	busy: &'static str,
	blocked: Option<Js>,
	busy_label: Option<&'a str>,
}

impl<'a> Confirm<'a> {
	#[must_use]
	pub fn new(id: &'a str, title: &'a str, verb: &'a str, action: Js) -> Self {
		Self {
			id,
			title,
			verb,
			action,
			description: None,
			body: html! {},
			stacked: false,
			closes_on: None,
			error: None,
			keep: "Keep it",
			focus_keep: true,
			on_keep: None,
			quiet: false,
			busy: "_deleting",
			blocked: None,
			busy_label: None,
		}
	}

	/// The sentence under the title.
	#[must_use]
	pub fn description(mut self, description: &'a str) -> Self {
		self.description = Some(description);
		self
	}

	#[must_use]
	pub fn body(mut self, body: Markup) -> Self {
		self.body = body;
		self
	}

	/// Spaces the parts of the body (and the error line) one under the other.
	#[must_use]
	pub fn stacked(mut self) -> Self {
		self.stacked = true;
		self
	}

	/// Closes the dialog when the server sets `$signal` to its id.
	#[must_use]
	pub fn closes_on(mut self, signal: &'static str) -> Self {
		self.closes_on = Some(signal);
		self
	}

	/// Shows `$signal` under the body: where the action's refusal lands.
	#[must_use]
	pub fn error(mut self, signal: &'static str) -> Self {
		self.error = Some(signal);
		self
	}

	/// The label of the safe answer; "Keep it" unless said.
	#[must_use]
	pub fn keep(mut self, label: &'a str) -> Self {
		self.keep = label;
		self
	}

	/// Leaves the safe answer unfocused.
	#[must_use]
	pub fn no_autofocus(mut self) -> Self {
		self.focus_keep = false;
		self
	}

	/// What the safe answer also does, such as forgetting what was typed.
	#[must_use]
	pub fn on_keep(mut self, js: Js) -> Self {
		self.on_keep = Some(js);
		self
	}

	/// A bordered button in the error color instead of the solid one.
	#[must_use]
	pub fn quiet(mut self) -> Self {
		self.quiet = true;
		self
	}

	/// The signal that is true while the request runs.
	#[must_use]
	pub fn busy(mut self, signal: &'static str) -> Self {
		self.busy = signal;
		self
	}

	/// The button starts off and stays off while `condition` holds, e.g. until a name is
	/// typed. The service has to check the same thing.
	#[must_use]
	pub fn disabled_when(mut self, condition: Js) -> Self {
		self.blocked = Some(condition);
		self
	}

	/// What the button says while the request runs.
	#[must_use]
	pub fn busy_label(mut self, label: &'a str) -> Self {
		self.busy_label = Some(label);
		self
	}

	/// Written by hand: the indicator's signal is part of the attribute's name.
	fn confirm_button(&self) -> Markup {
		let mut out = String::from("<button type=\"button\" class=\"");
		if self.quiet {
			BUTTON_DANGER.render_to(&mut out);
		} else {
			button_class(Variant::Destructive, Size::Md).render_to(&mut out);
		}
		out.push_str("\" data-on:click=\"");
		self.action.render_to(&mut out);
		out.push_str("\" data-indicator:");
		out.push_str(self.busy);
		out.push_str(" data-attr:disabled=\"");
		if let Some(condition) = &self.blocked {
			act::busy_or(self.busy, condition).render_to(&mut out);
		} else {
			out.push('$');
			out.push_str(self.busy);
		}
		out.push('"');
		if self.blocked.is_some() {
			out.push_str(" disabled");
		}
		if let Some(label) = self.busy_label {
			out.push_str(" data-busy-label=\"");
			label.render_to(&mut out);
			out.push('"');
		}
		out.push('>');
		self.verb.render_to(&mut out);
		out.push_str("</button>");
		PreEscaped(out)
	}
}

impl Render for Confirm<'_> {
	fn render(&self) -> Markup {
		let content = html! {
			(self.body)
			@if let Some(signal) = self.error { (signal_error(signal)) }
		};
		let body = html! {
			@if let Some(signal) = self.closes_on { (closer(signal, self.id)) }
			@if self.stacked {
				div class="flex flex-col gap-3" { (content) }
			} @else {
				(content)
			}
		};
		let footer = html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus[self.focus_keep]
					"data-on:click"=[self.on_keep.as_ref()] { (self.keep) }
			}
			(self.confirm_button())
		};
		dialog(self.id, self.title, self.description, &body, &footer)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample() -> String {
		dialog(
			"del",
			"Delete \"api\"?",
			Some("This cannot be undone."),
			&html! { "Type the name." },
			&html! { (dialog_cancel("b", &html! { "Cancel" })) },
		)
		.into_string()
	}

	#[test]
	fn a_dialog_is_named_and_described_without_redundant_roles() {
		let html = sample();
		assert!(html.starts_with("<dialog id=\"del\""), "{html}");
		assert!(html.contains("aria-labelledby=\"del-title\""), "{html}");
		assert!(
			html.contains("aria-describedby=\"del-description\""),
			"{html}"
		);
		assert!(html.contains("<h2 id=\"del-title\""), "{html}");
		assert!(!html.contains("role=\"dialog\""), "{html}");
		assert!(!html.contains("aria-modal"), "{html}");
	}

	#[test]
	fn every_dialog_closes_on_a_click_outside() {
		assert!(sample().contains("closedby=\"any\""));
		assert!(!sample().contains("closerequest"));
		assert!(discard_confirm().into_string().contains("closedby=\"any\""));
	}

	#[test]
	fn no_dialog_in_the_ui_opts_out_of_light_dismiss() {
		// A `<dialog>` written by hand in a page must say `closedby="any"` too.
		fn walk(dir: &std::path::Path, bad: &mut Vec<String>) {
			for entry in std::fs::read_dir(dir).unwrap() {
				let path = entry.unwrap().path();
				if path.is_dir() {
					walk(&path, bad);
				} else if path.extension().is_some_and(|e| e == "rs") {
					let src = std::fs::read_to_string(&path).unwrap();
					for needle in [
						"closedby=\"closerequest\"",
						"closedby=\"none\"",
						"closedby=(\"",
						"Dismiss::",
					] {
						// This test names them; every other file must not.
						if !path.ends_with("dialog.rs") && src.contains(needle) {
							bad.push(format!("{}: {needle}", path.display()));
						}
					}
				}
			}
		}
		let mut bad = Vec::new();
		walk(
			&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
			&mut bad,
		);
		assert!(bad.is_empty(), "{bad:?}");
	}

	#[test]
	fn a_dialog_without_a_description_has_no_describedby() {
		let html = dialog("d", "T", None, &html! {}, &html! {}).into_string();
		assert!(!html.contains("aria-describedby"), "{html}");
	}

	#[test]
	fn the_title_is_escaped_and_the_close_button_is_named() {
		let html = dialog("d", "<script>x</script>", None, &html! {}, &html! {}).into_string();
		assert!(!html.contains("<script>"), "{html}");
		assert!(html.contains("aria-label=\"Close\""), "{html}");
		assert!(html.contains("<form method=\"dialog\""), "{html}");
	}

	#[test]
	fn the_discard_question_offers_keep_first_and_discard() {
		let html = discard_confirm().into_string();
		assert!(html.contains("Discard changes?"), "{html}");
		assert!(html.contains("value=\"keep\""), "{html}");
		assert!(html.contains("value=\"discard\""), "{html}");
		// The safe answer holds focus: `autofocus` sits between "keep" and "discard".
		let keep = html.find("value=\"keep\"").unwrap();
		let discard = html.find("value=\"discard\"").unwrap();
		let focus = html.find("autofocus").unwrap();
		assert!(keep < focus && focus < discard, "{html}");
		assert_eq!(html.matches("autofocus").count(), 1, "{html}");
	}

	#[test]
	fn a_confirmation_escapes_what_it_is_given() {
		let html = Confirm::new("d", "T", "<verb>", act::post("/x?a=1&b=\"2"))
			.busy_label("\"><i>")
			.disabled_when(act::differs("confirm", "a\"<b>"))
			.render()
			.into_string();
		assert!(
			html.contains(
				"data-on:click=\"@post('/x?a=1&amp;b=\\u00222')\" data-indicator:_deleting \
				 data-attr:disabled=\"$_deleting || $confirm !== 'a\\u0022\\u003cb\\u003e'\" \
				 disabled data-busy-label=\"&quot;&gt;&lt;i&gt;\">&lt;verb&gt;</button>"
			),
			"{html}"
		);
	}

	#[test]
	fn the_opener_uses_the_invoker_and_a_datastar_fallback_that_escapes_the_id() {
		let html = dialog_open_button("del", "c", &html! { "Delete" }).into_string();
		assert!(html.contains("command=\"show-modal\""), "{html}");
		assert!(html.contains("commandfor=\"del\""), "{html}");
		assert!(html.contains("aria-haspopup=\"dialog\""), "{html}");
		assert!(
			html.contains("el.commandForElement || document.getElementById('del').showModal()"),
			"{html}"
		);
		let nasty = dialog_open_button("');alert(1);//", "c", &html! {}).into_string();
		assert!(!nasty.contains("alert(1);//\")"), "{nasty}");
		assert!(!nasty.contains("getElementById('')"), "{nasty}");
	}
}
