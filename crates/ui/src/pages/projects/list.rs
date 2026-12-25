//! The projects grid: one card per project with its resource logos, environments, state and
//! last deploy, a filter and a sort over them, and the dialogs to create, rename and delete one.
//!
//! This is an Explore surface (a team browsing what it runs), so the page is the grid;
//! the single primary action is "New project".

use crate::fmt;
use std::fmt::Write as _;

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, SelectField};
use chadcn_components::icon as icons;
use chadcn_components::menu::Item;
use chadcn_components::search_field::SearchField;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use tower_cookies::Cookies;

use super::cards::{logo_row, relative_time};
use crate::components::{
	BannerKind, Tone, badge, banner, empty_state, glyph, menu_label, row_menu,
};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page, form_error};
use crate::pages::infrastructure::setup_url;
use crate::shell::view::resource_url;
use crate::sse::js_string;
use crate::{error, shell, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::nav::NavState;
use podkit_core::projects::overview::{self, ProjectCard, ResourceKind};
use podkit_core::projects::service;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/projects", get(list_page).post(create))
		.route("/teams/{team_id}/projects/grid", get(grid_fragment))
		.route("/teams/{team_id}/projects/rename", post(rename))
		.route("/teams/{team_id}/projects/delete", post(remove))
}

fn list_url(team: TeamId) -> String {
	format!("/teams/{team}/projects")
}

/// Where a project's card leads: its default environment, or the bare project URL (which
/// resolves to the same place) for a project that somehow has none.
fn project_href(team: TeamId, card: &ProjectCard) -> String {
	let base = format!("/teams/{team}/projects/{}", card.project.id);
	match &card.default_environment {
		Some(slug) => format!("{base}/{slug}"),
		None => base,
	}
}

fn crumbs<'a>(ctx: &TeamCtx) -> Vec<Crumb<'a>> {
	vec![("Projects", Some(list_url(ctx.team.id)))]
}

/// "3 resources · 1 failed": how many there are, then what is worth saying about them.
fn state_line(card: &ProjectCard) -> String {
	let n = card.logos.len();
	if n == 0 {
		return "No resources yet".to_owned();
	}
	let health = card.health;
	let mut line = fmt::count(n, "resource", "resources");
	if health.failed > 0 {
		let _ = write!(line, " · {} failed", health.failed);
	}
	if health.deploying > 0 {
		let _ = write!(line, " · {} deploying", health.deploying);
	}
	if health.failed == 0 && health.deploying == 0 {
		if health.running == n {
			line.push_str(if n == 1 {
				" · running"
			} else {
				" · all running"
			});
		} else if health.stopped == n {
			line.push_str(" · stopped");
		} else if health.running > 0 {
			let _ = write!(line, " · {} running", health.running);
		}
	}
	line
}

/// What the grid is narrowed and ordered by: the query string of a page load, or the signals
/// of a Datastar request.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct View {
	q: String,
	/// `name`, else the most recently deployed first.
	sort: String,
}

impl View {
	fn by_name(&self) -> bool {
		self.sort == "name"
	}

	/// The cards of `all` (which is in name order) this view shows, in its order.
	fn pick<'a>(&self, all: &'a [ProjectCard]) -> Vec<&'a ProjectCard> {
		let q = self.q.trim().to_lowercase();
		let mut shown: Vec<&ProjectCard> = all
			.iter()
			.filter(|c| c.project.name.to_lowercase().contains(&q) || c.project.slug.contains(&q))
			.collect();
		if !self.by_name() {
			shown.sort_by_key(|c| std::cmp::Reverse(c.last_deploy));
		}
		shown
	}
}

const RENAME_DIALOG: Id<'static> = Id::new("project-rename");
const DELETE_DIALOG: Id<'static> = Id::new("project-delete");
const CREATE_DIALOG: Id<'static> = Id::new("project-create");

