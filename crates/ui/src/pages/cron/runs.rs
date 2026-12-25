//! A task's run history: the table (polled while a run is going), Run now, Cancel and the
//! log of one run.

use crate::act;
use crate::error::Fail;
use crate::fmt;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::Attributes;
use chadcn_components::button::{Button, Size};
use chadcn_components::card::Card;
use maud::{Markup, Render, html};

use super::{run_dot, took};
use crate::components::{empty_state, glyph, log_viewer_titled, table};
use crate::extract::TeamCtx;
use crate::live::job_log;
use crate::status::poll;
use crate::{error, sse};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::cron::service;
use podkit_core::cron::{CronRun, CronTask, RunStatus};
use podkit_core::error::ServerError;
use podkit_core::ids::{CronRunId, CronTaskId, ProjectId, TeamId};
use podkit_core::state::AppState;

const TASK: &str = "/teams/{team_id}/projects/{project_id}/cron/{task_id}";

pub fn router() -> Router<AppState> {
	let at = |path: &str| format!("{TASK}{path}");
	Router::new()
		.route(&at("/run"), post(run_now))
		.route(&at("/runs"), get(runs_poll))
		.route(&at("/runs/{run_id}/cancel"), post(cancel))
		.route(&at("/runs/{run_id}/log"), get(log))
}

fn base(ctx: &TeamCtx, project: ProjectId, task: CronTaskId) -> String {
	super::task_url(ctx.team.id, project, task)
}

fn trigger_text(run: &CronRun) -> String {
	if run.attempt > 1 {
		format!("{} \u{b7} attempt {}", run.trigger.label(), run.attempt)
	} else {
		run.trigger.label().to_owned()
	}
}

/// The history card. `selected` is the run whose log is open.
pub(super) fn section(
	ctx: &TeamCtx,
	project: ProjectId,
	task: &CronTask,
	runs: &[CronRun],
	selected: Option<CronRunId>,
) -> Markup {
	let base = base(ctx, project, task.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Cron);
	let active = runs.iter().any(|r| r.status.is_active());
	let rows: Vec<Vec<Markup>> = runs
		.iter()
		.map(|run| {
			let cancel = act::post(&format!("{base}/runs/{}/cancel", run.id.0));
			vec![
				html! { span class="whitespace-nowrap" { (fmt::utc(run.started_at.unwrap_or(run.created_at))) } },
				html! { (trigger_text(run)) },
				html! { span class="whitespace-nowrap" { (took(run)) } },
				html! {
					div class="ui-stat-cell" {
						(run_dot(run.status))
						@if let Some(code) = run.exit_code && run.status == RunStatus::Failed {
							p class="cn-help" { "exit code " (code) }
						}
						@if let Some(message) = &run.error {
							p class="ui-cell-err" { (message) }
						}
					}
				},
				html! {
					div class="flex items-center gap-2" {
						@if run.job_id.is_some() {
							(log_link(&format!("{base}?run={}#cron-log-box", run.id.0), selected == Some(run.id)))
						}
						@if can_update && run.status.is_active() {
							(Button::new("Cancel").size(Size::Small).attr("data-on:click", &cancel))
						}
					}
				},
			]
		})
		.collect();
	let run_url = act::post(&format!("{base}/run"));
	let action = html! {
		@if can_update {
			(Button::new("Run now")
				.size(Size::Small)
				.icon(glyph("play"))
				.attr("data-on:click", &run_url)
				.flag("data-indicator:_starting")
				.attr("data-attr:disabled", "$_starting"))
		}
	};
	let list = if runs.is_empty() {
		empty_state(
			"clock",
			"No runs yet.",
			Some(if can_update {
				"The first one starts when the schedule comes up, or when you press Run now."
			} else {
				"The first one starts when the schedule comes up."
			}),
			None,
		)
	} else {
		table(
			"cron-run-table",
			"Runs of this task",
			&["Started", "Trigger", "Took", "Result", ""],
			&rows,
		)
	};
	html! {
		div id="cron-runs" {
			(Card::new()
				.flush()
				.title("Runs")
				.description("The newest first. Old runs are removed after a while.")
				.action(action)
				.body(list))
			(poll(&format!("{base}/runs?run={}", selected.map_or(0, |r| r.0)), active))
		}
	}
}

/// The link to one run's log, marked when that log is the one shown.
fn log_link(href: &str, current: bool) -> Markup {
	let link = Button::link("Log", href).size(Size::Small);
	if current {
		link.attr("aria-current", "true").render()
	} else {
		link.render()
	}
}

/// The log of one run, as the viewer; the stream is `runs/{id}/log`.
pub(super) fn log_card(
	ctx: &TeamCtx,
	project: ProjectId,
	task: &CronTask,
	run: &CronRun,
) -> Markup {
	let stream = format!("{}/runs/{}/log", base(ctx, project, task.id), run.id.0);
	let title = html! {
		span class="font-medium" { "Log of " (fmt::utc(run.started_at.unwrap_or(run.created_at))) }
	};
	html! {
		div id="cron-log-box" {
			(log_viewer_titled("cron-log", "Run log", &stream, Some(&title)))
		}
	}
}

pub(super) async fn history(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	task: CronTaskId,
) -> Result<Vec<CronRun>, ServerError> {
	service::runs(&s.db, ctx.user.id, ctx.team.id, project, task, None, 30).await
}

async fn refreshed(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	task: CronTaskId,
	selected: Option<CronRunId>,
) -> Result<Markup, ServerError> {
	let view = service::get(&s.db, ctx.user.id, ctx.team.id, project, task).await?;
	let runs = history(s, ctx, project, task).await?;
	Ok(section(ctx, project, &view.task, &runs, selected))
}

#[derive(serde::Deserialize)]
struct PollQuery {
	run: Option<i64>,
}

async fn runs_poll(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
	axum::extract::Query(q): axum::extract::Query<PollQuery>,
) -> Result<Events, Fail> {
	let selected = q.run.filter(|r| *r > 0).map(CronRunId);
	let section = refreshed(&s, &ctx, project, task, selected).await?;
	Ok(sse::patch(&section))
}

async fn run_now(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task)): Path<(TeamId, ProjectId, CronTaskId)>,
) -> Result<Events, Fail> {
	let section = async {
		let run = service::run_now(&s, ctx.user.id, ctx.team.id, project, task).await?;
		refreshed(&s, &ctx, project, task, Some(run.id)).await
	}
	.await
	.map_err(Fail::toast)?;
	Ok(sse::patch(&section).and(sse::toast("Run queued")))
}

async fn cancel(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, task, run)): Path<(TeamId, ProjectId, CronTaskId, CronRunId)>,
) -> Result<Events, Fail> {
	let section = async {
		service::cancel(&s, ctx.user.id, ctx.team.id, project, task, run).await?;
		refreshed(&s, &ctx, project, task, Some(run)).await
	}
	.await
	.map_err(Fail::toast)?;
	Ok(sse::patch(&section).and(sse::toast("Cancelling the run")))
}

async fn log(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, task, run)): Path<(TeamId, ProjectId, CronTaskId, CronRunId)>,
) -> Response {
	match service::run(&s.db, ctx.user.id, ctx.team.id, project, task, run).await {
		Ok(run) => job_log(
			&s,
			run.job_id,
			"cron-log",
			StreamAccess::watch(
				&s,
				token,
				ctx.user.id,
				ctx.team.id,
				Need::Role(Action::Read, Resource::Cron),
			),
		),
		Err(e) => {
			let status = e.status();
			if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
				status.into_response()
			} else {
				error::action(&e)
			}
		}
	}
}
