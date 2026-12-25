//! Card: a bordered surface that groups one thing. A card sizes its own layout from the
//! width it is given (container queries in `components.css`), so the same card works in a
//! grid, a sidebar or a dialog.
//!
//! `card(&content)` wraps; build the inside from `card_header` (the `card-h` part),
//! `card_content` (`card-b`) and `card_footer`. `link_card` is the logo card: one resource,
//! the whole card is the link.

use maud::{Markup, html};

pub fn card(content: &Markup) -> Markup {
	html! {
		div class="cn-card cn-card-flush" data-ui="card" {
			(content)
		}
	}
}

/// Title and description at the top of a card. The title is the page's `<h1>`; inside a
/// page that already has one, use `card_section`.
pub fn card_header(title: &str, description: Option<&str>) -> Markup {
	html! {
		div class="cn-card-head" {
			div {
				h1 class="cn-card-title" { (title) }
				@if let Some(description) = description {
					p class="cn-card-text" { (description) }
				}
			}
		}
	}
}

/// Like `card_header` for a card inside a page that already has its `<h1>`: the title is
/// an `<h2>`, so the outline has no second `<h1>` and no skipped level.
pub fn card_heading(title: &str, description: Option<&str>) -> Markup {
	card_section(title, description, None)
}

/// Like `card_header` with an `<h2>` and an optional action (a button or menu) at the
/// end, which wraps below the text when the card is narrow.
pub fn card_section(title: &str, description: Option<&str>, action: Option<&Markup>) -> Markup {
	html! {
		div class="cn-card-head" {
			div {
				h2 class="cn-card-title" { (title) }
				@if let Some(description) = description {
					p class="cn-card-text" { (description) }
				}
			}
			@if let Some(action) = action {
				div class="ui-card-action" { (action) }
			}
		}
	}
}

/// Just a title, for markup that composes its own header.
pub fn card_title(title: &str) -> Markup {
	html! { h2 class="cn-card-title" { (title) } }
}

pub fn card_description(text: &str) -> Markup {
	html! { p class="cn-card-text" { (text) } }
}

pub fn card_content(content: &Markup) -> Markup {
	html! { div class="cn-card-body" { (content) } }
}

/// Actions at the bottom of a card, aligned to the end.
pub fn card_footer(content: &Markup) -> Markup {
	html! {
		div class="cn-card-foot" {
			(content)
		}
	}
}

/// The logo card: a service or resource as one clickable tile. `logo` comes from
/// `components::logo`; `meta` is a line of badges or status under the description.
/// The link's `::after` covers the card, so the whole tile is the hit area while screen
/// readers hear one link named by `title`.
pub fn link_card(
	href: &str,
	logo: &Markup,
	title: &str,
	description: Option<&str>,
	meta: Option<&Markup>,
) -> Markup {
	html! {
		article class="cn-card ui-link-card p-4" data-ui="card" {
			div class="ui-link-card-body" {
				(logo)
				div class="flex min-w-0 flex-1 flex-col gap-1" {
					h2 class="truncate text-base leading-tight font-semibold" {
						a href=(href) class="ui-link-card-link outline-hidden" { (title) }
					}
					@if let Some(description) = description {
						p class="line-clamp-2 text-sm text-muted-foreground" { (description) }
					}
					@if let Some(meta) = meta {
						div class="mt-1 flex flex-wrap items-center gap-3" { (meta) }
					}
				}
			}
		}
	}
}

/// A card of a form: its title and the fields stacked under it.
#[must_use]
pub fn card_fields(title: &str, description: Option<&str>, fields: &Markup) -> Markup {
	card(&html! {
		(card_section(title, description, None))
		(card_content(&html! { div class="flex flex-col gap-4" { (fields) } }))
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::components::{LogoSize, logo};

	#[test]
	fn a_card_wraps_its_content_and_headers_escape_text() {
		let inner =
			html! { (card_header("<b>T</b>", Some("a & b"))) (card_content(&html! { "body" })) };
		let html = card(&inner).into_string();
		assert!(html.contains("data-ui=\"card\""), "{html}");
		assert!(html.contains("cn-card-head"), "{html}");
		assert!(html.contains("cn-card-body"), "{html}");
		assert!(html.contains("&lt;b&gt;T&lt;/b&gt;"), "{html}");
		assert!(html.contains("a &amp; b"), "{html}");
		assert!(!html.contains("<b>"), "{html}");
	}

	#[test]
	fn a_section_header_is_an_h2_with_an_optional_action() {
		let html = card_section("Env", None, Some(&html! { button { "Add" } })).into_string();
		assert!(html.contains("<h2 "), "{html}");
		assert!(html.contains("ui-card-action"), "{html}");
		assert!(
			!card_section("Env", None, None)
				.into_string()
				.contains("ui-card-action")
		);
	}

	#[test]
	fn a_footer_aligns_actions_to_the_end() {
		let html = card_footer(&html! { button { "Save" } }).into_string();
		assert!(html.contains("cn-card-foot"), "{html}");
		assert!(html.contains("Save"), "{html}");
	}

	#[test]
	fn a_link_card_is_one_link_named_by_its_title() {
		let html = link_card(
			"/teams/1/projects/2",
			&logo("postgres", LogoSize::Md),
			"Billing <db>",
			Some("Postgres 18"),
			None,
		)
		.into_string();
		assert_eq!(html.matches("<a ").count(), 1, "{html}");
		assert!(html.contains("ui-link-card-link"), "{html}");
		assert!(html.contains("Billing &lt;db&gt;"), "{html}");
		assert!(html.contains("<h2 "), "{html}");
	}

	#[test]
	fn a_card_heading_is_an_h2_so_a_page_keeps_one_h1() {
		let html = card_heading("Members", Some("Everyone")).into_string();
		assert!(html.contains("<h2 "), "{html}");
		assert!(!html.contains("<h1"), "{html}");
		assert!(card_header("Sign in", None).into_string().contains("<h1 "));
	}

	#[test]
	fn an_empty_state_in_a_card_nests_no_second_card_or_border_wrapper() {
		use crate::components::empty_state;
		let html = card(&html! {
			(card_section("Environment variables", None, None))
			(empty_state("key-round", "None yet.", Some("Add one."), None))
		})
		.into_string();
		assert_eq!(html.matches("cn-card cn-card-flush\"").count(), 1, "{html}");
		assert_eq!(html.matches("class=\"cn-empty\"").count(), 1, "{html}");
		// The empty state is the card's own content: no utility border or inset wraps it.
		assert!(
			!html.contains("border-t") && !html.contains("px-6"),
			"{html}"
		);
		// And the stylesheet draws it flush on the card's inset, not as a dashed box of its own.
		let css = include_str!("../components.css");
		assert!(
			css.contains(
				".cn-card .cn-empty { border: 0; border-radius: 0; padding: var(--s-7) var(--card-pad); }"
			),
			"an empty state inside a card must be flush"
		);
	}

	#[test]
	fn a_link_card_href_cannot_break_out_of_its_attribute() {
		let html = link_card("/x\" onclick=\"y", &html! {}, "T", None, None).into_string();
		assert!(!html.contains("onclick=\"y"), "{html}");
	}
}
