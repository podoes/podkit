//! Git providers (Infrastructure → Git providers): the team's GitHub Apps and its GitLab and Gitea servers.
//! Connect one once, then pick a repository from it when creating an application.
//!
//! This is an Operate surface: a card per provider with its menu, a card that connects each kind
//! not yet connected, and the repositories the applications clone through them. Everything secret is
//! write-only: a token travels in a signal once and is cleared; a GitHub App's private key never
//! reaches the browser at all (GitHub hands it to podkit's server). Nothing on this page is
//! derived from a stored credential.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, post};
use maud::{Markup, html};
use serde_json::json;
use time::OffsetDateTime;

use crate::components::{
	BannerKind, MENU_ITEM, MENU_ITEM_DANGER, Size, Status, Variant, banner, button_class,
	dropdown_menu, empty_state, icon, menu_label, menu_separator, state_mark, table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::pages::projects::cards::relative_time;
use crate::sse::js_string;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::git_providers::service::{self, ProviderView};
use podkit_core::git_providers::{Kind, UsedBy};
use podkit_core::ids::TeamId;
use podkit_core::state::AppState;

mod actions;
mod dialogs;
pub(super) mod picker;
#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/git-providers", get(page))
		.route(
			"/teams/{team_id}/git-providers/github/start",
			post(actions::github_start),
		)
		.route(
			"/teams/{team_id}/git-providers/gitlab",
			post(actions::connect_gitlab),
		)
		.route(
			"/teams/{team_id}/git-providers/gitea",
			post(actions::connect_gitea),
		)
		.route(
			"/teams/{team_id}/git-providers/bitbucket",
			post(actions::connect_bitbucket),
		)
		.route(
			"/teams/{team_id}/git-providers/{provider_id}/test",
			post(actions::test),
		)
		.route(
			"/teams/{team_id}/git-providers/{provider_id}/delete",
			post(actions::remove),
		)
		.route(
			"/teams/{team_id}/git-providers/{provider_id}/repos",
			get(picker::repos),
		)
		.route(
			"/teams/{team_id}/git-providers/{provider_id}/branches",
			get(picker::branches),
		)
		.route(
			"/git-providers/github/callback",
			get(actions::github_callback),
		)
		.route(
			"/git-providers/github/installed",
			get(actions::github_installed),
		)
}

fn providers_url(team: TeamId) -> String {
	format!("/teams/{team}/git-providers")
}

fn crumbs<'a>(ctx: &TeamCtx) -> Vec<Crumb<'a>> {
	vec![("Git providers", Some(providers_url(ctx.team.id)))]
}

/// The host of an address, for the table: the scheme and path add noise.
fn host_of(base_url: &str) -> String {
	url::Url::parse(base_url)
		.ok()
		.and_then(|u| {
			u.host_str().map(|h| {
				u.port()
					.map_or_else(|| h.to_owned(), |p| format!("{h}:{p}"))
			})
		})
		.unwrap_or_else(|| base_url.to_owned())
}

fn uses_text(p: &ProviderView) -> String {
	let names: Vec<&str> = p.used_by.iter().map(|u| u.name.as_str()).collect();
	names.join(", ")
}

fn used_by(ctx: &TeamCtx, p: &ProviderView) -> Markup {
	let base = format!("/teams/{}", ctx.team.id);
	html! {
		@if p.used_by.is_empty() {
			span class="text-muted-foreground" { "Not used" }
		} @else {
			span class="ui-key-uses" {
				"Used by "
				@for (i, app) in p.used_by.iter().enumerate() {
					@if i > 0 { ", " }
					a class="underline underline-offset-4" href={ (base) "/projects/" (app.project_id) "/apps/" (app.id) } { (app.name) }
				}
			}
		}
	}
}

