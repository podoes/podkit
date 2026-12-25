//! Clone environment: the dialog in the environment menu, with the options and a preview
//! of what will be created, and the page that follows the clone as its job runs.
//!
//! The preview is the server's plan (`environments::clone::service::preview`), patched into
//! the dialog a moment after the name, the slug or an option changes, so the names, the
//! default domains and the conflicts shown are the ones the clone will make. The clone page
//! polls while the job runs, then shows the report: every step, what it did, what failed.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input as TextInput, SelectField};
use chadcn_components::icon as icons;
use chadcn_components::menu::Item;
use datastar::axum::ReadSignals;
use datastar::consts::ElementPatchMode;
use maud::{Markup, Render, html};
use serde::Deserialize;
use tower_cookies::Cookies;

use crate::components::{Tone, icon, log_viewer};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page, form_error};
use crate::live::job_log;
use crate::sse::js_string;
use crate::status::{poll, status_badge};
use crate::{error, shell, sse};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::environments::clone::plan::Plan;
use podkit_core::environments::clone::service::{self, Input};
use podkit_core::environments::clone::{
	CloneStatus, EnvironmentClone, Kind, Options, Secrets, StepStatus,
};
use podkit_core::error::ServerError;
use podkit_core::ids::{BackupTargetId, CloneId, EnvironmentId, ProjectId, TeamId};
use podkit_core::state::AppState;
use podkit_core::volume_backups;

pub const DIALOG_ID: Id<'static> = Id::new("environment-clone");

fn base(team: TeamId, project: ProjectId) -> String {
	format!("/teams/{team}/projects/{project}/environments")
}

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/clone",
			post(start),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/clone/preview",
			post(preview),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/clones/{clone_id}",
			get(clone_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/clones/{clone_id}/progress",
			get(progress),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/clones/{clone_id}/log",
			get(log_stream),
		)
}

/// The signals the page declares for the dialog; merged into the environment page's own.
#[must_use]
pub fn signals() -> serde_json::Value {
	serde_json::json!({
		"cloneName": "",
		"cloneSlug": "",
		"cloneBlank": false,
		"cloneData": false,
		"cloneTarget": "",
		"cloneDeploy": false,
	})
}

const fn kind_icon(kind: Kind) -> &'static str {
	match kind {
		Kind::Application => "box",
		Kind::Database => "database",
		Kind::Stack => "layers",
		Kind::Model => "brain",
		Kind::Cron => "clock",
	}
}

// --- the dialog ---------------------------------------------------------------------------

/// What the dialog shows before there is a name to plan with, or when the plan cannot be made.
fn preview_note(text: &str) -> Markup {
	html! {
		div id="clone-preview" class="ui-clone-preview" aria-live="polite" {
			p class="cn-help" { (text) }
		}
	}
}

/// The plan, as the dialog shows it.
fn preview_plan(plan: &Plan) -> Markup {
	let summary = [
		(plan.shared_vars > 0)
			.then(|| fmt::count(plan.shared_vars, "shared variable", "shared variables")),
		(plan.links > 0).then(|| fmt::count(plan.links, "model link", "model links")),
		(plan.networks > 0)
			.then(|| fmt::count(plan.networks, "network attachment", "network attachments")),
		(plan.blanked > 0)
			.then(|| format!("{} emptied", fmt::count(plan.blanked, "value", "values"))),
		(plan.skipped_domains > 0).then(|| {
			fmt::count(
				plan.skipped_domains,
				"custom domain left behind",
				"custom domains left behind",
			)
		}),
	];
	let summary: Vec<String> = summary.into_iter().flatten().collect();
	html! {
		div id="clone-preview" class="ui-clone-preview" aria-live="polite" {
			@if !plan.conflicts.is_empty() {
				ul class="ui-clone-conflicts" role="alert" {
					@for c in &plan.conflicts { li { (c) } }
				}
			}
			p class="cn-help" {
				"Creates the " strong { (plan.environment_name) } " environment"
				@if plan.items.is_empty() { ", empty." } @else { " with:" }
			}
			@if !plan.items.is_empty() {
				ul class="ui-clone-items" {
					@for item in &plan.items {
						li {
							span class="ui-clone-mark" { (icon(kind_icon(item.kind))) }
							div class="ui-clone-body" {
								span class="ui-clone-name" {
									span class="sr-only" { (item.kind.label()) " " }
									(item.new_name)
								}
								@if let Some(url) = &item.url {
									span class="cn-help font-mono ui-clone-url" { (url) }
								}
								@if !item.data.is_empty() {
									span class="cn-help" { "Copies: " (item.data.join(", ")) }
								}
								@if !item.notes.is_empty() {
									span class="cn-help" { (item.notes.join("; ")) }
								}
							}
						}
					}
				}
			}
			@if !summary.is_empty() {
				p class="cn-help" { (summary.join(", ")) "." }
			}
			@for note in &plan.notes {
				p class="cn-help" { (note) }
			}
		}
	}
}