fn card_menu(card: &ProjectCard, can_update: bool, can_delete: bool) -> Markup {
	if !can_update && !can_delete {
		return html! {};
	}
	let id = card.project.id.0;
	let menu_id = format!("project-menu-{id}");
	let label = format!("Actions for {}", card.project.name);
	html! {
		div class="ui-card-menu" {
			(row_menu(&menu_id, &label, &html! {
				(menu_label("Project"))
				@if can_update {
					(Item::button("Rename")
						.icon(glyph("pencil"))
						.opens(RENAME_DIALOG)
						.attr("data-id", id)
						.attr("data-name", &card.project.name)
						.attr("data-on:click", "$target = el.dataset.id; $name = el.dataset.name; $_error = ''; el.commandForElement || document.getElementById('project-rename').showModal()"))
				}
				@if can_delete {
					(Item::button("Delete")
						.danger()
						.icon(icons::TRASH)
						.opens(DELETE_DIALOG)
						.attr("data-id", id)
						.attr("data-slug", &card.project.slug)
						.attr("data-on:click", "$target = el.dataset.id; $targetSlug = el.dataset.slug; $confirm = ''; $_error = ''; el.commandForElement || document.getElementById('project-delete').showModal()"))
				}
			}))
		}
	}
}

fn project_card(
	ctx: &TeamCtx,
	card: &ProjectCard,
	now: OffsetDateTime,
	can_update: bool,
	can_delete: bool,
) -> Markup {
	let href = project_href(ctx.team.id, card);
	let failed = card.failed_at.filter(|_| card.health.failed > 0);
	let body = html! {
		div class="ui-proj-head" {
			div class="ui-proj-title" {
				h2 class="ui-proj-name" {
					a href=(href) class="ui-link-card-link" { (card.project.name) }
				}
				p class="ui-proj-slug" { (card.project.slug) }
			}
			(card_menu(card, can_update, can_delete))
		}
		@if !card.logos.is_empty() {
			(logo_row(&card.logos))
		}
		ul class="ui-proj-envs" aria-label="Environments" {
			@for environment in &card.environments {
				li {
					@if environment.preview {
						(badge(Tone::Neutral, &format!("preview · {}", environment.name)))
					} @else {
						(badge(Tone::Neutral, &environment.name))
					}
				}
			}
		}
		div class="ui-proj-foot" {
			span { (state_line(card)) }
			span {
				@if let Some(at) = failed {
					"Failed " (relative_time(at, now))
				} @else if let Some(at) = card.last_deploy {
					"Deployed " (relative_time(at, now))
				} @else {
					"Never deployed"
				}
			}
		}
	};
	Card::new()
		.flush()
		.class("ui-link-card ui-proj")
		.attr("role", "article")
		.attr("data-project", card.project.id)
		.body(body)
		.render()
}

fn grid_url(team: TeamId) -> String {
	format!("{}/grid", list_url(team))
}

/// The cards, or what says the filter found none: what typing and sorting re-render.
fn project_grid(ctx: &TeamCtx, all: &[ProjectCard], view: &View, now: OffsetDateTime) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Project);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Project);
	let shown = view.pick(all);
	let clear = format!("$q = ''; @get({})", js_string(&grid_url(ctx.team.id)));
	html! {
		div id="project-grid" {
			@if shown.is_empty() {
				(empty_state(
					"layout-grid",
					&format!("No projects match \u{201c}{}\u{201d}", view.q.trim()),
					Some(&format!(
						"Nothing in this team is called that. Clear the filter to see all {}.",
						fmt::count(all.len(), "project", "projects")
					)),
					Some(&Button::new("Clear filter").attr("data-on:click", &clear).render()),
				))
			} @else {
				div class="ui-proj-grid ui-reveal" {
					@for (i, card) in shown.iter().enumerate() {
						div class="ui-proj-cell" style=(format!("--i:{i}")) {
							(project_card(ctx, card, now, can_update, can_delete))
						}
					}
				}
			}
		}
	}
}