fn row_menu(p: &ProviderView, can_test: bool, can_delete: bool, team: TeamId) -> Markup {
	let test = format!(
		"@post({})",
		js_string(&format!("{}/{}/test", providers_url(team), p.id))
	);
	let delete = format!(
		"$_p_id = {}; $_p_name = {}; $_p_uses = {}; $_delete_error = ''; el.commandForElement || document.getElementById('{}').showModal()",
		js_string(&p.id.0.to_string()),
		js_string(&p.name),
		js_string(&uses_text(p)),
		dialogs::DELETE,
	);
	html! {
		(dropdown_menu(
			&format!("provider-menu-{}", p.id),
			&button_class(Variant::Ghost, Size::Icon),
			&format!("Actions for {}", p.name),
			&icon("ellipsis"),
			&html! {
				(menu_label("Provider"))
				@if can_test {
					button type="button" class=(MENU_ITEM) "data-on:click"=(test) { (icon("circle-check")) "Test connection" }
				}
				@if let Some(install) = p.install_url() {
					a class=(MENU_ITEM) href=(install) target="_blank" rel="noopener noreferrer" {
						(icon("external-link")) "Install on GitHub"
					}
				}
				@if can_delete {
					(menu_separator())
					button type="button" class=(MENU_ITEM_DANGER) command="show-modal" commandfor=(dialogs::DELETE)
						aria-haspopup="dialog" "data-on:click"=(delete) { (icon("trash-2")) "Delete\u{2026}" }
				}
			},
		))
	}
}

fn tile() -> Markup {
	html! { span class="ui-pick-icon" aria-hidden="true" { (icon("git-branch")) } }
}

/// One card per connected provider: what it is, who uses it and its menu.
fn provider_card(ctx: &TeamCtx, p: &ProviderView, can_test: bool, can_delete: bool) -> Markup {
	let now = OffsetDateTime::now_utc();
	html! {
		li class="ui-card ui-gp" {
			div class="ui-gp-head" {
				(tile())
				div class="ui-row-main" {
					h2 class="ui-row-name" { (p.name) }
					p class="ui-row-sub" { (p.kind.label()) " · " (host_of(&p.base_url)) }
				}
				(state_mark(Status::Running, "Connected"))
				(row_menu(p, can_test, can_delete, ctx.team.id))
			}
			div class="ui-gp-foot" {
				span class="ui-gp-uses" { (used_by(ctx, p)) }
				span class="ui-infra-note" { "Added " (relative_time(p.created_at, now)) }
			}
		}
	}
}

/// The name of the service a kind connects to.
fn service_name(kind: Kind) -> &'static str {
	match kind {
		Kind::GithubApp => "GitHub",
		_ => kind.label(),
	}
}

/// A kind nothing is connected to yet, with the button that connects it.
fn connect_card(kind: Kind, dialog: &str, sub: &str) -> Markup {
	html! {
		li class="ui-card ui-gp" {
			div class="ui-gp-head" {
				(tile())
				div class="ui-row-main" {
					h2 class="ui-row-name" { (service_name(kind)) }
					p class="ui-row-sub" { (sub) }
				}
			}
			div class="ui-gp-foot" {
				span class="ui-infra-note" { "Not connected" }
				(dialogs::open_button(dialog, &button_class(Variant::Outline, Size::Sm), &html! {
					"Connect" span class="ui-visually-hidden" { " " (service_name(kind)) }
				}))
			}
		}
	}
}

const KINDS: [(Kind, &str, &str); 4] = [
	(Kind::GithubApp, dialogs::GITHUB, "GitHub App"),
	(Kind::Gitlab, dialogs::GITLAB, "gitlab.com or self-managed"),
	(Kind::Gitea, dialogs::GITEA, "Gitea or Forgejo"),
	(Kind::Bitbucket, dialogs::BITBUCKET, "Bitbucket Cloud"),
];

/// A repository by its address needs no provider: it is a choice when creating an application.
fn any_url_card(ctx: &TeamCtx) -> Markup {
	html! {
		li class="ui-card ui-gp" {
			div class="ui-gp-head" {
				(tile())
				div class="ui-row-main" {
					h2 class="ui-row-name" { "Any git URL" }
					p class="ui-row-sub" { "HTTPS, or SSH with a deploy key" }
				}
			}
			div class="ui-gp-foot" {
				span class="ui-infra-note" { "No connection needed" }
				a class=(button_class(Variant::Outline, Size::Sm)) href={ "/teams/" (ctx.team.id) "/projects" } {
					"Add" span class="ui-visually-hidden" { " an application from a git URL" }
				}
			}
		}
	}
}

/// The header's menu: connect one more of any kind.
fn add_menu() -> Markup {
	html! {
		(dropdown_menu(
			"add-provider-menu",
			&button_class(Variant::Default, Size::Md),
			"Add provider",
			&html! { (icon("plus")) "Add provider" },
			&html! {
				@for (kind, dialog, _) in KINDS {
					button type="button" class=(MENU_ITEM) command="show-modal" commandfor=(dialog)
						aria-haspopup="dialog" "data-on:click"={ "el.commandForElement || document.getElementById('" (dialog) "').showModal()" } {
						(service_name(kind))
					}
				}
			},
		))
	}
}