/// The "Clone environment" item of the environment menu.
pub fn menu_item() -> Item<'static> {
	let fallback = format!(
		"$_error = ''; el.commandForElement || document.getElementById({}).showModal()",
		js_string(DIALOG_ID.as_str())
	);
	Item::button("Clone environment")
		.icon(icons::COPY)
		.opens(DIALOG_ID)
		.attr("data-on:click", fallback)
}

/// The dialog. `source` is the environment in view; its id travels in the page's `envId`.
pub async fn clone_dialog(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	source_name: &str,
) -> Markup {
	let destinations = volume_backups::service::destinations(s, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	let can_add_destination = ctx.perms.can(Action::Create, Resource::Backup);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/clone", base(ctx.team.id, project)))
	);
	let preview = format!(
		"@post({})",
		js_string(&format!("{}/clone/preview", base(ctx.team.id, project)))
	);
	let slugged = "$cloneSlug = $cloneName.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 60)";
	let option =
		|label: &'static str, name: &'static str, signal: &'static str, help: &'static str| {
			Checkbox::new(Label(label), name)
				.help(help)
				.attr("data-bind", signal)
		};
	let target_ids: Vec<(String, &str)> = destinations
		.iter()
		.map(|(target, name)| (target.0.to_string(), name.as_str()))
		.collect();
	let target = target_ids.iter().fold(
		SelectField::new(Label("Backup destination"), "clone-target")
			.option("", "Choose a destination")
			.attr("data-bind", "cloneTarget"),
		|select, (value, name)| select.option(value, name),
	);
	let body = html! {
		form id="environment-clone-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post)
			"data-on:input__debounce.300ms"=(preview) "data-on:change__debounce.300ms"=(preview) {
			(TextInput::new(Label("New environment"), "clone-name")
				.required()
				.autocomplete("off")
				.placeholder("e.g. Staging")
				.attr("maxlength", 60)
				.flag("autofocus")
				.attr("data-bind", "cloneName")
				.attr("data-on:input", slugged))
			(TextInput::new(Label("Slug"), "clone-slug")
				.required()
				.autocomplete("off")
				.placeholder("e.g. staging")
				.class("font-mono")
				.help(html! { "Added to the end of every name, slug and default domain: " code class="font-mono" { "shop-staging" } "." })
				.attr("maxlength", 60)
				.attr("data-bind", "cloneSlug"))
			// Everything of the environment is copied; there is nothing to untick.
			div class="ui-clone-what" {
				p id="clone-what" class="ui-clone-what-h" { "Copy" }
				ul aria-labelledby="clone-what" {
					li { (icon("check")) "Apps and their settings" }
					li { (icon("check")) "Databases, stacks and models" }
					li { (icon("check")) "Volumes and variables" }
					li { (icon("check")) "External resources" }
					li class="ui-clone-later" { (icon("minus")) "Storage buckets are not copied" }
				}
			}
			fieldset class="ui-clone-options" {
				legend { "Options" }
				(option("Leave secret values blank", "clone-blank", "cloneBlank", "Variable names are kept; their values and the stored git and registry logins are not copied."))
				(option("Copy the data too", "clone-data", "cloneData", "Databases are dumped and restored, volumes copied, through a backup destination. The source keeps running."))
				div class="flex flex-col gap-1" "data-show"="$cloneData" style="display: none" {
					(target)
					@if destinations.is_empty() {
						span class="cn-help" {
							"There is no destination yet. "
							@if can_add_destination {
								a class="ui-link" href={ "/teams/" (ctx.team.id) "/backup-targets" } { "Add an S3 destination" }
								" first."
							}
						}
					}
				}
				(option("Deploy after cloning", "clone-deploy", "cloneDeploy", "Deploy the applications and stacks and start the models. Otherwise nothing runs until you do."))
			}
			(preview_note("Name the environment to see what will be created."))
			(form_error())
		}
	};
	Dialog::new(DIALOG_ID, &format!("Clone {source_name}"))
		.description(&format!(
			"Copy {source_name} into a new environment of this project: the same applications, databases, stacks and models, under their own names."
		))
		.body(body)
		.footer(html! {
			(Button::new("Cancel").closes(DIALOG_ID))
			(Button::new("Clone")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "environment-clone-form")
				.attr("data-busy-label", "Cloning\u{2026}")
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", "$_busy"))
		})
		.render()
}

