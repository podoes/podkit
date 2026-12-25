//! The pieces pages are laid out with: the page head, section grids, the stat strip, the
//! filter bar, a row's dots menu, radio cards and a block of text to copy. Each is small so
//! that a page composes them with its own markup.

use chadcn_components::page_head::PageHead;
use maud::{Markup, Render, html};

use super::button::{Size, Variant, button_class};
use super::icon::icon;
use super::menu::dropdown_menu;

/// The page's `<h1>`, the sentence under it and the page's actions on the title's line.
pub fn page_head(title: &str, lede: Option<&str>, actions: Option<&Markup>) -> Markup {
	let lede = lede.map(|lede| html! { (lede) });
	page_head_parts(None, title, lede.as_ref(), actions, None)
}

/// [`page_head`] with the parts that are markup; `layout::Page` draws its head with it.
pub fn page_head_parts(
	eyebrow: Option<&Markup>,
	title: &str,
	lede: Option<&Markup>,
	actions: Option<&Markup>,
	lone_action: Option<&Markup>,
) -> Markup {
	let mut head = PageHead::new(title);
	if let Some(eyebrow) = eyebrow {
		head = head.eyebrow(eyebrow.clone());
	}
	if let Some(lede) = lede {
		head = head.lede(lede.clone());
	}
	if actions.is_some() || lone_action.is_some() {
		head = head.actions(html! {
			@if let Some(actions) = actions { (actions) }
			@if let Some(action) = lone_action { (action) }
		});
	}
	head.render()
}

/// Two cards side by side; one column below 1000px.
pub fn grid_2(cards: &Markup) -> Markup {
	html! { div class="ui-grid-2" { (cards) } }
}

/// Three cards side by side; one column below 1000px.
pub fn grid_3(cards: &Markup) -> Markup {
	html! { div class="ui-grid-3" { (cards) } }
}

/// A wide card with a narrow one beside it ("Servers" and "Needs attention").
pub fn grid_main(cards: &Markup) -> Markup {
	html! { div class="ui-grid-main" { (cards) } }
}

/// One figure of `stat_strip`.
pub struct Stat<'a> {
	pub label: &'a str,
	pub value: &'a str,
	pub sub: Option<&'a str>,
}

/// The page's figures as one card with dividers. `label` names the list for a screen reader.
pub fn stat_strip(label: &str, stats: &[Stat<'_>]) -> Markup {
	html! {
		dl class="ui-stats" aria-label=(label) {
			@for stat in stats {
				div {
					dt { (stat.label) }
					dd { (stat.value) }
					@if let Some(sub) = stat.sub { dd class="ui-stats-sub" { (sub) } }
				}
			}
		}
	}
}

/// A row's actions behind a dots button. `label` names the menu ("Actions for api"), `id`
/// is unique on the page and `items` are menu items (see `menu`).
pub fn row_menu(id: &str, label: &str, items: &Markup) -> Markup {
	dropdown_menu(
		id,
		&button_class(Variant::Ghost, Size::Icon),
		label,
		&icon("ellipsis"),
		items,
	)
}

/// A line of controls that narrow the list under it: a `search_field`, selects, chips.
pub fn filter_bar(controls: &Markup) -> Markup {
	html! { div class="ui-filter" role="search" { (controls) } }
}

/// A search input with its magnifier. `label` is its accessible name, not shown. For a
/// Datastar page, write the input yourself inside `div class="ui-field-icon"`.
pub fn search_field(id: &str, name: &str, label: &str, value: Option<&str>) -> Markup {
	html! {
		div class="ui-field-icon" {
			(icon("search"))
			input id=(id) name=(name) type="search" class="cn-input" aria-label=(label) placeholder=(label) value=[value];
		}
	}
}

/// Radio cards under one legend, which a screen reader hears with every option.
pub fn radio_cards(legend: &str, cards: &Markup) -> Markup {
	html! {
		fieldset class="ui-choice-grid" {
			legend class="ui-visually-hidden" { (legend) }
			(cards)
		}
	}
}

/// One choice of `radio_cards`: the whole card is the label. `bind` is a Datastar signal.
pub fn radio_card(
	name: &str,
	value: &str,
	title: &str,
	hint: Option<&str>,
	checked: bool,
	bind: Option<&str>,
) -> Markup {
	html! {
		label class="ui-choice" {
			input type="radio" name=(name) value=(value) checked[checked] data-bind=[bind];
			span class="flex min-w-0 flex-col gap-0.5" {
				span class="text-sm font-semibold" { (title) }
				@if let Some(hint) = hint { span class="text-xs text-muted-foreground" { (hint) } }
			}
		}
	}
}

/// Copies the text of the `<pre>` before the button. The Clipboard API is withheld over plain
/// HTTP, so the fallback selects the text and asks the browser to copy the selection.
static COPY_CODE: &str = "const p = el.previousElementSibling; const done = () => { const s = el.querySelector('span'); s.textContent = 'Copied'; setTimeout(() => s.textContent = 'Copy', 1600) }; if (window.isSecureContext && navigator.clipboard) { navigator.clipboard.writeText(p.textContent).then(done) } else { getSelection().selectAllChildren(p); document.execCommand('copy'); done() }";

/// A command, a file or a config block with a Copy button. `label` says what it is, for the
/// button's name and the scroll region. Never for a secret the server holds write-only.
pub fn code_block(label: &str, code: &str) -> Markup {
	html! {
		div class="ui-code" {
			pre tabindex="0" aria-label=(label) { (code) }
			button type="button" class=(button_class(Variant::Outline, Size::Sm))
				aria-label={ "Copy " (label) } "data-on:click"=(COPY_CODE) {
				(icon("copy"))
				span { "Copy" }
			}
		}
	}
}

/// Labelled values in a row.
#[must_use]
pub fn facts(rows: &[(&str, Markup)]) -> Markup {
	html! {
		dl class="ui-facts" {
			@for (label, value) in rows {
				div class="ui-fact" {
					dt { (label) }
					dd { (value) }
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_page_head_has_one_h1_and_only_what_it_was_given() {
		let html = page_head("Keys <x>", None, None).into_string();
		assert_eq!(html.matches("<h1").count(), 1, "{html}");
		assert!(html.contains(">Keys &lt;x&gt;</h1>"), "{html}");
		assert!(!html.contains("cn-page-text") && !html.contains("cn-page-actions"));
	}

	#[test]
	fn stats_are_a_named_list_with_an_optional_line_each() {
		let html = stat_strip(
			"Fleet",
			&[
				Stat {
					label: "Servers",
					value: "4",
					sub: Some("3 online"),
				},
				Stat {
					label: "Networks",
					value: "6",
					sub: None,
				},
			],
		)
		.into_string();
		assert!(html.contains("aria-label=\"Fleet\""), "{html}");
		assert_eq!(html.matches("<dt>").count(), 2, "{html}");
		assert_eq!(html.matches("ui-stats-sub").count(), 1, "{html}");
	}

	#[test]
	fn copied_text_and_values_never_become_markup() {
		let html = code_block("the command", "a && <b>").into_string();
		assert!(html.contains("a &amp;&amp; &lt;b&gt;"), "{html}");
		let card = radio_card("r", "\"><i>", "T", None, true, Some("mode")).into_string();
		assert!(!card.contains("<i>"), "{card}");
		assert!(card.contains("data-bind=\"mode\""), "{card}");
		assert!(card.contains(" checked"), "{card}");
	}
}
