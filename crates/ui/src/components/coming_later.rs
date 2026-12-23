//! The kit for features that are designed but have no backend yet. It draws the finished
//! layout so people see what is coming, and makes sure nobody can take it for working:
//! a tag that says "Coming later", dashed edges, no accent colour, controls that are really
//! disabled, and empty lists instead of sample data.
//!
//! Never put a link, a handler or invented values inside these. A link stays usable inside a
//! disabled fieldset; put what people can do today in the notice's `meanwhile`, outside it.

use maud::{Markup, html};

use super::icon::icon_with;

/// The small "Soon" tag for a nav item, a tab, a card or a menu row. It is real text, so it
/// is part of the name a screen reader hears.
pub fn soon_tag() -> Markup {
	html! { span class="ui-later-tag" { "Soon" } }
}

/// What a page or a section will do, in one sentence, and optionally what to use until then
/// (which may hold a link).
pub fn later_notice(what: &str, meanwhile: Option<&Markup>) -> Markup {
	html! {
		div class="ui-later" role="note" {
			span class="ui-later-tag" { "Coming later" }
			div class="ui-later-body" {
				p { (what) }
				@if let Some(meanwhile) = meanwhile { p { "Until then: " (meanwhile) } }
			}
		}
	}
}

/// Wraps the designed form or controls so they are inert: a disabled fieldset takes every
/// control out of the tab order and stops its events, while the labels and text stay readable
/// and announced as unavailable. `id` is unique on the page.
pub fn later_controls(id: &str, content: &Markup) -> Markup {
	let why = format!("{id}-why");
	html! {
		fieldset class="ui-later-set" id=(id) disabled aria-describedby=(why) {
			p id=(why) class="ui-visually-hidden" { "Not available yet. These controls do nothing in this version." }
			(content)
		}
	}
}

/// An empty list or panel of a later feature: what would be listed, never sample rows.
pub fn later_empty(icon_name: &str, title: &str, what: &str) -> Markup {
	html! {
		div class="ui-empty" {
			div class="ui-empty-ic" { (icon_with(icon_name, "")) }
			h2 class="ui-empty-title" { (title) }
			p class="ui-empty-text" { (what) }
			(soon_tag())
		}
	}
}

/// The table a later feature will fill: its column names over one row that says it is empty.
/// `caption` names it for assistive technology.
pub fn later_table(caption: &str, headers: &[&str], empty: &str) -> Markup {
	html! {
		div class="ui-table-wrap" {
			table class="ui-table" {
				caption class="ui-visually-hidden" { (caption) " (coming later)" }
				thead { tr { @for header in headers { th scope="col" { (header) } } } }
				tbody { tr { td colspan=(headers.len()) { (empty) } } }
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_later_feature_says_so_in_words() {
		let html =
			later_notice("Sandboxes run <code> in a throwaway container.", None).into_string();
		assert!(html.contains("Coming later"), "{html}");
		assert!(html.contains("&lt;code&gt;"), "{html}");
		assert!(!html.contains("Until then"), "{html}");
		assert!(soon_tag().into_string().contains(">Soon<"));
	}

	#[test]
	fn the_controls_are_disabled_as_a_whole_and_explain_why() {
		let html =
			later_controls("pool", &html! { input type="text"; button { "Save" } }).into_string();
		assert!(
			html.starts_with(
				"<fieldset class=\"ui-later-set\" id=\"pool\" disabled aria-describedby=\"pool-why\">"
			),
			"{html}"
		);
		assert!(html.contains("id=\"pool-why\""), "{html}");
		assert!(html.ends_with("</fieldset>"), "{html}");
		assert!(!html.contains("data-on"), "{html}");
	}

	#[test]
	fn an_empty_table_has_no_sample_row() {
		let html = later_table("Buckets", &["Name", "Size"], "No buckets yet.").into_string();
		assert_eq!(html.matches("<tr>").count(), 2, "{html}");
		assert!(html.contains("colspan=\"2\""), "{html}");
		assert!(!html.contains("<a "), "{html}");
	}
}
