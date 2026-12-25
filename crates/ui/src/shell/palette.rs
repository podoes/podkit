//! The command palette: chadcn's `command_menu`, the header's search button and the window.
//!
//! Ctrl/⌘-K or the button opens it. Typing sends the text to `GET /teams/{team}/search?q=`
//! (debounced) and the answer, a Datastar patch, replaces the results.

use chadcn::{Attributes, Id, Label};
use chadcn_components::command_menu::CommandMenu;
use maud::{Markup, Render};

use crate::extract::TeamCtx;
use crate::pages::search::{MENU, results};

pub fn menu(ctx: &TeamCtx) -> Markup {
	let on_input = format!(
		"@get('/teams/{}/search?q=' + encodeURIComponent(el.value))",
		ctx.team.id
	);
	results(ctx, |results| {
		CommandMenu::new(Id::new(MENU), Label("Search apps, logs, settings"))
			.input_label("Search projects, resources, pages and actions")
			.placeholder("Search projects, resources and actions…")
			.window_label("Search")
			.close_label("Close search")
			.results(results)
			.attr("data-on:input__debounce.150ms", &on_input)
			.render()
	})
}
