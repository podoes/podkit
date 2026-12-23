//! Toast: a short message about the result of an action. The region exists on every page
//! (`document` renders it) so assistive technology finds it in the same place; a toast
//! is appended to it (Datastar `patch_into("#toasts", Append, ...)`, see `sse::toast`).
//!
//! `feedback.js` keeps the region above everything (it is a manual popover, and moves into an
//! open modal dialog so it stays usable there), takes a toast away after six seconds unless the
//! pointer or focus is on it, and leaves a `Danger` one until it is dismissed.
//!
//! A toast never carries the only copy of an important result: show errors inline too.
//! `Danger` toasts are announced at once (`role="alert"`), the rest politely, through the
//! region's `aria-live`. Every toast has a Close button.

use maud::{Markup, html};

use super::badge::Tone;
use super::icon::icon_with;

/// The live region all toasts go into. Present on every page, empty until one arrives.
pub fn toast_region() -> Markup {
	toast_region_with(&html! {})
}

/// The region with toasts already in it: the message an action left for this page (see
/// `ui::shell::flash`).
pub fn toast_region_with(initial: &Markup) -> Markup {
	html! {
		section id="toasts" aria-label="Notifications" aria-live="polite" class="ui-toasts" { (initial) }
	}
}

/// The icon of a tone, the classes of its tile, and the classes of the icon itself.
const fn tone_icon(tone: Tone) -> (&'static str, &'static str, &'static str) {
	match tone {
		Tone::Neutral => ("info", "ui-toast-ic", ""),
		Tone::Progress => ("loader-circle", "ui-toast-ic", "ui-icon-spin"),
		Tone::Success => ("check", "ui-toast-ic ui-toast-ic-ok", ""),
		Tone::Warning => ("triangle-alert", "ui-toast-ic ui-toast-ic-warn", ""),
		Tone::Danger => ("triangle-alert", "ui-toast-ic ui-toast-ic-err", ""),
	}
}

pub fn toast(tone: Tone, title: &str, description: Option<&str>) -> Markup {
	let (name, tile_class, motion) = tone_icon(tone);
	let role = (tone == Tone::Danger).then_some("alert");
	html! {
		div class="ui-toast" data-toast role=[role] {
			span class=(tile_class) { (icon_with(name, motion)) }
			div class="ui-toast-body" {
				p class="ui-toast-title" { (title) }
				@if let Some(description) = description {
					p class="ui-toast-text" { (description) }
				}
			}
			button type="button" aria-label="Dismiss" class="ui-toast-x" "data-on:click"="el.closest('[data-toast]').remove()" {
				(icon_with("x", ""))
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_region_is_a_named_polite_live_region() {
		let html = toast_region().into_string();
		assert!(html.contains("id=\"toasts\""), "{html}");
		assert!(html.contains("aria-live=\"polite\""), "{html}");
		assert!(html.contains("aria-label=\"Notifications\""), "{html}");
	}

	#[test]
	fn only_a_danger_toast_interrupts() {
		assert!(
			toast(Tone::Danger, "Failed", None)
				.into_string()
				.contains("role=\"alert\"")
		);
		for tone in [Tone::Neutral, Tone::Progress, Tone::Success, Tone::Warning] {
			assert!(!toast(tone, "Ok", None).into_string().contains("role="));
		}
	}

	#[test]
	fn a_toast_can_be_dismissed_and_escapes_its_text() {
		let html = toast(Tone::Success, "<b>Saved</b>", Some("a & b")).into_string();
		assert!(html.contains("aria-label=\"Dismiss\""), "{html}");
		assert!(
			html.contains("el.closest('[data-toast]').remove()"),
			"{html}"
		);
		assert!(html.contains("&lt;b&gt;Saved&lt;/b&gt;"), "{html}");
		assert!(html.contains("a &amp; b"), "{html}");
	}
}