fn filter_bar(team: TeamId, view: &View) -> Markup {
	let get = format!("@get({})", js_string(&grid_url(team)));
	html! {
		form method="get" action=(list_url(team)) role="search" class="ui-res-filter"
			"data-on:submit"=(format!("evt.preventDefault(); {get}")) {
			(SearchField::new(Label("Filter projects"), "q")
				.value(&view.q)
				.placeholder("Filter projects")
				.attr("autocomplete", "off")
				.flag("data-bind:q")
				.attr("data-on:input__debounce.150ms", &get))
			div class="ui-proj-sort" {
				(SelectField::new(Label("Sort projects"), "sort")
					.id("project-sort")
					.option("recent", "Recently deployed")
					.option("name", "Name")
					.selected(if view.by_name() { "name" } else { "recent" })
					.flag("data-bind:sort")
					.attr("data-on:change", &get))
			}
			noscript { (Button::new("Filter").submit()) }
		}
	}
}

/// Failed resources named before the rest are only counted.
const NAMED: usize = 5;

/// What is broken in the team, over the projects: resources that failed, servers that do not
/// answer, and what Monitoring found. Nothing when all is well. It is read from what the
/// sidebar already knows, so the two never disagree and a role sees only what it may read.
fn attention(ctx: &TeamCtx) -> Markup {
	let failed: Vec<_> = ctx
		.nav
		.iter()
		.flat_map(|p| p.resources.iter().map(move |r| (p, r)))
		.filter(|(_, r)| r.state == NavState::Failed)
		.collect();
	let team = format!("/teams/{}", ctx.team.id);
	let away = ctx.agents.as_ref().map_or(0, |a| a.total - a.connected);
	let counted =
		|n: i64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
	let mut rest = Vec::new();
	if failed.len() > NAMED {
		let more = failed.len() - NAMED;
		rest.push((
			fmt::count(more, "more resource failed", "more resources failed"),
			None,
		));
	}
	if away > 0 {
		let text = counted(away, "server does not answer", "servers do not answer");
		rest.push((text, Some((format!("{team}/servers"), "Open servers"))));
	}
	if ctx.wrong.checks > 0 {
		let text = counted(
			ctx.wrong.checks,
			"uptime check is down",
			"uptime checks are down",
		);
		rest.push((text, Some((format!("{team}/uptime"), "Open uptime"))));
	}
	if ctx.wrong.jobs > 0 {
		let text = counted(
			ctx.wrong.jobs,
			"scheduled job failed",
			"scheduled jobs failed",
		);
		rest.push((text, Some((format!("{team}/cron"), "Open jobs"))));
	}
	html! {
		@if !failed.is_empty() || !rest.is_empty() {
			(attention_card(html! {
				h2 id="attention-title" class="cn-card-title" { "Needs attention" }
				ul {
					@for (project, resource) in failed.iter().take(NAMED) {
						@let url = resource_url(ctx, project, resource);
						li {
							span class="ui-dot ui-dot-danger" aria-hidden="true" {}
							p {
								b { (resource.name) } " failed "
								span class="ui-attn-where" { "in " (project.name) ", " (resource.environment_name) }
							}
							@if resource.kind == ResourceKind::Application {
								a class="ui-link" href={ (url) "/deployments" } { "See why" span class="ui-visually-hidden" { " " (resource.name) " failed" } }
							} @else {
								a class="ui-link" href=(url) { "Open" span class="ui-visually-hidden" { " " (resource.name) } }
							}
						}
					}
					@for (text, link) in &rest {
						li {
							span class="ui-dot ui-dot-danger" aria-hidden="true" {}
							p { (text) }
							@if let Some((href, label)) = link { a class="ui-link" href=(href) { (label) } }
						}
					}
				}
			}))
		}
	}
}

fn attention_card(body: Markup) -> Markup {
	Card::new()
		.flush()
		.class("ui-attn")
		.attr("role", "region")
		.attr("aria-labelledby", "attention-title")
		.body(body)
		.render()
}

