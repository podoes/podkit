//! Form controls: input, textarea, native select, checkbox, switch, password and copy
//! fields, label, hint and error text.
//!
//! A control that carries Datastar attributes (`data-bind:email`, ...) is written in the
//! page with the class constants:
//!
//! ```ignore
//! label class=(LABEL) { "Email" input class=(INPUT) type="email" "data-bind:email"; }
//! ```
//!
//! The `*_field` functions render the whole group (label, control, hint, error, wired with
//! `aria-describedby`) for plain server-rendered forms.
//!
//! Validation: a field turns red through `:user-invalid`, so only after the user touched
//! it, never on load. An error the server found is rendered with `error_text` and
//! `aria-invalid`; a message that belongs to the browser's own check is `invalid_text`,
//! which shows only while its field is invalid. A password field never echoes a value
//! (secrets are write-only).

use chadcn::{Attributes, Label};
use chadcn_components::choice::{Checkbox, Switch};
use chadcn_components::field::{Input, InputKind, PasswordField, SelectField, TextArea};
use chadcn_components::icon as Eye;
use maud::{Markup, Render, html};

use super::button::{Size, Variant, button_class};
use super::icon::icon;

pub const INPUT: &str = "cn-input";

/// A `<label>` wrapping its text and control, stacked.
pub const LABEL: &str = "cn-field cn-label";

/// A multi-line field for pasted text such as a private key.
pub const TEXTAREA: &str = "cn-input cn-textarea font-mono text-sm";

/// A native `<select>`; inside `div class="cn-select"` with a chevron it is chadcn's select.
pub const SELECT: &str = "cn-input";

pub const CHECKBOX: &str = "cn-checkbox";

pub const SWITCH: &str = "cn-switch";

/// The button that reveals the password in the input before it, for the bound inputs of the
/// sign-in and sign-up forms; chadcn's `field.js` answers it.
pub fn reveal_button() -> Markup {
	html! {
		button type="button" class="cn-reveal" data-cn-reveal aria-label="Show password" aria-pressed="false" {
			(Eye::EYE)
			(Eye::EYE_OFF)
		}
	}
}

/// Copies the value of the input before the button. The Clipboard API is withheld over
/// plain HTTP, so the fallback copies through the selected input.
static COPY: &str = "const i = el.previousElementSibling; const done = () => { const s = el.querySelector('span'); s.textContent = 'Copied'; setTimeout(() => s.textContent = 'Copy', 1600) }; if (window.isSecureContext && navigator.clipboard) { navigator.clipboard.writeText(i.value).then(done) } else { i.select(); document.execCommand('copy'); done() }";

/// Muted text under a control. Link it with `aria-describedby`.
pub fn help_text(id: &str, text: &str) -> Markup {
	html! { p id=(id) class="cn-help" { (text) } }
}

/// An error the server found, announced when it appears.
pub fn error_text(id: &str, text: &str) -> Markup {
	html! { p id=(id) class="cn-error" role="alert" { (icon("circle-alert")) span { (text) } } }
}

/// An error that shows only while its field is invalid (`:user-invalid` or `aria-invalid`),
/// for the browser's own checks (`required`, `type=email`, `pattern`). Put it right after the
/// control, inside the field group.
pub fn invalid_text(id: &str, text: &str) -> Markup {
	html! { p id=(id) class="cn-error" data-when="invalid" { (icon("circle-alert")) span { (text) } } }
}

fn input_type(kind: &str) -> Option<InputKind> {
	match kind {
		"email" => Some(InputKind::Email),
		"password" => None,
		"url" => Some(InputKind::Url),
		"number" => Some(InputKind::Number),
		"search" => Some(InputKind::Search),
		"tel" => Some(InputKind::Tel),
		_ => Some(InputKind::Text),
	}
}

/// A labelled single-line input. `kind` is an `<input type>` from a short list
/// (`text`, `email`, `password`, `url`, `number`, `search`, `tel`; anything else is `text`).
pub fn text_field(
	id: &str,
	name: &str,
	label: &str,
	kind: &str,
	value: Option<&str>,
	help: Option<&str>,
	error: Option<&str>,
) -> Markup {
	// A secret is never written back into a page.
	let Some(kind) = input_type(kind) else {
		return password_field(id, name, label, "current-password", help, error);
	};
	let mut input = Input::new(Label(label), name)
		.id(id)
		.kind(kind)
		.error(error);
	if let Some(value) = value {
		input = input.value(value);
	}
	if let Some(help) = help {
		input = input.help(help);
	}
	input.render()
}

