use chadcn_components::empty_state::EmptyState;
use maud::{Markup, Render, html};

use super::icon::icon_with;

pub fn empty_state(
	icon_name: &str,
	title: &str,
	description: Option<&str>,
	action: Option<&Markup>,
) -> Markup {
	let mut empty = EmptyState::new(title)
		.page_level()
		.mark(icon_with(icon_name, ""));
	if let Some(description) = description {
		empty = empty.description(description);
	}
	if let Some(action) = action {
		empty = empty.action(html! { div class="ui-empty-act" { (action) } });
	}
	empty.render()
}
