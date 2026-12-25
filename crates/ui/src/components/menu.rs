//! Dropdown menu: a popover opened by an invoker button (`command="toggle-popover"
//! commandfor=<id>`). The browser opens and closes it, dismisses it on Esc and on a click
//! outside, and anchors it to the button (CSS anchor positioning with flip fallbacks). The
//! items are a `focusgroup="menu nomemory"`: the browser moves focus with the arrow keys and
//! Home/End and infers the `menu` and `menuitem` roles. Where it cannot, `page.js` does all
//! of that, places the menu by hand when anchor positioning is missing, keeps `aria-expanded`
//! and closes the menu after a command.
//!
//! Items are links (`menu_link`) or commands. A command carries Datastar attributes, so
//! the page writes it with the class constants:
//! `button type="button" class=(MENU_ITEM) "data-on:click"=... { "Redeploy" }`.
//! A menu is for actions on one thing; navigation between sections is `tabs` or the
//! sidebar.

use chadcn::{Id, Label};
use chadcn_components::menu::Menu;
use maud::{Markup, Render, html};

pub const MENU_ITEM: &str = "cn-menu-item";
pub const MENU_ITEM_DANGER: &str = "cn-menu-item cn-menu-danger";

/// A trigger button and its menu (chadcn's `menu`). `trigger_class` is a button class list
/// (usually `button_class(Variant::Outline, Size::Icon)`), `trigger` its content, and `label`
/// the accessible name of the menu ("Actions for api"). `id` must be unique on the page.
pub fn dropdown_menu(
	id: &str,
	trigger_class: &str,
	label: &str,
	trigger: &Markup,
	items: &Markup,
) -> Markup {
	let class = format!("{trigger_class} ui-menu-trigger");
	Menu::new(Id::new(id), Label(label))
		.trigger(&class, trigger.clone())
		.content(items.clone())
		.render()
}

/// A menu item that navigates.
pub fn menu_link(href: &str, label: &Markup) -> Markup {
	html! { a href=(href) class=(MENU_ITEM) { (label) } }
}

/// A non-interactive heading for a group of items.
pub fn menu_label(text: &str) -> Markup {
	html! { div class="cn-menu-heading" role="presentation" { (text) } }
}

pub fn menu_separator() -> Markup {
	html! { div class="cn-menu-line" role="separator" {} }
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample() -> String {
		dropdown_menu(
			"row-1",
			"b",
			"Actions for <api>",
			&html! { "More" },
			&html! {
				(menu_label("App"))
				(menu_link("/a", &html! { "Open" }))
				(menu_separator())
				button type="button" class=(MENU_ITEM_DANGER) { "Delete" }
			},
		)
		.into_string()
	}

	#[test]
	fn the_trigger_opens_the_popover_and_keeps_its_name() {
		let html = sample();
		assert!(html.contains("popovertarget=\"row-1\""), "{html}");
		assert!(html.contains("aria-haspopup=\"menu\""), "{html}");
		assert!(
			html.contains("aria-label=\"Actions for &lt;api&gt;\""),
			"{html}"
		);
	}

	#[test]
	fn the_popover_is_named_by_its_trigger() {
		let html = sample();
		assert!(
			html.contains(
				"id=\"row-1\" role=\"menu\" aria-labelledby=\"row-1-trigger\" popover=\"auto\""
			),
			"{html}"
		);
	}

	#[test]
	fn the_label_is_escaped_and_a_separator_says_what_it_is() {
		let html = sample();
		assert!(!html.contains("<api>"), "{html}");
		assert!(html.contains("role=\"separator\""), "{html}");
	}
}
