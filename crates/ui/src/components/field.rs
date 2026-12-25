//! What chadcn's field components have no part for: a read-only value with a Copy button,
//! and the line an action's refusal lands in.

use maud::{Markup, html};

use super::icon::icon;

/// Copies the value of the input before the button. The Clipboard API is withheld over
/// plain HTTP, so the fallback copies through the selected input.
static COPY: &str = "const i = el.previousElementSibling; const done = () => { const s = el.querySelector('span'); s.textContent = 'Copied'; setTimeout(() => s.textContent = 'Copy', 1600) }; if (window.isSecureContext && navigator.clipboard) { navigator.clipboard.writeText(i.value).then(done) } else { i.select(); document.execCommand('copy'); done() }";

/// A read-only value with a Copy button: a connection string, a webhook URL, a host.
/// Never use it for a secret the server holds write-only.
pub fn copy_field(id: &str, label: &str, value: &str) -> Markup {
	html! {
		div class="cn-field" {
			label for=(id) class="cn-label" { (label) }
			div class="ui-copy" {
				input id=(id) type="text" class="cn-input" value=(value) readonly;
				button type="button" class="cn-button cn-button-secondary"
					aria-label={ "Copy " (label.to_lowercase()) } "data-on:click"=(COPY) {
					(icon("copy"))
					span { "Copy" }
				}
			}
		}
	}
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
}
