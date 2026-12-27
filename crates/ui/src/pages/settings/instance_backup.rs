//! Backup of podkit itself (instance administrator): the settings of the schedule that dumps
//! podkit's own database, and the history of those dumps with **Back up now**. It sits on the
//! Registration page, below the other instance-wide policies, and only the administrator is
//! shown it: it names a container, a database and a bucket of the whole instance.
//!
//! The form and the history are two cards. Starting a backup and the poll patch the history
//! only, so what the administrator is typing is never overwritten while a backup runs.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::{Input, SelectField};
use chadcn_components::schedule_field::ScheduleField;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{empty_state, glyph, table};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::apps::chrome;
use crate::pages::backups::history::shape;
use crate::sse::js_string;
use crate::status::{Status, poll};
use crate::{error, sse};
use podkit_core::control_plane_backup::{self as backup, ControlPlaneBackup, Page, SaveInput};
use podkit_core::error::ServerError;
use podkit_core::ids::{BackupTargetId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/registration/backup", post(save))
		.route(
			"/teams/{team_id}/settings/registration/backup/run",
			post(run),
		)
		.route(
			"/teams/{team_id}/settings/registration/backup/list",
			get(list),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/settings/registration/backup")
}

/// The card's data for the administrator, or `None` for everyone else and for a team whose
/// member may not read its backups: they are shown nothing.
///
/// # Errors
/// A failure to read it, which is not the same as being refused.
pub async fn load(s: &AppState, ctx: &TeamCtx) -> Result<Option<Page>, ServerError> {
	match backup::page(s, ctx.user.id, ctx.team.id).await {
		Ok(page) => Ok(Some(page)),
		Err(ServerError::Forbidden) => Ok(None),
		Err(e) => Err(e),
	}
}

/// What the form starts with: the saved settings, or what a compose install usually has.
fn initial(page: &Page) -> serde_json::Value {
	match &page.settings {
		Some(s) => json!({
			"cp_target": s.target_id.map(|t| t.0.to_string()).unwrap_or_default(),
			"cp_container": s.container,
			"cp_user": s.pg_user,
			"cp_database": s.pg_database,
			"cp_schedule": s.schedule,
			"cp_keep": s.keep.to_string(),
			"_error": "",
		}),
		None => json!({
			"cp_target": "", "cp_container": "", "cp_user": "postgres", "cp_database": "podkit",
			"cp_schedule": "0 3 * * *", "cp_keep": "7", "_error": "",
		}),
	}
}

fn settings_card(ctx: &TeamCtx, page: &Page) -> Markup {
	let code = "rounded-[length:var(--r-xs)] bg-muted px-1 py-0.5 font-mono text-xs";
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&base(ctx.team.id))
	);
	let lost = page
		.settings
		.as_ref()
		.is_some_and(|s| s.target_id.is_none() || s.server_id.is_none());
	let destinations: Vec<(String, &str)> = page
		.targets
		.iter()
		.map(|(id, name)| (id.0.to_string(), name.as_str()))
		.collect();
	let destination = destinations.iter().fold(
		SelectField::new(Label("Destination"), "cp_target").option("", "Pick a destination"),
		|select, (id, name)| select.option(id, name),
	);
	let targets = format!("/teams/{}/backup-targets", ctx.team.id);
	let body = html! {
			div class="flex flex-col gap-4" {
				p class="text-sm" {
					"The dump opens only with " code class=(code) { "AGE_SECRET_KEY" }
					". Keep that key somewhere other than the bucket: without it the backup restores nothing."
				}
				@if lost {
					p class="text-sm text-destructive" role="alert" {
						"The destination or the server of this backup was deleted, so it is not running. Pick them again and save."
					}
				}
				@if page.server.is_none() {
					p class="text-sm text-muted-foreground" {
						"This team has no server on this machine. podkit's database runs beside podkit, so the backup is set from the team that owns the local server."
					}
				} @else {
					form id="cp-backup-settings" "data-signals"=(initial(page).to_string()) method="post" "data-on:submit"=(save) {
						div class="flex flex-col gap-4" {
							(destination
								.help(html! { a class="ui-link" href=(targets) { "Add an S3 destination" } })
								.flag("data-bind:cp_target"))
							(monospaced("Database container", "cp_container")
								.placeholder("podkit-database-1")
								.help(html! { "The Postgres container podkit runs on. With compose: " code class=(code) { "podman ps" } " lists it." })
								.flag("data-bind:cp_container"))
							div class="grid grid-cols-2 gap-4" {
								(monospaced("Postgres user", "cp_user").flag("data-bind:cp_user"))
								(monospaced("Database", "cp_database").flag("data-bind:cp_database"))
							}
							(ScheduleField::new(Label("Schedule"), "cp_schedule")
								.value(page.settings.as_ref().map_or("0 3 * * *", |s| s.schedule.as_str()))
								.zone("UTC")
								.required()
								.flag("data-bind:cp_schedule"))
							(Input::new(Label("Backups to keep"), "cp_keep")
								.placeholder("7")
								.attr("inputmode", "numeric")
								.flag("data-bind:cp_keep"))
							@if let Some(next) = page.settings.as_ref().and_then(|s| s.next_run_at) {
								p class="cn-help" { "Next run: " (fmt::utc(next)) "." }
							}
							(form_error())
							(Button::new("Save")
								.variant(Variant::Primary)
								.submit()
								.icon(glyph("save"))
								.flag("data-indicator:_busy")
								.attr("data-attr:disabled", "$_busy"))
						}
					}
					p class="cn-help" {
						"To restore into a new install, download the object from the destination and run "
						code class=(code) { "podkit restore-control-plane --file <dump> --container <db container> --user <role> --database <name>" }
						" with " code class=(code) { "AGE_SECRET_KEY" } " set."
					}
				}
			}
	};
	Card::new()
		.title("Backup of podkit itself")
		.description("podkit's database holds every project, secret and token. This dumps it on a schedule, encrypts it to this instance's key and stores it in one of the team's S3 destinations.")
		.body(body)
		.render()
}

