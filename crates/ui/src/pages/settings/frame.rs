//! The settings pages share one frame: a page head over the page's cards. The list of
//! settings pages is the sidebar's (`shell::nav::settings_groups`). Members and the Hugging
//! Face token keep their own modules and routes; they only use the frame.

use maud::{Markup, html};

use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};

/// The inside of a settings page: the head and `content`. The sections are in the sidebar
/// (`shell`). The page's one `<h1>` is "Settings"; each card names itself with an `<h2>`.
pub fn settings_body(ctx: &TeamCtx, content: &Markup) -> Markup {
	html! {
		header class="ui-page-head" {
			div class="ui-page-title" {
				p class="ui-eyebrow" { "Team" }
				h1 { "Settings" }
				p class="ui-lede" { "Team " (ctx.team.name) " · manage who can deploy, view and administer" }
			}
		}
		div class="ui-settings-main" { (content) }
	}
}

/// The breadcrumbs of a settings page: Settings, then the page (none for the team page).
pub fn settings_crumbs<'a>(ctx: &TeamCtx, title: &'a str) -> Vec<Crumb<'a>> {
	if title == "Team" {
		vec![("Settings", None)]
	} else {
		vec![
			("Settings", Some(format!("/teams/{}/settings", ctx.team.id))),
			(title, None),
		]
	}
}

/// A settings page: the frame around `content`, with its breadcrumbs.
pub fn settings_page(ctx: &TeamCtx, title: &str, content: &Markup) -> Markup {
	app_page(
		ctx,
		title,
		&settings_crumbs(ctx, title),
		&settings_body(ctx, content),
	)
}
