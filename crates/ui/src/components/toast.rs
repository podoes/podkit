//! Toasts: chadcn's `toast`. The region is on every page; the server appends to it
//! (`patch_into("#toasts", Append, ...)`, see `sse::toast`).

use chadcn::Attributes;
use chadcn_components::toast::{Toast, ToastRegion, Tone as Mark};
use maud::{Markup, Render};

use super::badge::Tone;

fn built<'a>(tone: Tone, title: &'a str, description: Option<&'a str>) -> Toast<'a> {
	let toast = Toast::new(title).tone(match tone {
		Tone::Neutral | Tone::Progress => Mark::Neutral,
		Tone::Success => Mark::Success,
		Tone::Warning => Mark::Warning,
		Tone::Danger => Mark::Danger,
	});
	match description {
		Some(description) => toast.description(description),
		None => toast,
	}
}

fn region<'a>() -> ToastRegion<'a> {
	ToastRegion::new()
		.id("toasts")
		.attr("aria-label", "Notifications")
}

/// The live region all toasts go into. Present on every page, empty until one arrives.
pub fn toast_region() -> Markup {
	region().render()
}

/// The region with a toast already in it: the message an action left for this page (see
/// `ui::shell::flash`).
pub fn toast_region_with(tone: Tone, title: &str) -> Markup {
	region().toast(built(tone, title, None)).render()
}

pub fn toast(tone: Tone, title: &str, description: Option<&str>) -> Markup {
	built(tone, title, description).render()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_a_failure_stays_and_interrupts() {
		let failed = toast(Tone::Danger, "<no>", None).into_string();
		assert!(failed.contains("role=\"alert\""), "{failed}");
		assert!(!failed.contains("data-cn-timeout"), "{failed}");
		assert!(failed.contains("&lt;no&gt;"), "{failed}");
		let done = toast(Tone::Success, "Saved", None).into_string();
		assert!(done.contains("data-cn-timeout"), "{done}");
		assert!(toast_region().into_string().contains("id=\"toasts\""));
	}
}
