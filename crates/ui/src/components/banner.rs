//! Banner: a block-level message with an icon, a lead line, a sentence and an optional
//! action ("Retry"). The kind shows in the icon's shape as well as its color, so it never
//! depends on color alone, and an error is announced at once (`role="alert"`) while the
//! others wait their turn (`role="status"`).
//!
//! Use it for something about the whole page or form (a failed load, a failed service). A
//! message about one field is `error_text`; the result of an action is a toast.

use chadcn_components::notice::{Notice, Tone};
use maud::{Markup, Render, html};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerKind {
	Error,
	Warning,
	Info,
	Success,
}

impl BannerKind {
	const fn tone(self) -> Tone {
		match self {
			Self::Error => Tone::Danger,
			Self::Warning => Tone::Warning,
			Self::Info => Tone::Info,
			Self::Success => Tone::Success,
		}
	}
}

/// `lead` is the bold first sentence, `text` the rest; `action` is a button or link.
pub fn banner(kind: BannerKind, lead: Option<&str>, text: &str, action: Option<&Markup>) -> Markup {
	let body = html! {
		@if let Some(lead) = lead { b { (lead) } " " }
		(text)
	};
	notice(kind, &body, action)
}

/// A `banner` whose text is markup: a link in the sentence, a `code` span, a list. Start it
/// with `b class="ui-banner-title" { .. }` for a title line. `action` sits at the end.
pub fn notice(kind: BannerKind, body: &Markup, action: Option<&Markup>) -> Markup {
	let notice = Notice::markup(body.clone()).tone(kind.tone());
	match action {
		Some(action) => notice.action(action.clone()).render(),
		None => notice.render(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_error_interrupts_and_the_others_wait() {
		assert!(
			banner(BannerKind::Error, None, "x", None)
				.into_string()
				.contains("role=\"alert\"")
		);
		for kind in [BannerKind::Warning, BannerKind::Info, BannerKind::Success] {
			let html = banner(kind, None, "x", None).into_string();
			assert!(html.contains("role=\"status\""), "{html}");
			assert!(!html.contains("role=\"alert\""), "{html}");
		}
	}

	#[test]
	fn each_kind_has_its_own_class_and_icon_shape() {
		let kinds = [
			BannerKind::Error,
			BannerKind::Warning,
			BannerKind::Info,
			BannerKind::Success,
		];
		for (i, a) in kinds.iter().enumerate() {
			for b in &kinds[i + 1..] {
				assert_ne!(a.tone(), b.tone());
			}
		}
	}

	#[test]
	fn text_is_escaped_and_the_action_is_optional() {
		let html = banner(
			BannerKind::Error,
			Some("<b>Lead</b>"),
			"a & <i>b</i>",
			Some(&html! { button type="button" { "Retry" } }),
		)
		.into_string();
		assert!(!html.contains("<i>") && !html.contains("<b>Lead"), "{html}");
		assert!(html.contains("a &amp; &lt;i&gt;b&lt;/i&gt;"), "{html}");
		assert!(html.contains("Retry"), "{html}");
		assert!(
			!banner(BannerKind::Info, None, "x", None)
				.into_string()
				.contains("button")
		);
	}
}
