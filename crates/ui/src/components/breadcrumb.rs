//! Breadcrumb: where this page sits, from the section down. Every crumb but the last is a
//! link; the last is the current page (`aria-current="page"`). Separators are decoration.

use chadcn::Label;
use chadcn_components::breadcrumb::Breadcrumb;
use maud::{Markup, Render, html};

/// `(label, Some(href))` for a link, `(label, None)` for the current page.
pub fn breadcrumb(crumbs: &[(&str, Option<String>)]) -> Markup {
	let Some(((current, _), parents)) = crumbs.split_last() else {
		return html! {};
	};
	parents
		.iter()
		.filter_map(|(label, href)| Some((*label, href.as_deref()?)))
		.fold(
			Breadcrumb::new(Label("Breadcrumb"), current),
			|trail, (label, href)| trail.parent(label, href),
		)
		.render()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn links_come_first_and_the_last_crumb_is_the_current_page() {
		let html = breadcrumb(&[
			("Projects", Some("/teams/1/projects".to_owned())),
			("api", Some("/teams/1/projects/2".to_owned())),
			("<b>", None),
		])
		.into_string();
		assert!(html.contains("aria-label=\"Breadcrumb\""), "{html}");
		assert_eq!(html.matches("<a ").count(), 2, "{html}");
		assert!(
			html.contains("aria-current=\"page\">&lt;b&gt;</span>"),
			"{html}"
		);
	}

	#[test]
	fn labels_and_hrefs_are_escaped() {
		let html = breadcrumb(&[("<b>x</b>", Some("/\"y".to_owned())), ("z", None)]).into_string();
		assert!(!html.contains("<b>"), "{html}");
		assert!(html.contains("href=\"/&quot;y\""), "{html}");
	}
}