// --- the requests -----------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct CloneSignals {
	#[serde(rename = "envId")]
	env_id: String,
	#[serde(rename = "cloneName")]
	name: String,
	#[serde(rename = "cloneSlug")]
	slug: String,
	#[serde(rename = "cloneBlank")]
	blank: bool,
	#[serde(rename = "cloneData")]
	data: bool,
	#[serde(rename = "cloneTarget")]
	target: String,
	#[serde(rename = "cloneDeploy")]
	deploy: bool,
}

impl CloneSignals {
	fn source(&self) -> Option<EnvironmentId> {
		self.env_id.parse::<i64>().ok().map(EnvironmentId)
	}

	fn input(&self) -> Input {
		Input {
			name: self.name.clone(),
			slug: self.slug.clone(),
			options: Options {
				secrets: if self.blank {
					Secrets::Blank
				} else {
					Secrets::Copy
				},
				data: self.data,
				backup_target_id: self.target.parse::<i64>().ok().map(BackupTargetId),
				deploy: self.deploy,
			},
		}
	}
}

async fn preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<CloneSignals>,
) -> Response {
	let Some(source) = sig.source() else {
		return sse::patch(&preview_note("Pick an environment to clone.")).into_response();
	};
	if sig.name.trim().is_empty() || sig.slug.is_empty() {
		return sse::patch(&preview_note(
			"Name the environment to see what will be created.",
		))
		.into_response();
	}
	match service::preview(&s, ctx.user.id, ctx.team.id, project, source, &sig.input()).await {
		Ok(plan) => sse::patch(&preview_plan(&plan)).into_response(),
		// A name that is not valid yet is the person still typing, not a failure.
		Err(ServerError::Validation(m)) => sse::patch(&preview_note(&m)).into_response(),
		Err(e) => sse::patch(&preview_note(&error::message(&e))).into_response(),
	}
}

async fn start(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<CloneSignals>,
) -> Response {
	let Some(source) = sig.source() else {
		return sse::error("Pick an environment to clone.").into_response();
	};
	match service::clone(&s, ctx.user.id, ctx.team.id, project, source, sig.input()).await {
		Ok(clone) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("Cloning {} into {}.", clone.source_name, clone.name),
			);
			sse::redirect(&format!(
				"{}/clones/{}",
				base(ctx.team.id, project),
				clone.id
			))
			.into_response()
		}
		Err(e) => error::action(&e),
	}
}

// --- the clone page -----------------------------------------------------------------------------

fn step_mark(status: StepStatus) -> Markup {
	let (name, label) = match status {
		StepStatus::Pending => ("circle", "Waiting"),
		StepStatus::Running => ("loader-circle", "Running"),
		StepStatus::Ok => ("circle-check", "Done"),
		StepStatus::Failed => ("circle-x", "Failed"),
		StepStatus::Skipped => ("minus", "Skipped"),
	};
	html! {
		span class="ui-clone-mark" data-step=(match status {
			StepStatus::Pending => "pending",
			StepStatus::Running => "running",
			StepStatus::Ok => "ok",
			StepStatus::Failed => "failed",
			StepStatus::Skipped => "skipped",
		}) {
			(icon(name))
			span class="sr-only" { (label) ": " }
		}
	}
}