/// The repositories the applications clone through a provider, one row each.
fn repositories(ctx: &TeamCtx, providers: &[ProviderView]) -> Markup {
	let mut repos: BTreeMap<(&str, &str, i64), Vec<&UsedBy>> = BTreeMap::new();
	for p in providers {
		for app in &p.used_by {
			repos
				.entry((&app.repo, &p.name, p.id.0))
				.or_default()
				.push(app);
		}
	}
	let base = format!("/teams/{}", ctx.team.id);
	let rows: Vec<Vec<Markup>> = repos
		.iter()
		.map(|((repo, provider, _), apps)| {
			vec![
				html! { span class="ui-mono" { (repo) } },
				html! { (provider) },
				html! {
					@for (i, app) in apps.iter().enumerate() {
						@if i > 0 { ", " }
						a class="underline underline-offset-4" href={ (base) "/projects/" (app.project_id) "/apps/" (app.id) } { (app.name) }
					}
				},
			]
		})
		.collect();
	html! {
		@if !rows.is_empty() {
			section class="ui-card" aria-labelledby="repos-title" {
				div class="ui-card-h" { h2 id="repos-title" class="ui-card-title" { "Repositories in use" } }
				div class="ui-card-b" {
					(table("repo-list", "Repositories in use", &["Repository", "Provider", "Apps"], &rows))
				}
			}
		}
	}
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let providers = service::list(&s, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_create = ctx.perms.can(Action::Create, Resource::GitProvider);
	let can_update = ctx.perms.can(Action::Update, Resource::GitProvider);
	let can_delete = ctx.perms.can(Action::Delete, Resource::GitProvider);
	let public = s.config.public_url.is_some();

	let signals = json!({
		"gh_name": "", "gh_org": "", "gh_url": "",
		"gl_name": "", "gl_url": "", "gl_token": "",
		"ge_name": "", "ge_url": "", "ge_token": "",
		"bb_name": "", "bb_url": "", "bb_workspace": "", "bb_token": "",
		"_p_id": "", "_p_name": "", "_p_uses": "",
		"_gh_ready": false, "_error": "", "_delete_error": "",
	})
	.to_string();
	// Tokens never outlive the dialog they were typed in.
	let on_close =
		"$gl_token = ''; $ge_token = ''; $bb_token = ''; $_error = ''; $_gh_ready = false";

	let body = html! {
		div class="ui-page-body" data-signals=(signals) "data-on:close__capture"=(on_close) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Git providers" }
					p class="ui-lede" {
						"Connect where your code lives, then pick a repository when you create an application. Private repositories need no token or deploy key of their own."
					}
				}
				@if can_create {
					div class="ui-page-actions" { (add_menu()) }
				}
			}
			@if !public {
				(banner(
					BannerKind::Warning,
					Some("podkit has no public address."),
					"Browsers can still connect a provider, but GitHub, GitLab, Gitea and Bitbucket cannot call podkit, so a push will not deploy by itself. Deploy from an application's page, or set PUBLIC_URL to the address your providers can reach.",
					None,
				))
			}
			@if providers.is_empty() {
				(empty_state(
					"git-branch",
					"No git providers yet.",
					Some(if can_create {
						"Connect a GitHub App, a GitLab, a Gitea or a Bitbucket workspace. Applications then clone private repositories through it, and a push can deploy them."
					} else {
						"Ask someone who can manage git providers to connect one."
					}),
					None,
				))
			}
			@if can_create || !providers.is_empty() {
				ul class="ui-gp-grid" id=[(!providers.is_empty()).then_some("provider-list")] aria-label="Git providers" {
					@for p in &providers { (provider_card(&ctx, p, can_update, can_delete)) }
					@if can_create {
						@for (kind, dialog, sub) in KINDS {
							@if !providers.iter().any(|p| p.kind == kind) { (connect_card(kind, dialog, sub)) }
						}
						(any_url_card(&ctx))
					}
				}
			}
			(repositories(&ctx, &providers))
			@if can_create {
				(dialogs::github_dialog(ctx.team.id, public))
				(dialogs::token_dialog(ctx.team.id, Kind::Gitlab))
				(dialogs::token_dialog(ctx.team.id, Kind::Gitea))
				(dialogs::token_dialog(ctx.team.id, Kind::Bitbucket))
			}
			@if can_delete { (dialogs::delete_dialog(ctx.team.id)) }
		}
	};
	Ok(app_page(&ctx, "Git providers", &crumbs(&ctx), &body))
}