async fn load_cards(s: &AppState, ctx: &TeamCtx) -> Result<Vec<ProjectCard>, Response> {
	overview::cards(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(ctx, &e))
}

/// The grid alone, for the filter and the sort.
async fn grid_fragment(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(view): ReadSignals<Option<View>>,
) -> Result<Response, Response> {
	let cards = load_cards(&s, &ctx).await?;
	let view = view.unwrap_or_default();
	let now = OffsetDateTime::now_utc();
	Ok(sse::patch(&project_grid(&ctx, &cards, &view, now)).into_response())
}

fn create_dialog(team: TeamId) -> Markup {
	let post = format!("evt.preventDefault(); @post('{}')", list_url(team));
	Dialog::new(CREATE_DIALOG, "New project")
		.description("A project groups the applications, databases and models that belong together.")
		.body(html! {
			form id="project-create-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				(Input::new(Label("Name"), "name")
					.id("project-name")
					.required()
					.autocomplete("off")
					.placeholder("e.g. Web shop")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:name")
					.attr("data-on:input", "$slug = $name.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 60)"))
				(Input::new(Label("Slug"), "slug")
					.id("project-slug")
					.required()
					.autocomplete("off")
					.placeholder("e.g. web-shop")
					.class("font-mono")
					.attr("maxlength", 60)
					.flag("data-bind:slug"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(CREATE_DIALOG))
			(submit_button("Create project", "Creating\u{2026}", "project-create-form"))
		})
		.render()
}

/// A dialog's button that sends the form `form`, saying `busy` while it does.
pub(super) fn submit_button(label: &str, busy: &str, form: &str) -> Markup {
	Button::new(label)
		.variant(Variant::Primary)
		.submit()
		.attr("form", form)
		.attr("data-busy-label", busy)
		.flag("data-indicator:_busy")
		.attr("data-attr:disabled", "$_busy")
		.render()
}

fn rename_dialog(team: TeamId) -> Markup {
	let post = format!("evt.preventDefault(); @post('{}/rename')", list_url(team));
	Dialog::new(RENAME_DIALOG, "Rename project")
		.description("The slug and the links to the project stay the same.")
		.body(html! {
			form id="project-rename-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				(Input::new(Label("Name"), "name")
					.id("project-new-name")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:name"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(RENAME_DIALOG))
			(submit_button("Save name", "Saving\u{2026}", "project-rename-form"))
		})
		.render()
}

