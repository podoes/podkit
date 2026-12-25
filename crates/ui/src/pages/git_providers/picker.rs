//! The repository picker of the create-application page: a provider, a repository found by a
//! server-side search, and a branch. The search box asks podkit, which asks the provider; the
//! answer is a patch that replaces the result list. Nothing here holds a credential.

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::field::{Input, InputKind, SelectField};
use maud::{Markup, Render, html};
use serde::Deserialize;

use crate::components::{Tone, badge, icon};
use crate::error;
use crate::extract::TeamCtx;
use crate::sse::{self, js_string};
use podkit_core::git_providers::api::{Repo, RepoPage};
use podkit_core::git_providers::service::{self, ProviderView};
use podkit_core::ids::{GitProviderId, TeamId};
use podkit_core::state::AppState;

/// The id of the element the repository results replace.
pub(in crate::pages) const RESULTS: &str = "repo-results";
/// The id of the branch suggestions.
pub(in crate::pages) const BRANCHES: &str = "branch-list";

fn base(team: TeamId) -> String {
	format!("/teams/{team}/git-providers")
}

/// The address the search box asks, built in the browser from the chosen provider.
fn repos_expr(team: TeamId, page: &str) -> String {
	format!(
		"@get({} + $git_provider_id + '/repos?q=' + encodeURIComponent($_repo_q) + '&page=' + {page})",
		js_string(&format!("{}/", base(team)))
	)
}

/// Provider, repository and branch, for the "Git provider" source of a new application.
pub(in crate::pages) fn provider_source_fields(team: TeamId, providers: &[ProviderView]) -> Markup {
	if providers.is_empty() {
		return html! {
			p class="text-sm text-muted-foreground" {
				"No git provider is connected yet. "
				a class="underline underline-offset-4" href=(base(team)) { "Connect one" }
				", or use a repository URL."
			}
		};
	}
	let first_page = repos_expr(team, "1");
	let on_provider = format!("$git_repo = ''; $_repo_q = ''; {first_page}");
	let choices: Vec<(String, String)> = providers
		.iter()
		.map(|p| {
			(
				p.id.0.to_string(),
				format!("{} \u{b7} {}", p.name, p.kind.label()),
			)
		})
		.collect();
	let provider = choices.iter().fold(
		SelectField::new(Label("Git provider"), "git-provider")
			.required()
			.option("", "Choose a provider\u{2026}")
			.flag("data-bind:git_provider_id")
			.attr("data-on:change", &on_provider),
		|select, (value, text)| select.option(value, text),
	);
	html! {
		(provider)
		div class="flex flex-col gap-2" "data-show"="$git_provider_id !== ''" style="display: none" {
			div "data-show"="$git_repo === ''" {
				(Input::new(Label("Repository"), "repo-q")
					.kind(InputKind::Search)
					.autocomplete("off")
					.placeholder("Search repositories\u{2026}")
					.help("The provider searches; podkit shows what its credentials can see.")
					.attr("spellcheck", "false")
					.attr("autocapitalize", "off")
					.attr("role", "combobox")
					.attr("aria-controls", RESULTS)
					.attr("aria-expanded", "true")
					.flag("data-bind:_repo_q")
					.attr("data-on:input__debounce.250ms", &first_page))
			}
			div id=(RESULTS) class="ui-repo-results" "data-show"="$git_repo === ''" {}
			div class="flex flex-col gap-2" "data-show"="$git_repo !== ''" style="display: none" {
				span class="text-sm font-medium" { "Repository" }
				div class="ui-repo-chosen" {
					(icon("git-branch"))
					code class="font-mono break-all" "data-text"="$git_repo" {}
					(Button::new("Change")
						.variant(Variant::Ghost)
						.size(Size::Small)
						.attr("data-on:click", "$git_repo = ''; $_repo_q = ''"))
				}
			}
		}
		div "data-show"="$git_repo !== ''" style="display: none" {
			(Input::new(Label("Branch, tag or ref"), "git-ref")
				.placeholder("main")
				.autocomplete("off")
				.help("Pick a branch from the list or type a tag. A push to this branch deploys the application.")
				.class("font-mono")
				.attr("list", BRANCHES)
				.attr("spellcheck", "false")
				.flag("data-bind:git_ref"))
			datalist id=(BRANCHES) {}
		}
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct RepoQuery {
	q: String,
	page: Option<u32>,
}

fn repo_item(team: TeamId, repo: &Repo) -> Markup {
	// Choosing a repository makes its default branch the ref and asks for its other branches.
	let pick = format!(
		"$git_repo = {}; $git_ref = {}; @get({} + $git_provider_id + '/branches?repo=' + encodeURIComponent($git_repo))",
		js_string(&repo.full_name),
		js_string(&repo.default_branch),
		js_string(&format!("{}/", base(team)))
	);
	html! {
		li {
			button type="button" class="ui-repo-item" role="option" "data-on:click"=(pick) {
				span class="ui-repo-name" { (repo.full_name) }
				(badge(Tone::Neutral, if repo.private { "Private" } else { "Public" }))
			}
		}
	}
}

fn pager(label: &str, off: bool, get: &str) -> Markup {
	Button::new(label)
		.variant(Variant::Ghost)
		.size(Size::Small)
		.disabled(off)
		.attr("data-on:click", get)
		.render()
}

/// The result list for one page, with previous and next when there are more.
pub(super) fn results(team: TeamId, page: u32, found: &RepoPage) -> Markup {
	html! {
		div id=(RESULTS) class="ui-repo-results" "data-show"="$git_repo === ''" {
			@if found.repos.is_empty() {
				p class="ui-repo-empty" { "No repository matches." }
			} @else {
				ul class="ui-repo-list" role="listbox" aria-label="Repositories" {
					@for repo in &found.repos { (repo_item(team, repo)) }
				}
			}
			@if page > 1 || found.next_page.is_some() {
				div class="ui-repo-pager" {
					(pager("Previous", page <= 1, &repos_expr(team, &(page.saturating_sub(1)).to_string())))
					span { "Page " (page) }
					(pager("Next", found.next_page.is_none(), &repos_expr(team, &(page + 1).to_string())))
				}
			}
		}
	}
}

fn results_error(message: &str) -> Markup {
	html! {
		div id=(RESULTS) class="ui-repo-results" "data-show"="$git_repo === ''" {
			p class="ui-repo-empty text-destructive" role="alert" { (message) }
		}
	}
}

/// `GET .../{provider}/repos?q=&page=`: one page of search results as a patch.
pub(super) async fn repos(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, GitProviderId)>,
	Query(q): Query<RepoQuery>,
) -> Response {
	let page = q.page.unwrap_or(1).max(1);
	match service::repos(&s, ctx.user.id, ctx.team.id, id, &q.q, page).await {
		Ok(found) => sse::patch(&results(ctx.team.id, page, &found)).into_response(),
		Err(e) => sse::patch(&results_error(&error::message(&e))).into_response(),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct BranchQuery {
	repo: String,
}

/// `GET .../{provider}/branches?repo=`: the branch suggestions of one repository.
pub(super) async fn branches(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, GitProviderId)>,
	Query(q): Query<BranchQuery>,
) -> Response {
	let names = service::branches(&s, ctx.user.id, ctx.team.id, id, &q.repo)
		.await
		.unwrap_or_default();
	sse::patch(&html! {
		datalist id=(BRANCHES) {
			@for name in &names { option value=(name) {} }
		}
	})
	.into_response()
}
