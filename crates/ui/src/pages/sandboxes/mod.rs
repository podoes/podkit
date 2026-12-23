//! Sandboxes: short-lived containers for code nobody trusts. Designed, with no backend yet, so
//! the list is empty by construction and a single sandbox is shown as a preview of its layout.

use axum::Router;
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::soon;
use crate::components::{
	BUTTON_DANGER, INPUT, LABEL, SELECT, Size, Variant, button_class, icon, later_controls,
	later_notice, later_table, page_head, radio_card, radio_cards,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::state::AppState;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/sandboxes", get(list_page))
		.route("/teams/{team_id}/sandboxes/preview", get(preview_page))
}

/// The sidebar offers Sandboxes to whoever may read projects, and the pages ask the same.
fn allow(ctx: &TeamCtx) -> Result<(), Response> {
	if ctx.perms.can(Action::Read, Resource::Project) {
		Ok(())
	} else {
		Err(error::page(ctx, &ServerError::Forbidden))
	}
}

fn url(ctx: &TeamCtx) -> String {
	format!("/teams/{}/sandboxes", ctx.team.id)
}

fn new_form() -> Markup {
	html! {
		div class="ui-later-row" {
			label class=(LABEL) {
				"Image"
				input class={ (INPUT) " font-mono" } type="text" placeholder="An image reference";
			}
			label class=(LABEL) {
				"Lifetime"
				select class=(SELECT) {
					button type="button" { selectedcontent {} }
					option { "Chosen when you start one" }
				}
			}
			label class=(LABEL) {
				"Size"
				select class=(SELECT) {
					button type="button" { selectedcontent {} }
					option { "CPU and memory" }
				}
			}
		}
		(radio_cards("Network", &html! {
			(radio_card("network", "none", "No network", Some("Can't reach anything."), true, None))
			(radio_card("network", "registries", "Package registries only", Some("Enough to install dependencies."), false, None))
			(radio_card("network", "all", "Full egress", Some("Anything on the internet."), false, None))
		}))
		label class=(LABEL) {
			"Files to copy in"
			input class=(INPUT) type="file" multiple;
		}
		div class="ui-later-foot" {
			button type="button" class=(button_class(Variant::Default, Size::Md)) { "Start sandbox" }
		}
	}
}

async fn list_page(ctx: TeamCtx) -> Result<Markup, Response> {
	allow(&ctx)?;
	let body = html! {
		div class="ui-wide ui-later-page" {
			(page_head(
				"Sandboxes",
				Some("Short-lived containers for code you don't trust: something an AI wrote, a script from an issue. No network by default, gone when time runs out."),
				None,
			))
			(later_notice(
				"You will start sandboxes here, or let an MCP client start them, and see each one's output, files and time left.",
				Some(&html! { "run untrusted code outside podkit; an application or a scheduled job here has no sandbox isolation." }),
			))
			(soon::section("Sandboxes", None, &later_table(
				"Sandboxes",
				&["Sandbox", "Image", "Started by", "Network", "Time left", "Status"],
				"No sandboxes. None can be started yet.",
			)))
			(soon::section("New sandbox", None, &later_controls("new-sandbox", &new_form())))
			p { a href={ (url(&ctx)) "/preview" } { "See the layout of a sandbox's page" } }
		}
	};
	Ok(app_page(&ctx, "Sandboxes", &[("Sandboxes", None)], &body))
}

async fn preview_page(ctx: TeamCtx) -> Result<Markup, Response> {
	allow(&ctx)?;
	let actions = later_controls(
		"sandbox-actions",
		&html! {
			button type="button" class=(button_class(Variant::Outline, Size::Md)) { (icon("clock")) "Add 30 min" }
			button type="button" class=(BUTTON_DANGER) { (icon("square")) "Stop now" }
		},
	);
	let run = html! {
		div class="ui-later-term" { "The output of your commands will appear here." }
		(later_controls("sandbox-run", &html! {
			div class="ui-later-inline" {
				input class={ (INPUT) " font-mono" } type="text" aria-label="Command" placeholder="A command to run";
				button type="button" class=(button_class(Variant::Default, Size::Md)) { (icon("play")) "Run" }
			}
		}))
	};
	let files = html! {
		(later_table("Files", &["File", "Size", "Download"], "No files."))
		(later_controls("sandbox-files", &html! {
			div class="ui-later-inline ui-later-inline-wrap" {
				button type="button" class=(button_class(Variant::Outline, Size::Md)) { (icon("upload")) "Upload files" }
				button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Copy out to a volume" }
			}
		}))
	};
	let body = html! {
		div class="ui-wide ui-later-page" {
			(soon::head(
				&icon("terminal"),
				"Layout preview",
				"A sandbox's page",
				&html! { "No sandbox exists. This is how one will look." },
				Some(&actions),
			))
			(later_notice(
				"A sandbox's page will run commands in it, list its files and record who did what, with its time left beside the name.",
				None,
			))
			p { a href=(url(&ctx)) { "Back to Sandboxes" } }
			div class="ui-grid-main" {
				(soon::section("Run a command", None, &run))
				(soon::section("Files", None, &files))
			}
			(soon::section("Activity", None, &later_table("Activity", &["When", "Who", "What"], "Nothing has happened.")))
		}
	};
	let crumbs = [("Sandboxes", Some(url(&ctx))), ("Preview", None)];
	Ok(app_page(&ctx, "Sandbox preview", &crumbs, &body))
}
