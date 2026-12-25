//! `icon(name)`: a Lucide icon from the vendored sprite (`/static/icons.svg`). Decorative
//! by default (`aria-hidden`): the control it sits in carries the accessible name, so an
//! icon-only button needs an `aria-label` (see `icon_button`).
//!
//! It is as big as the text around it (`1em`) and takes the text color. Add a size
//! with `icon_with(name, "h-5 w-5")`. Names are those in `scripts/vendor-ui-assets.py`.

use std::collections::HashMap;
use std::sync::LazyLock;

use chadcn::Icon;
use maud::{Markup, html};

use crate::assets::{ICONS_HREF, ICONS_SVG};

/// The sprite's symbols by id, for components that draw their own `svg`.
static GLYPHS: LazyLock<HashMap<&str, Icon>> = LazyLock::new(|| {
	ICONS_SVG
		.split("<symbol id=\"")
		.skip(1)
		.filter_map(|symbol| {
			let (id, rest) = symbol.split_once('"')?;
			let (_, elements) = rest.split_once('>')?;
			let (elements, _) = elements.split_once("</symbol>")?;
			Some((id, Icon::new(elements)))
		})
		.collect()
});

/// The sprite's icon in the form chadcn's components take: `Button::icon(glyph("play"))`.
///
/// # Panics
/// In debug builds, if the sprite has no such icon.
pub fn glyph(name: &'static str) -> Icon {
	let icon = GLYPHS.get(name).copied();
	debug_assert!(icon.is_some(), "no icon {name} in static/icons.svg");
	icon.unwrap_or(Icon::new(""))
}

/// An icon sized to the surrounding text.
pub fn icon(name: &str) -> Markup {
	icon_with(name, "")
}

/// An icon with extra utility classes, e.g. `"h-5 w-5 text-muted-foreground"`.
pub fn icon_with(name: &str, class: &str) -> Markup {
	html! {
		svg class={ "ui-icon " (class) } aria-hidden="true" focusable="false" data-icon=(name) {
			use href={ (*ICONS_HREF) "#" (name) } {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_icon_is_decorative_and_points_into_the_hashed_sprite() {
		let html = icon("check").into_string();
		assert!(html.contains("aria-hidden=\"true\""), "{html}");
		assert!(html.contains("/static/icons.svg?v="), "{html}");
		assert!(html.contains("#check\""), "{html}");
	}

	#[test]
	fn every_symbol_of_the_sprite_is_a_glyph() {
		assert_eq!(GLYPHS.len(), ICONS_SVG.matches("<symbol ").count());
		let html = html! { (glyph("arrow-left")) }.into_string();
		assert!(html.contains("<path d=\"m12 19-7-7 7-7\" />"), "{html}");
		assert!(!html.contains("symbol"), "{html}");
	}

	#[test]
	fn the_name_and_class_are_escaped() {
		let html = icon_with("x\"><script>", "a\"b").into_string();
		assert!(!html.contains("<script>"), "{html}");
		assert!(html.contains("&quot;"), "{html}");
	}

	#[test]
	fn every_icon_the_design_system_uses_is_in_the_sprite() {
		for name in crate::gallery::ICON_NAMES {
			assert!(
				ICONS_SVG.contains(&format!("<symbol id=\"{name}\"")),
				"missing icon {name}"
			);
		}
	}
}