/// A field for a name or an expression: monospaced, nothing corrected.
fn monospaced<'a>(label: &'a str, name: &'a str) -> Input<'a> {
	Input::new(Label(label), name)
		.autocomplete("off")
		.class("font-mono")
		.attr("spellcheck", "false")
}

fn status_cell(backup: &ControlPlaneBackup) -> Markup {
	html! {
		div class="ui-stat-cell" {
			(chrome::dot(shape(backup.status), Status::label(backup.status)))
			@if let Some(message) = &backup.error {
				p class="ui-cell-err" { (message) }
			}
		}
	}
}

/// The history card: the list, and the button that starts a backup. It is re-fetched every
/// few seconds while a backup is queued or running.
fn history_card(ctx: &TeamCtx, page: &Page) -> Markup {
	let base = base(ctx.team.id);
	let ready = page
		.settings
		.as_ref()
		.is_some_and(|s| s.target_id.is_some() && s.server_id.is_some());
	let start = format!("@post({})", js_string(&format!("{base}/run")));
	let rows: Vec<Vec<Markup>> = page
		.backups
		.iter()
		.map(|b| {
			vec![
				html! {
					span class="whitespace-nowrap" { (fmt::utc(b.created_at)) }
					@if let Some(key) = &b.object_key {
						p class="cn-help break-all font-mono" { (key) }
					}
				},
				html! { (if b.triggered_by.is_some() { "manual" } else { "scheduled" }) },
				html! { span class="whitespace-nowrap" { (b.size_bytes.map_or_else(|| "\u{2014}".to_owned(), fmt::binary_size)) } },
				status_cell(b),
			]
		})
		.collect();
	let action = html! {
		@if ready {
			(Button::new("Back up now")
				.size(Size::Small)
				.icon(glyph("archive"))
				.attr("data-on:click", &start)
				.flag("data-indicator:_starting")
				.attr("data-attr:disabled", "$_starting"))
		} @else {
			p class="cn-help ui-card-why" { "Save the settings to start a backup." }
		}
	};
	let history = html! {
		@if page.backups.is_empty() {
			(empty_state("archive", "No backups of podkit yet.", Some("The first one runs on the schedule, or now."), None))
		} @else {
			(table("cp-backup-table", "Backups of podkit's own database", &["Started", "Trigger", "Size", "Status"], &rows))
		}
		(poll(&format!("{base}/list"), page.in_flight()))
	};
	// The wrapper is always there: a patch morphs the element with this id, and the first save
	// is what makes the card appear.
	html! {
		div id="cp-backup-history" {
			@if page.settings.is_some() {
				(Card::new().title("Backups of podkit").action(action).body(history))
			}
		}
	}
}

/// Both cards, for the Registration page.
pub fn section(ctx: &TeamCtx, page: &Page) -> Markup {
	html! {
		(settings_card(ctx, page))
		(history_card(ctx, page))
	}
}

async fn refreshed(s: &AppState, ctx: &TeamCtx) -> Result<Markup, ServerError> {
	let page = backup::page(s, ctx.user.id, ctx.team.id).await?;
	Ok(history_card(ctx, &page))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	#[serde(rename = "cp_target")]
	target: String,
	#[serde(rename = "cp_container")]
	container: String,
	#[serde(rename = "cp_user")]
	user: String,
	#[serde(rename = "cp_database")]
	database: String,
	#[serde(rename = "cp_schedule")]
	schedule: String,
	#[serde(rename = "cp_keep")]
	keep: String,
}

impl Signals {
	fn target_id(&self) -> Result<BackupTargetId, ServerError> {
		self.target
			.parse()
			.map(BackupTargetId)
			.map_err(|_| ServerError::Validation("pick a destination".to_owned()))
	}

	fn keep_count(&self) -> Result<i32, ServerError> {
		match self.keep.trim() {
			"" => Ok(7),
			keep => keep
				.parse()
				.map_err(|_| ServerError::Validation("backups to keep is a number".to_owned())),
		}
	}
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path(_): Path<TeamId>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		let page = backup::page(&s, ctx.user.id, ctx.team.id).await?;
		let server_id = page.server.ok_or_else(|| {
			ServerError::Validation("this team has no server on this machine".to_owned())
		})?;
		backup::save(
			&s,
			ctx.user.id,
			SaveInput {
				server_id,
				container: sig.container.trim().to_owned(),
				pg_user: sig.user.trim().to_owned(),
				pg_database: sig.database.trim().to_owned(),
				target_id: sig.target_id()?,
				schedule: sig.schedule.trim().to_owned(),
				keep: sig.keep_count()?,
			},
		)
		.await?;
		refreshed(&s, &ctx).await
	}
	.await;
	match result {
		Ok(history) => sse::patch(&history)
			.and(sse::signals(&json!({ "_error": "" })))
			.and(sse::toast("Saved"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn run(State(s): State<AppState>, ctx: TeamCtx, Path(_): Path<TeamId>) -> Response {
	let result = async {
		backup::run_now(&s, ctx.user.id).await?;
		refreshed(&s, &ctx).await
	}
	.await;
	match result {
		Ok(history) => sse::patch(&history)
			.and(sse::signals(&json!({ "_error": "" })))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn list(State(s): State<AppState>, ctx: TeamCtx, Path(_): Path<TeamId>) -> Response {
	match refreshed(&s, &ctx).await {
		Ok(history) => sse::patch(&history).into_response(),
		Err(e) => error::action(&e),
	}
}