/// A password input with a button that reveals it (the button is named and `aria-pressed`).
/// The field has no `value`: a secret is never written back into a page.
pub fn password_field(
	id: &str,
	name: &str,
	label: &str,
	autocomplete: &str,
	help: Option<&str>,
	error: Option<&str>,
) -> Markup {
	let mut input = PasswordField::new(Label(label), name).id(id).error(error);
	if autocomplete == "new-password" {
		input = input.new_password();
	}
	if let Some(help) = help {
		input = input.help(help);
	}
	input.render()
}

/// A read-only value with a Copy button: a connection string, a webhook URL, a host.
/// Never use it for a secret the server holds write-only.
pub fn copy_field(id: &str, label: &str, value: &str) -> Markup {
	html! {
		div class="cn-field" {
			label for=(id) class="cn-label" { (label) }
			div class="ui-copy" {
				input id=(id) type="text" class=(INPUT) value=(value) readonly;
				button type="button" class=(button_class(Variant::Outline, Size::Md))
					aria-label={ "Copy " (label.to_lowercase()) } "data-on:click"=(COPY) {
					(icon("copy"))
					span { "Copy" }
				}
			}
		}
	}
}

pub fn textarea_field(
	id: &str,
	name: &str,
	label: &str,
	value: Option<&str>,
	help: Option<&str>,
	error: Option<&str>,
) -> Markup {
	let mut area = TextArea::new(Label(label), name)
		.id(id)
		.error(error)
		.class("font-mono text-sm");
	if let Some(value) = value {
		area = area.value(value);
	}
	if let Some(help) = help {
		area = area.help(help);
	}
	area.render()
}

/// A labelled `<select>` over `(value, text)` options. `selected` is a value.
pub fn select_field(
	id: &str,
	name: &str,
	label: &str,
	options: &[(&str, &str)],
	selected: Option<&str>,
	help: Option<&str>,
	error: Option<&str>,
) -> Markup {
	let mut select = options.iter().fold(
		SelectField::new(Label(label), name).id(id).error(error),
		|select, (value, text)| select.option(value, text),
	);
	if let Some(selected) = selected {
		select = select.selected(selected);
	}
	if let Some(help) = help {
		select = select.help(help);
	}
	select.render()
}

pub fn checkbox_field(
	id: &str,
	name: &str,
	label: &str,
	checked: bool,
	help: Option<&str>,
) -> Markup {
	let mut check = Checkbox::new(Label(label), name).id(id).checked(checked);
	if let Some(help) = help {
		check = check.help(help);
	}
	check.render()
}

/// A switch: a checkbox that applies at once. Use it for a setting, not for a form answer.
pub fn switch_field(
	id: &str,
	name: &str,
	label: &str,
	checked: bool,
	help: Option<&str>,
) -> Markup {
	let mut switch = Switch::new(Label(label), name).id(id).checked(checked);
	if let Some(help) = help {
		switch = switch.help(help);
	}
	switch.render()
}

/// An option of a `<select>`, chosen when it is the `current` one.
#[must_use]
pub fn choice_option(value: &str, label: &str, current: &str) -> Markup {
	html! { option value=(value) selected[value == current] { (label) } }
}

