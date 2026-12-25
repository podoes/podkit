//! Kbd: a keyboard key or shortcut, for hints (`Esc`, `Ctrl` + `K`). Text only; it does
//! not make the shortcut work.

use maud::{Markup, html};

const KEY: &str = "ui-kbd";

pub fn kbd(key: &str) -> Markup {
	html! { kbd class=(KEY) { (key) } }
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_key_is_a_kbd_element_with_escaped_text() {
		let html = kbd("<Esc>").into_string();
		assert!(html.starts_with("<kbd "), "{html}");
		assert!(html.contains("&lt;Esc&gt;"), "{html}");
	}
}
