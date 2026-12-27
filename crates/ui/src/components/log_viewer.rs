//! Log viewer: chadcn's log with its tools (Live, Follow, Copy, levels, search), filled from an
//! SSE stream (`live::job_log` or `live::container_log` append lines into `#<id>`).
//!
//! The page holds one viewer: the stream ends it with the signal `_live`.

use chadcn::{Attributes, Id, Label};
use chadcn_components::log_view::LogView;
use maud::{Markup, Render};

use crate::sse::js_string;

/// A viewer named `label` ("Build log") whose lines go into `#id` and come from
/// `stream_url`, which must answer with `job_log` or `container_log` for the same `id`.
pub fn log_viewer(id: &str, label: &str, stream_url: &str) -> Markup {
	log_viewer_titled(id, label, stream_url, None)
}

/// [`log_viewer`] with a heading in its toolbar ("Build log #148"): the page's own title for
/// the log, so the viewer reads as one panel rather than a toolbar over a box.
pub fn log_viewer_titled(
	id: &str,
	label: &str,
	stream_url: &str,
	title: Option<&Markup>,
) -> Markup {
	let view = LogView::new(Id::new(id), Label(label))
		.tools()
		.attr("data-signals", "{_live: true}")
		.attr("data-attr:data-cn-ended", "!$_live")
		.attr("data-init", format_args!("@get({})", js_string(stream_url)));
	match title {
		Some(title) => view.title(title).render(),
		None => view.render(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_log_is_named_and_streams_into_its_id() {
		let html = log_viewer("build-log", "Build log", "/d/1/log").into_string();
		assert!(html.contains("id=\"build-log\""), "{html}");
		assert!(html.contains("aria-label=\"Build log\""), "{html}");
		assert!(html.contains("@get('/d/1/log')"), "{html}");
	}

	#[test]
	fn labels_and_addresses_cannot_break_out_of_the_script_or_markup() {
		let html = log_viewer("log", "<b>x</b>", "/s').x").into_string();
		assert!(!html.contains("<b>"), "{html}");
		assert!(!html.contains("@get('/s').x"), "{html}");
	}
}
