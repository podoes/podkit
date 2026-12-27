//! The Deployments tab (the newest job of the stack with its live log) and the Logs tab (a
//! service's container output).

use crate::live::stream_failure;
use axum::extract::{Path, Query, State};

use axum::response::Response;

use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::card::Card;
use chadcn_components::field::SelectField;
use maud::{Markup, Render, html};
use serde::Deserialize;

use super::frame::{self, Loaded, Tab};
use crate::components::{Status as Shape, empty_state, log_viewer_titled};
use crate::extract::TeamCtx;
use crate::live::{container_log, job_log};
use crate::pages::apps::chrome;
use crate::pages::security;

use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ProjectId, StackId, TeamId};
use podkit_core::jobs::JobStatus;
use podkit_core::scanning::Subject;
use podkit_core::stacks::service;
use podkit_core::state::AppState;

/// The lines a Logs view may ask for.
const TAILS: [u32; 3] = [200, 1000, 5000];

fn job_badge(status: JobStatus) -> Markup {
	let (shape, text) = match status {
		JobStatus::Queued => (Shape::Pending, "Queued"),
		JobStatus::Running => (Shape::Building, "Running"),
		JobStatus::Succeeded => (Shape::Running, "Succeeded"),
		JobStatus::Failed => (Shape::Failed, "Failed"),
		JobStatus::Cancelled => (Shape::Stopped, "Cancelled"),
	};
	chrome::dot(shape, text)
}

/// The job's state, patched on its own while the stack is busy so the log stays put.
pub(super) fn job_status_line(l: &Loaded) -> Markup {
	html! {
		div id="stack-job-status" class="flex flex-wrap items-center gap-3 text-sm" {
			@if let Some((job, status)) = l.detail.job {
				(job_badge(status))
				span class="font-mono text-xs text-muted-foreground" { "job " (job.0) }
			}
		}
	}
}

/// The newest job and its live log.
pub(super) fn job_card(ctx: &TeamCtx, l: &Loaded) -> Markup {
	let base = l.base(ctx.team.id);
	html! {
		div id="stack-job" {
			@match l.detail.job {
				Some(_) => {
					div class="flex flex-col gap-4" {
						(job_status_line(l))
						(log_viewer_titled(
							"deploy-log",
							"Deploy log",
							&format!("{base}/deployments/log"),
							Some(&html! { "Latest deployment" }),
						))
					}
				}
				None => {
					(empty_state(
						"rocket",
						"Not deployed yet",
						Some("Deploy the stack and its output shows up here as it happens."),
						None,
					))
				}
			}
		}
	}
}

pub(super) async fn deployments(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Result<Markup, Response> {
	let l = frame::load(&s, &ctx, project, id).await?;
	let line = security::subject_line(&s, &ctx, l.project.id, Subject::Stack(id)).await;
	let content = html! {
		div class="ui-stack" {
			(line)
			(job_card(&ctx, &l))
		}
	};
	Ok(frame::page(&ctx, &l, Tab::Deployments, &content))
}

pub(super) async fn deployment_log(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Response {
	match service::detail(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok(d) => job_log(
			&s,
			d.job.map(|(job, _)| job),
			"deploy-log",
			StreamAccess::watch(
				&s,
				token,
				ctx.user.id,
				ctx.team.id,
				Need::Role(Action::Read, Resource::Stack),
			),
		),
		Err(e) => stream_failure(&e, "deploy-log"),
	}
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct LogParams {
	service: String,
	tail: Option<u32>,
	follow: Option<String>,
}

impl LogParams {
	fn tail(&self) -> u32 {
		self.tail.filter(|t| TAILS.contains(t)).unwrap_or(TAILS[0])
	}

	fn follow(&self) -> bool {
		self.follow.as_deref() != Some("0")
	}
}

pub(super) async fn logs(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
	Query(params): Query<LogParams>,
) -> Result<Markup, Response> {
	let l = frame::load(&s, &ctx, project, id).await?;
	let base = l.base(ctx.team.id);
	let running: Vec<&str> = l
		.detail
		.services
		.iter()
		.filter(|svc| svc.container_id.is_some())
		.map(|svc| svc.name.as_str())
		.collect();
	let chosen = running
		.iter()
		.copied()
		.find(|n| *n == params.service)
		.or_else(|| running.first().copied());
	let (tail, follow) = (params.tail(), params.follow());
	let tails: Vec<(String, String)> = TAILS
		.iter()
		.map(|t| (t.to_string(), format!("Last {t}")))
		.collect();
	let chosen_tail = tail.to_string();
	let submit = "el.form.requestSubmit()";
	let body = html! {
			@if let Some(service) = chosen {
				div class="flex flex-col gap-4" {
					form class="flex flex-wrap items-end gap-3" method="get" action={ (base) "/logs" } {
						(running
							.iter()
							.fold(SelectField::new(Label("Service"), "service"), |select, name| {
								select.option(name, name)
							})
							.selected(service)
							.attr("data-on:change", submit))
						(tails
							.iter()
							.fold(SelectField::new(Label("Lines"), "tail"), |select, (value, text)| {
								select.option(value, text)
							})
							.selected(&chosen_tail)
							.attr("data-on:change", submit))
						(SelectField::new(Label("Follow"), "follow")
							.option("1", "Stream new lines")
							.option("0", "Snapshot only")
							.selected(if follow { "1" } else { "0" })
							.attr("data-on:change", submit))
						noscript { (Button::new("Apply").submit()) }
					}
					(log_viewer_titled(
						"stack-log",
						"Service log",
						&format!(
							"{base}/logs/stream?service={}&tail={tail}&follow={}",
							url::form_urlencoded::byte_serialize(service.as_bytes()).collect::<String>(),
							u8::from(follow)
						),
						Some(&html! { "Service log " span class="font-normal text-muted-foreground" { (service) } }),
					))
				}
			} @else {
				(empty_state("scroll-text", "No service is running.", Some("Deploy the stack and each service's output shows up here."), None))
			}
	};
	let content = Card::new()
		.title("Logs")
		.description("Output of one service's container.")
		.body(body)
		.render();
	Ok(frame::page(&ctx, &l, Tab::Logs, &content))
}

pub(super) async fn logs_stream(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
	Query(params): Query<LogParams>,
) -> Response {
	match service::service_logs(
		&s,
		ctx.user.id,
		ctx.team.id,
		project,
		id,
		&params.service,
		params.tail(),
		params.follow(),
	)
	.await
	{
		Ok(events) => container_log(
			events,
			"stack-log",
			StreamAccess::watch(
				&s,
				token,
				ctx.user.id,
				ctx.team.id,
				Need::Role(Action::Read, Resource::Stack),
			),
		),
		Err(e) => stream_failure(&e, "stack-log"),
	}
}
