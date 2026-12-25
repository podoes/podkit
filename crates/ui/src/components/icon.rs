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
	use std::path::Path;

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

	/// The names written at `icon(..)`, `glyph(..)` and the empty states, read from the
	/// sources: a misspelt one would draw nothing.
	#[test]
	fn every_icon_named_in_the_sources_is_in_the_sprite() {
		fn walk(dir: &Path, found: &mut Vec<String>) {
			for entry in std::fs::read_dir(dir).unwrap() {
				let path = entry.unwrap().path();
				if path.is_dir() {
					walk(&path, found);
				} else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("icon.rs")
				{
					let source = std::fs::read_to_string(&path).unwrap();
					for call in [
						"icon(",
						"icon_with(",
						"glyph(",
						"empty_state(",
						"later_empty(",
					] {
						found.extend(source.match_indices(call).filter_map(|(at, _)| {
							// `cv_icon("..")` draws the canvas's own symbols.
							if source[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
								return None;
							}
							let rest = source[at + call.len()..].trim_start();
							let (name, _) = rest.strip_prefix('"')?.split_once('"')?;
							Some(name.to_owned())
						}));
					}
				}
			}
		}
		let mut names = Vec::new();
		walk(
			&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
			&mut names,
		);
		assert!(names.len() > 50, "{}", names.len());
		for name in names {
			assert!(
				ICONS_SVG.contains(&format!("<symbol id=\"{name}\"")),
				"missing icon {name}"
			);
		}
	}
}
