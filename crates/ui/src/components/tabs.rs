//! Tabs that are links, one per page of a section, server-rendered. The current one has
//! `aria-current="page"`. They are navigation, not an ARIA tablist: each click is a page
//! load, so they are plain links with no roving focus to maintain.

use chadcn::Label;
use chadcn_components::tabs::LinkTabs;
use maud::{Markup, Render, html};

use super::coming_later::soon_tag;

pub struct TabItem<'a> {
	pub label: &'a str,
	pub href: &'a str,
	pub current: bool,
}

/// `label` names the navigation landmark ("Application sections"). On a narrow screen the
/// row scrolls sideways instead of wrapping.
pub fn tabs(label: &str, items: &[TabItem<'_>]) -> Markup {
	items
		.iter()
		.fold(LinkTabs::new(Label(label)), |tabs, item| {
			if item.current {
				tabs.current(item.label, item.href)
			} else {
				tabs.tab(item.label, item.href)
			}
		})
		.render()
}

/// `tabs` where the items named in `soon` (by label) carry the "Soon" tag: pages that are
/// designed and reachable, and do nothing yet.
pub fn tabs_with_soon(label: &str, items: &[TabItem<'_>], soon: &[&str]) -> Markup {
	html! {
		nav aria-label=(label) class="cn-tabs" {
			@for item in items {
				a href=(item.href) class="cn-tab"
					aria-current=[item.current.then_some("page")] {
					(item.label)
					@if soon.contains(&item.label) { (soon_tag()) }
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_the_current_tab_is_marked() {
		let items = [
			TabItem {
				label: "Overview",
				href: "/a",
				current: false,
			},
			TabItem {
				label: "Logs",
				href: "/b",
				current: true,
			},
		];
		let html = tabs("Sections", &items).into_string();
		assert_eq!(html.matches("aria-current=\"page\"").count(), 1, "{html}");
		assert!(
			html.contains("<a href=\"/b\" aria-current=\"page\""),
			"{html}"
		);
		assert!(html.contains("aria-label=\"Sections\""), "{html}");
	}

	#[test]
	fn labels_and_hrefs_are_escaped() {
		let html = tabs(
			"x",
			&[TabItem {
				label: "<i>a</i>",
				href: "/\"y",
				current: false,
			}],
		)
		.into_string();
		assert!(!html.contains("<i>"), "{html}");
		assert!(html.contains("href=\"/&quot;y\""), "{html}");
	}
}