/// The status and steps of the clone: the region the page polls while the job runs.
fn progress_region(ctx: &TeamCtx, project: ProjectId, clone: &EnvironmentClone) -> Markup {
	let url = format!(
		"{}/clones/{}/progress",
		base(ctx.team.id, project),
		clone.id
	);
	let working = !clone.status.is_final();
	html! {
		div id="clone-progress" class="ui-clone-progress" {
			(poll(&url, working))
			div class="flex flex-wrap items-center gap-3" {
				(status_badge(clone.status))
				@if let Some(env) = clone.environment_id {
					a class="ui-link" href={ "/teams/" (ctx.team.id) "/projects/" (project) "?environment=" (env) } {
						"Open " (clone.name)
					}
				}
			}
			@if clone.status == CloneStatus::Partial || clone.status == CloneStatus::Failed {
				p class="cn-help" {
					"The environment and its resources exist. What failed below can be done again from the resource's own page."
				}
			}
			@if clone.report.0.is_empty() {
				p class="cn-help" { "There was nothing to start or copy: the environment was made empty." }
			} @else {
				ol class="ui-clone-steps" {
					@for step in &clone.report.0 {
						li {
							(step_mark(step.status))
							div class="ui-clone-body" {
								span class="ui-clone-name" { (step.label) }
								@if let Some(detail) = &step.detail {
									span class="cn-help" { (detail) }
								}
							}
						}
					}
				}
			}
		}
	}
}

fn crumbs<'a>(ctx: &TeamCtx, project_name: &'a str, project: ProjectId) -> Vec<Crumb<'a>> {
	vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(
			project_name,
			Some(format!("/teams/{}/projects/{project}", ctx.team.id)),
		),
		("Clone", None),
	]
}

async fn clone_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, CloneId)>,
) -> Result<Markup, Response> {
	let clone = service::get(&s.db, ctx.user.id, ctx.team.id, project, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let project_name =
		podkit_core::projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
			.await
			.map_err(|e| error::page(&ctx, &e))?
			.name;
	let log_url = format!("{}/clones/{}/log", base(ctx.team.id, project), clone.id);
	let body = html! {
		div class="ui-wide ui-res-page" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					p class="ui-eyebrow" { "Clone environment" }
					h1 { (clone.source_name) " into " (clone.name) }
					p class="ui-lede" { "The configuration is copied. Databases start, data is copied and resources are deployed as the options asked." }
				}
			}
			(Card::new().flush().title("Progress").body(progress_region(&ctx, project, &clone)))
			@if clone.job_id.is_some() {
				(Card::new().flush().title("Log").body(log_viewer("clone-log", "Clone log", &log_url)))
			}
		}
	};
	Ok(app_page(
		&ctx,
		"Clone environment",
		&crumbs(&ctx, &project_name, project),
		&body,
	))
}

async fn progress(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, CloneId)>,
) -> Response {
	match service::get(&s.db, ctx.user.id, ctx.team.id, project, id).await {
		Ok(clone) => sse::patch(&progress_region(&ctx, project, &clone)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn log_stream(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, id)): Path<(TeamId, ProjectId, CloneId)>,
) -> Response {
	match service::get(&s.db, ctx.user.id, ctx.team.id, project, id).await {
		Ok(clone) => job_log(
			&s,
			clone.job_id,
			"clone-log",
			StreamAccess::watch(
				&s,
				token,
				ctx.user.id,
				ctx.team.id,
				Need::Role(Action::Read, Resource::Project),
			),
		),
		Err(e) => log_failure(&e),
	}
}

/// A log stream that could not start: say so inside the log and stop the "Live" indicator.
fn log_failure(e: &ServerError) -> Response {
	let line = html! {
		div class="break-all whitespace-pre-wrap text-muted-foreground" { (error::message(e)) }
	};
	sse::patch_into("#clone-log", ElementPatchMode::Append, &line).into_response()
}
