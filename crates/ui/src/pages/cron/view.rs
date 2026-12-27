//! A task's page: what it runs and when, Pause and Delete, the settings behind a save bar,
//! the run history and the log of the selected run.

use crate::act;
use crate::error::Fail;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use chadcn::{Attributes, Id};
use chadcn_components::button::Button;
use chadcn_components::card::Card;
use chadcn_components::icon;
use chadcn_components::key_value::{KeyValue, Layout};
use datastar::axum::ReadSignals;
use maud::Render;
use maud::{Markup, html};
use serde::Deserialize;

use super::form::{self, FIELDS, Signals};
use super::{cron_url, runs, target};
use crate::components::{Confirm, glyph, save_bar, save_bar_saved};
use crate::extract::TeamCtx;
use crate::layout::{Page, crumbs};
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::cron::service::{self, TaskView};
use podkit_core::ids::{CronRunId, CronTaskId, ProjectId, TeamId};
use podkit_core::projects;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	let task = "/teams/{team_id}/projects/{project_id}/cron/{task_id}";
	Router::new()
		.route(task, get(page).post(save))
		.route(&format!("{task}/pause"), post(pause))
		.route(&format!("{task}/resume"), post(resume))
		.route(&format!("{task}/delete"), post(delete))
}

#[derive(Deserialize)]
struct PageQuery {
	run: Option<i64>,
}

const DELETE_DIALOG: Id<'static> = Id::new("delete-cron-dialog");

fn facts(view: &TaskView) -> Markup {
	let t = &view.task;
	html! {
		(KeyValue::new()
			.layout(Layout::Beside)
			.row("Runs in", html! { (target(view)) })
			.row("Command", html! { code { (t.command) } })
			.row("Schedule", html! { code { (t.schedule) } " " (t.timezone) })
			.row("Timeout", html! { (service::duration(t.timeout_s.unsigned_abs().into())) })
			.row("Overlapping runs", html! { (t.concurrency.label()) })
			.row("Retries", html! {
				(t.max_retries)
				@if t.max_retries > 0 { ", first after " (service::duration(t.retry_backoff_s.unsigned_abs().into())) }
			}))
	}
}

fn delete_dialog(ctx: &TeamCtx, project: ProjectId, view: &TaskView) -> Markup {
	let action = act::post(&format!(
		"{}/delete",
		super::task_url(ctx.team.id, project, view.task.id)
	));
	Confirm::new(
		DELETE_DIALOG.as_str(),
		"Delete this task?",
		"Delete task",
		action,
	)
	.description("A run that is going is cancelled. The history and its logs go with it.")
	.body(html! { p { "Delete " strong class="break-all" { (view.task.name) } "?" } })
	.quiet()
	.render()
}