fn delete_dialog(team: TeamId) -> Markup {
	let post = format!("evt.preventDefault(); @post('{}/delete')", list_url(team));
	Dialog::new(DELETE_DIALOG, "Delete project")
		.body(html! {
			form id="project-delete-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				p {
					"Only an empty project can be deleted: remove its applications, databases, models and stacks first. Type "
					strong class="font-mono" "data-text"="$targetSlug" {}
					" to confirm."
				}
				(Input::new(Label("Project slug"), "confirm")
					.autocomplete("off")
					.flag("data-bind:confirm"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(DELETE_DIALOG).flag("autofocus"))
			(Button::new("Delete project")
				.variant(Variant::Danger)
				.submit()
				.attr("form", "project-delete-form")
				.attr("data-busy-label", "Deleting\u{2026}")
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", "$_busy"))
		})
		.render()
}

async fn list_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(view): Query<View>,
) -> Result<Markup, Response> {
	let cards = load_cards(&s, &ctx).await?;
	let can_create = ctx.perms.can(Action::Create, Resource::Project);
	let can_update = ctx.perms.can(Action::Update, Resource::Project);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Project);
	let now = OffsetDateTime::now_utc();

	let new_button = Button::new("New project")
		.variant(Variant::Primary)
		.icon(icons::PLUS)
		.opens(CREATE_DIALOG)
		.render();
	// A team with no project yet is on its first run: point it at the guided setup, until it
	// is finished or dismissed.
	let first_run = if cards.is_empty() {
		podkit_core::infrastructure::service::setup(&s, ctx.user.id, ctx.team.id)
			.await
			.ok()
			.filter(podkit_core::infrastructure::service::SetupView::shown)
	} else {
		None
	};
	let signals = json!({
		"name": "", "slug": "", "target": "", "targetName": "", "targetSlug": "", "confirm": "",
		"_error": "",
		"q": view.q,
		"sort": if view.by_name() { "name" } else { "recent" },
	});
	let body = html! {
		div class="ui-wide ui-proj-page" data-signals=(signals.to_string()) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Projects" }
					p class="ui-lede" { "Each project holds environments, and each environment its apps, databases, models and volumes." }
				}
				@if can_create {
					div class="ui-page-actions" {
						(Button::link("Import", &format!("/teams/{}/import", ctx.team.id))
							.icon(glyph("download")))
						(new_button)
					}
				}
			}
			@if cards.is_empty() {
				@if let Some(setup) = &first_run {
					(banner(
						BannerKind::Info,
						Some("First time here?"),
						&format!("The guided setup takes you from a bare host to a first deploy. {} of {} steps are done.", setup.done_count(), setup.steps.len()),
						Some(&Button::link("Open the setup", &setup_url(ctx.team.id)).size(Size::Small).render()),
					))
				}
				(empty_state(
					"folder",
					"No projects yet",
					Some("Create a project, then add an application, a database or a model to it."),
					can_create.then_some(&new_button),
				))
			} @else {
				(attention(&ctx))
				(filter_bar(ctx.team.id, &view))
				(project_grid(&ctx, &cards, &view, now))
			}
			@if can_create { (create_dialog(ctx.team.id)) }
			@if can_update { (rename_dialog(ctx.team.id)) }
			@if can_delete { (delete_dialog(ctx.team.id)) }
		}
	};
	Ok(app_page(&ctx, "Projects", &crumbs(&ctx), &body))
}

#[derive(Deserialize)]
struct CreateSignals {
	name: String,
	slug: String,
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<CreateSignals>,
) -> Response {
	match service::create(&s.db, ctx.user.id, ctx.team.id, &sig.name, &sig.slug).await {
		Ok(project) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("Created {}.", project.name),
			);
			sse::redirect(&format!("/teams/{}/projects/{}", ctx.team.id, project.id))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct RenameSignals {
	target: String,
	name: String,
}

async fn rename(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<RenameSignals>,
) -> Response {
	let Ok(id) = sig.target.parse::<i64>().map(ProjectId) else {
		return sse::error("Pick a project to rename.").into_response();
	};
	match overview::rename(&s.db, ctx.user.id, ctx.team.id, id, &sig.name).await {
		Ok(project) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("Renamed to {}.", project.name),
			);
			sse::redirect(&list_url(ctx.team.id)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct DeleteSignals {
	target: String,
	confirm: String,
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<DeleteSignals>,
) -> Response {
	let Ok(id) = sig.target.parse::<i64>().map(ProjectId) else {
		return sse::error("Pick a project to delete.").into_response();
	};
	let result = async {
		// The slug is checked after a read so a mistyped slug never reaches the delete;
		// `remove` still authorizes the delete itself.
		let found = service::find(&s.db, ctx.user.id, ctx.team.id, id).await?;
		if sig.confirm != found.slug {
			return Ok(None);
		}
		Ok::<_, ServerError>(Some(
			service::remove(&s, ctx.user.id, ctx.team.id, id).await?,
		))
	}
	.await;
	match result {
		Ok(Some(project)) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("Deleted {}.", project.name),
			);
			sse::redirect(&list_url(ctx.team.id)).into_response()
		}
		Ok(None) => {
			sse::error("The slug doesn't match. Type it exactly to confirm.").into_response()
		}
		Err(e) => error::action(&e),
	}
}
