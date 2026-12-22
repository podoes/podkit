//! Scheduled tasks: the team's and the project's lists, a task's page (settings, next runs,
//! run history with the log), the create form, and the Cron tab of an application (its exec
//! tasks).
//!
//! A task is a command on a cron schedule, run inside an app's container (`exec`) or in a
//! one-shot container. Everything a person does goes through `podkit_core::cron::service`, which
//! authorizes and scopes it; these pages only render and post.

use std::fmt::Write as _;

use axum::Router;
use maud::{Markup, html};
use time::OffsetDateTime;

use crate::components::{Status as Shape, table};
use crate::extract::TeamCtx;
use crate::pages::apps::{app_url, chrome};
use podkit_core::cron::service::TaskView;
use podkit_core::cron::{CronRun, Kind, RunStatus, schedule};
use podkit_core::ids::{ApplicationId, CronTaskId, ProjectId, TeamId};
use podkit_core::state::AppState;

mod form;
mod list;
mod runs;
mod team;
#[cfg(test)]
mod tests;
mod view;

pub use list::tab_card;

pub fn router() -> Router<AppState> {
	Router::new()
		.merge(list::router())
		.merge(team::router())
		.merge(form::router())
		.merge(view::router())
		.merge(runs::router())
}

pub fn cron_url(team: TeamId, project: ProjectId) -> String {
	format!("/teams/{team}/projects/{project}/cron")
}

pub fn task_url(team: TeamId, project: ProjectId, task: CronTaskId) -> String {
	format!("{}/{task}", cron_url(team, project))
}

/// The create form: `kind` and the environment are fixed by where the person came from.
pub fn new_url(
	team: TeamId,
	project: ProjectId,
	environment: podkit_core::ids::EnvironmentId,
	kind: Kind,
	application: Option<ApplicationId>,
) -> String {
	let mut url = format!(
		"{}/new?environment={environment}&kind={}",
		cron_url(team, project),
		kind.as_str()
	);
	if let Some(app) = application {
		let _ = write!(url, "&application={app}");
	}
	url
}

/// A run's state as Quiet's shaped dot and the word.
const fn shape(status: RunStatus) -> Shape {
	match status {
		RunStatus::Queued => Shape::Pending,
		RunStatus::Running => Shape::Building,
		RunStatus::Succeeded => Shape::Running,
		RunStatus::Failed => Shape::Failed,
		RunStatus::Cancelled | RunStatus::Skipped => Shape::Stopped,
	}
}

pub(super) fn run_dot(status: RunStatus) -> Markup {
	chrome::dot(shape(status), status.label())
}

/// The state of a task's newest run, or why there is none.
fn last_cell(task: &TaskView, now: OffsetDateTime) -> Markup {
	html! {
		@if !task.task.enabled {
			span class="ui-badge" data-status="stopped" {
				span class="ui-dot" aria-hidden="true" {}
				span { "Paused" }
			}
		} @else if let Some(run) = &task.last_run {
			@if let (RunStatus::Running, Some(start)) = (run.status, run.started_at) {
				(chrome::dot(shape(run.status), &format!("Running {}", duration_text((now - start).whole_seconds().max(0)))))
			} @else {
				(run_dot(run.status))
			}
		} @else {
			span class="text-muted-foreground" { "Never run" }
		}
	}
}

/// `in 6 min`, `in 14 h`: how far off the next run is.
fn in_text(at: OffsetDateTime, now: OffsetDateTime) -> String {
	match (at - now).whole_seconds() {
		s if s <= 0 => "due now".to_owned(),
		s if s < 60 => "in under a minute".to_owned(),
		s if s < 3600 => format!("in {} min", s / 60),
		s if s < 86_400 => format!("in {} h", s / 3600),
		s => format!("in {} d", s / 86_400),
	}
}

/// How far off the next run is; its date in the task's zone on hover.
fn next_cell(task: &TaskView, now: OffsetDateTime) -> Markup {
	html! {
		@match (task.task.enabled, task.task.next_run_at) {
			(true, Some(t)) => span class="whitespace-nowrap" title=(schedule::local_text(t, &task.task.timezone)) { (in_text(t, now)) },
			(false, _) => "Paused",
			(true, None) => "\u{2014}",
		}
	}
}

/// What a task runs in, for a row.
fn target(task: &TaskView) -> Markup {
	html! {
		@match (task.task.kind, &task.application, &task.task.image) {
			(Kind::Exec, Some(app), _) => { "in " strong { (app) } },
			(Kind::Exec, None, _) => "in its app",
			(Kind::Container, Some(app), Some(image)) => { span class="ui-mono" { (image) } " with " strong { (app) } "'s settings" },
			(Kind::Container, Some(app), None) => { "image of " strong { (app) } },
			(Kind::Container, None, Some(image)) => span class="ui-mono" { (image) },
			(Kind::Container, None, None) => "one-shot container",
		}
	}
}

/// What a task runs in, as a column: the application, or the image.
fn app_cell(team: TeamId, task: &TaskView) -> Markup {
	let app = task.task.application_id.zip(task.application.as_deref());
	let link = app.map(|(id, name)| {
		let href = format!("{}/cron", app_url(team, task.task.project_id, id));
		html! { a class="ui-link" href=(href) { (name) } }
	});
	html! {
		@match (task.task.kind, link, &task.task.image) {
			(Kind::Exec, Some(link), _) => (link),
			(Kind::Container, Some(link), Some(image)) => { span class="ui-mono break-all" { (image) } " with " (link) "'s settings" },
			(Kind::Container, Some(link), None) => { "image of " (link) },
			(Kind::Container, None, Some(image)) => span class="ui-mono break-all" { (image) },
			(Kind::Exec, None, _) => "its app",
			(Kind::Container, None, None) => "one-shot container",
		}
	}
}

/// The tasks as a table, shared by the team's and the project's pages and an application's
/// tab. A task may carry its project's name, shown under the application.
pub(super) fn task_table<'a>(
	ctx: &TeamCtx,
	id: &str,
	caption: &str,
	tasks: impl IntoIterator<Item = (&'a TaskView, Option<&'a str>)>,
) -> Markup {
	let now = OffsetDateTime::now_utc();
	let rows: Vec<Vec<Markup>> = tasks
		.into_iter()
		.map(|(t, project)| {
			let href = task_url(ctx.team.id, t.task.project_id, t.task.id);
			vec![
				html! { a class="ui-link font-medium" href=(href) { (t.task.name) } },
				html! {
					(app_cell(ctx.team.id, t))
					@if let Some(project) = project { p class="ui-hint" { (project) } }
				},
				html! {
					code { (t.task.schedule) }
					p class="ui-hint" { (t.task.timezone) }
				},
				last_cell(t, now),
				next_cell(t, now),
			]
		})
		.collect();
	table(
		id,
		caption,
		&["Job", "App", "Schedule", "Last run", "Next"],
		&rows,
	)
}

/// `1.2 s`, `3 min 4 s`: how long a run took, from its start to its end.
pub(super) fn took(run: &CronRun) -> String {
	let (Some(start), Some(end)) = (run.started_at, run.finished_at) else {
		return "\u{2014}".to_owned();
	};
	duration_text((end - start).whole_seconds().max(0))
}

pub(super) fn duration_text(secs: i64) -> String {
	match secs {
		s if s < 60 => format!("{s} s"),
		s if s < 3600 => format!("{} min {} s", s / 60, s % 60),
		s => format!("{} h {} min", s / 3600, (s % 3600) / 60),
	}
}