/// The page of a task; `selected` is the run whose log is shown.
async fn task_page(
	s: &AppState,
	ctx: &TeamCtx,
	project: &projects::Project,
	view: &TaskView,
	selected: Option<CronRunId>,
) -> Result<Markup, podkit_core::error::ServerError> {
	let task = &view.task;
	let history = runs::history(s, ctx, project.id, task.id).await?;
	let chosen = history
		.iter()
		.find(|r| Some(r.id) == selected && r.job_id.is_some())
		.or_else(|| history.iter().find(|r| r.job_id.is_some()));
	let can_update = ctx.perms.can(Action::Update, Resource::Cron);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Cron);
	let base = super::task_url(ctx.team.id, project.id, task.id);
	let toggle = act::post(&format!(
		"{base}/{}",
		if task.enabled { "pause" } else { "resume" }
	));
	let signals = form::seed(
		Some(task),
		task.kind,
		task.environment_id,
		task.application_id,
	)
	.to_string();
	let runs_preview = form::upcoming(&task.schedule, &task.timezone);
	let kind = task.kind;
	let settings = if can_update {
		let choices = form::choices(s, ctx, project.id, task.environment_id).await?;
		let save = act::submit(&base);
		let preview = act::post(&format!(
			"{}/preview",
			super::cron_url(ctx.team.id, project.id)
		));
		html! {
			form id="cron-settings" class="flex flex-col gap-6" method="post" "data-on:submit"=(save) "data-on:chadcn:discard__debounce.100ms"=(preview) aria-label="Task settings" {
				(Card::new()
					.flush()
					.title("Settings")
					.description("Saved changes apply from the next run.")
					.body(form::fields(&form::Layout { ctx, project: project.id, kind, locked_app: true, choices: &choices, runs: &runs_preview, schedule: &task.schedule, timezone: &task.timezone, editing: true })))
				(save_bar(&FIELDS))
			}
		}
	} else {
		Card::new()
			.flush()
			.title("Settings")
			.body(html! {
				(facts(view))
				(form::hint(&runs_preview, &task.timezone))
			})
			.render()
	};
	let actions = html! {
		@if can_update {
			(Button::new(if task.enabled { "Pause" } else { "Resume" })
				.icon(glyph(if task.enabled { "pause" } else { "play" }))
				.attr("data-on:click", &toggle))
		}
		@if can_delete {
			(Button::new("Delete").icon(icon::TRASH).opens(DELETE_DIALOG))
		}
	};
	let content = html! {
			(runs::section(ctx, project.id, task, &history, chosen.map(|r| r.id)))
			@if let Some(run) = chosen { (runs::log_card(ctx, project.id, task, run)) }
			(settings)
			@if can_delete { (delete_dialog(ctx, project.id, view)) }
	};
	Ok(Page::new(&task.name)
		.eyebrow(html! { (project.name) " \u{b7} " (kind.label()) })
		.description(html! { code { (task.command) } })
		.actions(actions)
		.crumbs(crumbs(
			ctx,
			project,
			[
				("Scheduled tasks", Some(cron_url(ctx.team.id, project.id))),
				(task.name.as_str(), None),
			],
		))
		.class("ui-wide ui-page-body")
		.signals(signals)
		.body(content)
		.render(ctx))
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
	Query(q): Query<PageQuery>,
) -> Result<Markup, Response> {
	let fail = |e| error::page(&ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let view = service::get(&s.db, ctx.user.id, ctx.team.id, project.id, task)
		.await
		.map_err(fail)?;
	let selected = q.run.filter(|r| *r > 0).map(CronRunId);
	task_page(&s, &ctx, &project, &view, selected)
		.await
		.map_err(fail)
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let current = service::get(&s.db, ctx.user.id, ctx.team.id, project, task).await?;
	let input = sig.update_input(&current.task)?;
	let saved = service::update(&s.db, ctx.user.id, ctx.team.id, project, task, input).await?;
	let runs = form::upcoming(&saved.schedule, &saved.timezone);
	Ok(sse::patch(&form::hint(&runs, &saved.timezone))
		.and(sse::error(""))
		.and(sse::toast("Task saved"))
		.and(save_bar_saved()))
}

async fn set_enabled(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	task: CronTaskId,
	on: bool,
) -> Result<Events, Fail> {
	service::set_enabled(&s.db, ctx.user.id, ctx.team.id, project, task, on)
		.await
		.map_err(Fail::toast)?;
	Ok(sse::redirect(&super::task_url(ctx.team.id, project, task)))
}

async fn pause(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
) -> Result<Events, Fail> {
	set_enabled(&s, &ctx, project, task, false).await
}

async fn resume(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
) -> Result<Events, Fail> {
	set_enabled(&s, &ctx, project, task, true).await
}

async fn delete(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
) -> Result<Events, Fail> {
	service::remove(&s, ctx.user.id, ctx.team.id, project, task)
		.await
		.map_err(Fail::toast)?;
	Ok(sse::redirect(&cron_url(ctx.team.id, project)))
}
