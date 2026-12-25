//! Save bar: the one place a settings form is saved from. It is chadcn's `save_bar`: it shows
//! only while the form differs from what it was, says how many fields changed, offers Discard
//! and Save, and asks before the page is left.
//!
//! The form lists the Datastar signals its fields are bound to (`data-bind:<name>`) and puts
//! the bar as the last thing inside the `<form>`:
//!
//! ```ignore
//! form method="post" "data-on:submit"=(save) { /* fields */ (save_bar(&["name", "slug"])) }
//! ```
//!
//! A successful save adds [`saved`] to its response, and what was saved is the new baseline.
//! A handler that redirects or reloads needs nothing.

use chadcn_components::save_bar::SaveBar;
use maud::{Markup, Render};
use serde_json::json;

use crate::sse::{self, Events};

fn bar(fields: &[&str], busy: &str, error: &str) -> Markup {
	SaveBar::new(fields)
		.save_label("Save")
		.busy_signal(busy)
		.error_signal(error)
		.render()
}

/// The bar for a form whose fields are bound to the signals `fields`. Put it inside the
/// `<form>`, after the last field; its Save button submits that form.
#[must_use]
pub fn save_bar(fields: &[&str]) -> Markup {
	bar(fields, "_busy", "_error")
}

/// The bar of a page with more than one edit form: each form names its `scope`, which gives
/// it its own busy (`_<scope>_busy`) and error (`_<scope>_error`) signals. The handler that
/// fails sets the error signal.
#[must_use]
pub fn save_bar_in(scope: &str, fields: &[&str]) -> Markup {
	bar(
		fields,
		&format!("_{scope}_busy"),
		&format!("_{scope}_error"),
	)
}

/// What a successful save adds to its response: the bar of the form that sent the request
/// takes what was saved as its baseline and goes away.
#[must_use]
pub fn saved() -> Events {
	sse::signals(&json!({ "_cnOk": true }))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn each_scope_has_busy_and_error_signals_of_its_own() {
		let html = save_bar_in("smtp", &["host"]).into_string();
		assert!(html.contains("data-indicator=\"_smtp_busy\""), "{html}");
		assert!(html.contains("data-show=\"$_smtp_error\""), "{html}");
		let html = save_bar(&["name"]).into_string();
		assert!(html.contains("data-indicator=\"_busy\""), "{html}");
		assert!(html.contains("data-show=\"$_error\""), "{html}");
	}
}
