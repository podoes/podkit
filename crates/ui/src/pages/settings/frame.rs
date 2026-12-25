//! The settings pages share one frame: a page head over the page's cards. The list of
//! settings pages is the sidebar's (`shell::nav::settings_groups`). Pages of other areas that
//! sit among them (Hugging Face, Cloudflare, notifications) only use the frame.

use maud::{Markup, html};

use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};

/// The inside of a settings page: the head of the page the request is on, then `content`.
pub fn settings_body(ctx: &TeamCtx, content: &Markup) -> Markup {
	let (title, lede) = head(ctx);
	settings_body_with(title, &lede, None, content)
}

/// [`settings_body`] with its own head: the page's one `<h1>`, a line under it and the page's
/// main actions.
pub fn settings_body_with(
	title: &str,
	lede: &str,
	actions: Option<&Markup>,
	content: &Markup,
) -> Markup {
	html! {
		header class="ui-page-head" {
			div class="ui-page-title" {
				h1 { (title) }
				p class="ui-lede" { (lede) }
			}
			@if let Some(actions) = actions { div class="ui-page-actions" { (actions) } }
		}
		div class="ui-settings-main" { (content) }
	}
}

/// The heading and lede of the settings page the request is on. Sub-pages (a role, a
/// provider, a person) keep the head of the page they are under.
pub fn head(ctx: &TeamCtx) -> (&'static str, String) {
	let page = crate::shell::nav::location(ctx)
		.and_then(|(href, _)| href.split_once("/teams/").map(|(_, rest)| rest.to_owned()))
		.and_then(|rest| rest.split_once('/').map(|(_, page)| page.to_owned()))
		.unwrap_or_default();
	let team = &ctx.team.name;
	let (title, lede) = match page.as_str() {
		"members" => {
			return (
				"Members",
				format!("Who can use {team}, and what they can do."),
			);
		}
		"settings/roles" => ("Roles", "What each role lets a member do."),
		"settings/registration" => (
			"Registration",
			"Who may create an account on this podkit, and the settings of the whole instance.",
		),
		"settings/authentication" => (
			"Single sign-on",
			"Sign in through your identity provider, and ask members for a second step.",
		),
		"settings/api-tokens" => (
			"API tokens",
			"For scripts and CI. A token is shown once and stored hashed.",
		),
		"settings/policies" => {
			return (
				"Policies",
				format!(
					"Rules every project in {team} follows. Instance rules come from the podkit admin and can't be loosened here."
				),
			);
		}
		"settings/secret-providers" => (
			"Secret providers",
			"Keep secrets in Vault, OpenBao or Infisical; variables reference them and podkit fetches them at deploy.",
		),
		"volume-sources" => (
			"Volume sources",
			"Storage an admin registers once. Teams pick a source and a subpath when they make a volume.",
		),
		"settings/shared-variables" => (
			"Shared variables",
			"Variables every project of the team can use.",
		),
		"settings/usage" => (
			"Usage & limits",
			"What the team reserves, and the most it may reserve.",
		),
		"models/settings" => (
			"Hugging Face token",
			"For gated models and higher download limits.",
		),
		"cloudflare" => (
			"Cloudflare",
			"Serve domains through a Cloudflare Tunnel from servers with no open ports. Turn a tunnel on in a server's settings, then pick it for a domain.",
		),
		"settings/tailscale" => ("Tailscale", "Put applications on your tailnet."),
		"settings/builds" => ("Builds", "Where images are built and with how much."),
		"settings/import" => (
			"Import",
			"Bring apps over from another platform. Nothing changes there; podkit only reads it.",
		),
		"settings/administration" => (
			"Administration",
			"Instance admin. Only the administrator of this podkit sees this page.",
		),
		"account" => (
			"Profile",
			"How you appear to the people you share a team with.",
		),
		"account/security" => ("Sign-in and security", "How you sign in to podkit."),
		"settings/appearance" => ("Appearance", "How podkit looks in this browser."),
		"settings" => ("Team settings", ""),
		_ => ("Settings", ""),
	};
	(title, lede.to_owned())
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