/// The line that shows `$signal`, where an action's refusal lands; hidden while it is empty.
#[must_use]
pub fn signal_error(signal: &str) -> Markup {
	let value = format!("${signal}");
	html! {
		p class="cn-error" role="alert" "data-show"=(value) "data-text"=(value) style="display: none" {}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_text_field_labels_describes_and_flags_its_error() {
		let html = text_field(
			"email",
			"email",
			"Email",
			"email",
			Some("a@b.c"),
			Some("We never share it."),
			Some("Not an address."),
		)
		.into_string();
		assert!(html.contains("<label for=\"email\""), "{html}");
		assert!(
			html.contains("aria-describedby=\"email-help email-error\""),
			"{html}"
		);
		assert!(html.contains("aria-invalid=\"true\""), "{html}");
		assert!(html.contains("id=\"email-error\" role=\"alert\""), "{html}");
		assert!(html.contains("value=\"a@b.c\""), "{html}");
	}

	#[test]
	fn a_field_without_messages_has_no_aria_noise() {
		let html = text_field("n", "n", "Name", "text", None, None, None).into_string();
		assert!(!html.contains("aria-describedby"), "{html}");
		assert!(!html.contains("aria-invalid"), "{html}");
		assert!(!html.contains("value="), "{html}");
	}

	#[test]
	fn a_password_is_never_echoed_and_an_odd_type_is_text() {
		let html = text_field(
			"p",
			"p",
			"Password",
			"password",
			Some("hunter2"),
			None,
			None,
		)
		.into_string();
		assert!(html.contains("type=\"password\""), "{html}");
		assert!(!html.contains("hunter2"), "{html}");
		let html = text_field("p", "p", "P", "text\" onfocus=\"x", None, None, None).into_string();
		assert!(html.contains("type=\"text\""), "{html}");
		assert!(!html.contains("onfocus"), "{html}");
	}

	#[test]
	fn the_reveal_button_is_named_pressed_and_the_input_has_no_value() {
		let html = password_field(
			"pw",
			"pw",
			"Password",
			"new-password",
			None,
			Some("Too short."),
		)
		.into_string();
		assert!(html.contains("aria-label=\"Show password\""), "{html}");
		assert!(html.contains("aria-pressed=\"false\""), "{html}");
		assert!(html.contains("autocomplete=\"new-password\""), "{html}");
		assert!(html.contains("aria-invalid=\"true\""), "{html}");
		assert!(!html.contains("value="), "{html}");
		let odd = password_field("pw", "pw", "P", "x\" onfocus=\"y", None, None).into_string();
		assert!(odd.contains("autocomplete=\"current-password\""), "{odd}");
		assert!(!odd.contains("onfocus"), "{odd}");
	}

	#[test]
	fn a_copy_field_is_read_only_and_escapes_its_value() {
		let html =
			copy_field("dsn", "Connection string", "postgres://u:\"><script>@h/db").into_string();
		assert!(html.contains("readonly"), "{html}");
		assert!(!html.contains("<script>"), "{html}");
		assert!(
			html.contains("aria-label=\"Copy connection string\""),
			"{html}"
		);
		assert!(html.contains("navigator.clipboard"), "{html}");
		assert!(html.contains("execCommand('copy')"), "{html}");
	}

	#[test]
	fn an_invalid_message_shows_only_for_an_invalid_field() {
		let html = invalid_text("e-invalid", "Enter an address.").into_string();
		assert!(html.contains("data-when=\"invalid\""), "{html}");
		assert!(!html.contains("role=\"alert\""), "{html}");
	}

	#[test]
	fn values_and_messages_are_escaped() {
		let html = text_field(
			"x",
			"x",
			"<b>L</b>",
			"text",
			Some("\"><script>alert(1)</script>"),
			Some("<i>h</i>"),
			Some("<u>e</u>"),
		)
		.into_string();
		for bad in ["<script>", "<b>", "<i>", "<u>"] {
			assert!(!html.contains(bad), "{bad} in {html}");
		}
	}

	#[test]
	fn a_textarea_escapes_its_content() {
		let html = textarea_field(
			"k",
			"k",
			"Key",
			Some("</textarea><script>x</script>"),
			None,
			None,
		)
		.into_string();
		assert!(!html.contains("</textarea><script>"), "{html}");
		assert!(html.contains("&lt;/textarea&gt;"), "{html}");
	}

	#[test]
	fn a_select_marks_the_chosen_option() {
		let html = select_field(
			"r",
			"region",
			"Region",
			&[("eu", "Europe"), ("us", "United <States>")],
			Some("us"),
			None,
			None,
		)
		.into_string();
		assert!(html.contains("<option value=\"us\" selected>"), "{html}");
		assert!(html.contains("United &lt;States&gt;"), "{html}");
		assert!(html.contains("<label for=\"r\""), "{html}");
	}

	#[test]
	fn a_switch_has_the_switch_role_and_a_checkbox_does_not() {
		let on = switch_field("s", "s", "Auto deploy", true, Some("On every push.")).into_string();
		assert!(on.contains("role=\"switch\""), "{on}");
		assert!(on.contains("checked"), "{on}");
		assert!(on.contains("aria-describedby=\"s-help\""), "{on}");
		assert!(on.contains(">On every push.</p>"), "{on}");
		let off = checkbox_field("c", "c", "Remember", false, None).into_string();
		assert!(!off.contains("role=\"switch\""), "{off}");
		assert!(!off.contains("checked"), "{off}");
	}
}
