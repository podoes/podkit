//! The Overview tab (figures, pooling, connection strings, who connects) and Settings,
//! General (port and resource limits). Saving the port or a limit recreates the container
//! (its data is kept); the same save also stores the backup settings, which the Backups tab
//! edits, so the page's signals carry them all (see `frame_signals`).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use datastar::consts::ElementPatchMode;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use super::header::reloaded;
use super::{
	Tab, connection, database_url, engine_label, id, lenient, load, number, page, recent, when,
};
use crate::components::{
	BUTTON, BannerKind, INPUT, LABEL, SELECT, SWITCH, Size, Tone, Variant, badge, button_class,
	card, card_content, card_section, empty_state, grid_2, notice, save_bar, save_bar_saved, table,
};
use crate::extract::TeamCtx;
use crate::live::job_log;
use crate::pages::apps::chrome;
use crate::pages::backups::history::human_size;
use crate::pages::server_pick::{placed, placed_note};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::StreamAccess;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::backups::BackupStatus;
use podkit_core::backups::service as backups;
use podkit_core::backups::targets::service as targets;
use podkit_core::databases::pooler::{self, PoolMode, PoolerInput, PoolerView};
use podkit_core::databases::service::{self, DatabaseDetail, SettingsInput};
use podkit_core::databases::{Database, DatabaseStatus, EngineKind};
use podkit_core::error::ServerError;
use podkit_core::ids::{BackupTargetId, DatabaseId, ProjectId, TeamId};
use podkit_core::jobs::JobStatus;
use podkit_core::metrics::Range;
use podkit_core::metrics::service::{self as metrics, Target};
use podkit_core::placement::service::Kind;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/databases/{database_id}",
			get(general_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/databases/{database_id}/job-log",
			get(job_log_stream),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/databases/{database_id}/settings",
			get(settings_page).post(save),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/databases/{database_id}/pooler",
			post(save_pooling),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/databases/{database_id}/schedule",
			post(schedule_preview),
		)
}

/// The newest connection count and size, and how much the data grew over seven days.
struct Figures {
	connections: Option<i64>,
	size: Option<i64>,
	grown: Option<i64>,
}

async fn figures(s: &AppState, ctx: &TeamCtx, database: &Database) -> Figures {
	let target = Target::Database(database.project_id, database.id);
	let read = async |range| {
		metrics::extras(&s.db, ctx.user.id, ctx.team.id, target, range)
			.await
			.map(|extras| extras.points)
			.unwrap_or_default()
	};
	let hour = read(Range::Hour).await;
	let size = hour.iter().rev().find_map(|p| p.db_size);
	let first = read(Range::Week).await.iter().find_map(|p| p.db_size);
	Figures {
		connections: hour
			.iter()
			.rev()
			.find_map(|p| p.db_conns)
			.filter(|_| database.status == DatabaseStatus::Running),
		size,
		grown: size.zip(first).map(|(now, then)| now - then),
	}
}

/// The tiles under the tabs: connections, size, last backup (for those who may read
/// backups) and version.
async fn tiles(s: &AppState, ctx: &TeamCtx, database: &Database) -> Result<Markup, ServerError> {
	let figures = figures(s, ctx, database).await;
	let dash = || "\u{2014}".to_owned();
	let mut items = vec![
		(
			"Connections",
			figures.connections.map_or_else(dash, |c| c.to_string()),
			figures.connections.map(|_| "Open now".to_owned()),
		),
		(
			"Size",
			figures.size.map_or_else(dash, chrome::bytes),
			figures.grown.map(|grown| match grown.signum() {
				0 => "No change this week".to_owned(),
				sign => format!(
					"{}{} this week",
					if sign > 0 { "+" } else { "\u{2212}" },
					chrome::bytes(grown.abs())
				),
			}),
		),
	];
	if ctx.perms.can(Action::Read, Resource::Backup) && database.engine != EngineKind::Redis {
		let overview = backups::overview(
			&s.db,
			ctx.user.id,
			ctx.team.id,
			database.project_id,
			database.id,
		)
		.await?;
		let last = overview
			.entries
			.iter()
			.map(|e| &e.backup)
			.find(|b| b.status == BackupStatus::Succeeded);
		let (value, sub) = match last {
			Some(backup) => {
				let targets = targets::list(&s.db, ctx.user.id, ctx.team.id).await?;
				let to = targets
					.iter()
					.find(|t| Some(t.id) == backup.target_id)
					.map(|t| format!(" to {}", t.name));
				// The unit the Backups tab and the schedules table use for the same dump.
				let size = backup.size_bytes.map(human_size).unwrap_or_default();
				(
					recent(backup.created_at),
					format!("{size}{}", to.unwrap_or_default()),
				)
			}
			None => (
				"None".to_owned(),
				if database.backup_schedule.is_some() {
					"Waiting for the schedule".to_owned()
				} else {
					"No schedule".to_owned()
				},
			),
		};
		items.push(("Last backup", value, Some(sub)));
	}
	items.push((
		"Version",
		database.version.clone(),
		Some(engine_label(database.engine).to_owned()),
	));
	Ok(html! {
		div class="ui-joined" { (chrome::stats_with_sub("Database figures", &items)) }
	})
}

/// Who holds this database's address. `None` for those who may not read variables.
async fn who_connects(
	s: &AppState,
	ctx: &TeamCtx,
	database: &Database,
) -> Result<Option<Markup>, ServerError> {
	let consumers = match service::consumers(
		s,
		ctx.user.id,
		ctx.team.id,
		database.project_id,
		database.id,
	)
	.await
	{
		Ok(consumers) => consumers,
		Err(ServerError::Forbidden) => return Ok(None),
		Err(e) => return Err(e),
	};
	let project = super::project_url(ctx.team.id, database.project_id);
	let rows: Vec<Vec<Markup>> = consumers
		.iter()
		.map(|c| {
			vec![
				html! { a class="ui-link" href={ (project) "/apps/" (c.app) "/env" } { (c.name) } },
				html! {
					span class="ui-mono break-words" { (c.keys.join(", ")) }
				},
				html! { (badge(Tone::Neutral, if c.pooled { "PgBouncer" } else { "Direct" })) },
			]
		})
		.collect();
	Ok(Some(card(&html! {
		(card_section("Who connects", None, None))
		(card_content(&html! {
			@if rows.is_empty() {
				(empty_state("link", "No application points at this database.", Some("Link one on the project's canvas, or put its connection URL in a variable."), None))
			} @else {
				(table("db-consumers", "Applications that connect", &["App", "Uses", "Through"], &rows))
			}
		}))
	})))
}

/// The pooling card: the switch, the settings and what transaction mode breaks.
fn pooling(pooler: Option<&PoolerView>, base: &str) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/pooler"))
	);
	let signals = json!({
		"pool_on": pooler.is_some(),
		"pool_mode": pooler.map_or("transaction", |p| p.mode.as_str()),
		"pool_size": pooler.map_or_else(String::new, |p| p.pool_size.to_string()),
		"pool_clients": pooler.map_or_else(String::new, |p| p.max_client_conn.to_string()),
		"pool_port": pooler.and_then(|p| p.public_port).map_or_else(String::new, |p| p.to_string()),
	});
	card(&html! {
		(card_section("Pooling", None, None))
		(card_content(&html! {
			form id="pooling" class="flex flex-col gap-4" "data-signals"=(signals.to_string()) "data-on:submit"=(save) {
				label class="flex items-start justify-between gap-4" {
					span class="flex min-w-0 flex-col gap-0.5" {
						span class="text-sm font-medium" { "PgBouncer connection pooling" }
						span class="ui-hint" {
							"Puts a pooler in front of Postgres. Apps connect to it and share a small pool of real connections."
						}
					}
					input type="checkbox" role="switch" switch class=(SWITCH) checked[pooler.is_some()] "data-bind"="pool_on";
				}
				@if let Some(message) = pooler.and_then(|p| p.status_message.as_deref()) {
					(notice(BannerKind::Error, &html! { "The pooler is not running as set: " (message) }, None))
				}
				div class="ui-pool-fields" {
					label class=(LABEL) {
						"Pool mode"
						select class=(SELECT) "data-bind"="pool_mode" {
							option value="transaction" { "Transaction" }
							option value="session" { "Session" }
						}
					}
					label class=(LABEL) {
						"Pool size"
						input class=(INPUT) type="text" inputmode="numeric" placeholder="20" "data-bind"="pool_size";
					}
					label class=(LABEL) {
						"Max clients"
						input class=(INPUT) type="text" inputmode="numeric" placeholder="200" "data-bind"="pool_clients";
					}
				}
				@if let Some(p) = pooler {
					p class="ui-hint" {
						"Pool size up to " (p.max_pool_size) ", clients up to " (p.max_client_conn_ceiling)
						", from the database's max_connections."
					}
				}
				label class=(LABEL) {
					"Public port of the pooler"
					input class=(INPUT) type="text" inputmode="numeric" placeholder="Not published" "data-bind"="pool_port";
					span class="ui-hint" { "Separate from the database's own public port, and off unless set here." }
				}
				(notice(BannerKind::Info, &html! {
					"Transaction mode breaks " code { "LISTEN" } ", session " code { "SET" } ", SQL "
					code { "PREPARE" } ", session advisory locks and " code { "WITH HOLD" }
					" cursors; drivers' protocol-level prepared statements work. Use the direct string for migrations."
				}, None))
				p class="text-sm text-destructive" role="alert" "data-show"="$_error" "data-text"="$_error" style="display: none" {}
				div class="flex justify-end" {
					button type="submit" class=(BUTTON) { "Save pooling" }
				}
			}
		}))
	})
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(clippy::struct_field_names, reason = "the names of the page's signals")]
struct PoolingSignals {
	pool_on: bool,
	pool_mode: String,
	#[serde(deserialize_with = "lenient")]
	pool_size: String,
	#[serde(deserialize_with = "lenient")]
	pool_clients: String,
	#[serde(deserialize_with = "lenient")]
	pool_port: String,
}

impl PoolingSignals {
	fn input(&self) -> Result<PoolerInput, ServerError> {
		Ok(PoolerInput {
			mode: if self.pool_mode == PoolMode::Session.as_str() {
				PoolMode::Session
			} else {
				PoolMode::Transaction
			},
			pool_size: number(&self.pool_size, "Pool size")?,
			max_client_conn: number(&self.pool_clients, "Max clients")?,
			public_port: number(&self.pool_port, "Public port")?,
		})
	}
}

async fn save_pooling(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((team, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
	ReadSignals(sig): ReadSignals<PoolingSignals>,
) -> Response {
	let user = ctx.user.id;
	let result = async {
		if sig.pool_on {
			pooler::configure(&s, user, ctx.team.id, project, database, sig.input()?)
				.await
				.map(|_| ())
		} else {
			pooler::disable(&s, user, ctx.team.id, project, database).await
		}
	}
	.await;
	match result {
		Ok(()) => sse::redirect(&database_url(team, project, database)).into_response(),
		Err(e) => error::action(&e),
	}
}

/// What the latest job is doing, when it needs saying: one line that leads to its log.
fn job_notice(d: &DatabaseDetail, base: &str) -> Option<Markup> {
	let (_, status) = d.job.as_ref()?;
	let (kind, word) = match status {
		JobStatus::Queued | JobStatus::Running => {
			(BannerKind::Info, "A job is running on this database.")
		}
		JobStatus::Failed => (BannerKind::Error, "The latest job on this database failed."),
		_ => return None,
	};
	Some(notice(
		kind,
		&html! { (word) },
		Some(
			&html! { a class=(button_class(Variant::Outline, Size::Sm)) href={ (base) "/logs" } { "See the job log" } },
		),
	))
}

async fn general_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> Result<Markup, Response> {
	let (project, d) = load(&s, &ctx, project, database).await?;
	let database = &d.database;
	let fail = |e: ServerError| error::page(&ctx, &e);
	let base = database_url(ctx.team.id, project.id, database.id);
	let tiles = tiles(&s, &ctx, database).await.map_err(fail)?;
	let consumers = who_connects(&s, &ctx, database).await.map_err(fail)?;
	let connection = if Tab::Connection.allowed(&ctx) {
		let info = service::connection_info(&s, ctx.user.id, ctx.team.id, project.id, database.id)
			.await
			.map_err(fail)?;
		Some(connection::card_of(info.as_ref(), database, &base))
	} else {
		None
	};
	let can_pool = database.engine == EngineKind::Postgres && connection.is_some();
	let pooler = if can_pool {
		pooler::view(&s, ctx.user.id, ctx.team.id, project.id, database.id)
			.await
			.map_err(fail)?
	} else {
		None
	};

	let content = html! {
		div class="flex flex-col gap-6" {
			@if let Some(notice) = job_notice(&d, &base) { (notice) }
			(tiles)
			@if let Some(connection) = &connection {
				@if can_pool {
					(grid_2(&html! { (pooling(pooler.as_ref(), &base)) (connection) }))
				} @else {
					(connection)
				}
			}
			@if let Some(consumers) = &consumers { (consumers) }
		}
	};
	Ok(page(&s, &ctx, &project, &d, Tab::General, &content).await)
}

/// Settings, General: the port and limits (for those who may change them) and what the
/// database is.
async fn settings_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> Result<Markup, Response> {
	let (project, d) = load(&s, &ctx, project, database).await?;
	let database = &d.database;
	let why = placed(&s, Kind::Database, database.id.0).await;
	let base = database_url(ctx.team.id, project.id, database.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Database);
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/settings"))
	);
	let details = card(&html! {
		(card_section("Details", None, None))
		(card_content(&html! {
			dl class="ui-facts ui-facts-col" {
				(fact("Engine", engine_label(database.engine)))
				(fact("Version", &database.version))
				div {
					dt { "Server" }
					dd { (d.server_name) (placed_note(why.as_ref())) }
				}
				(fact("Public port", &database.public_port.map_or_else(|| "Not published".to_owned(), |p| p.to_string())))
				(fact("Memory limit", &database.memory_limit_mb.map_or_else(|| "No limit".to_owned(), |m| format!("{m} MB"))))
				(fact("CPU limit", &database.cpu_limit.map_or_else(|| "No limit".to_owned(), |c| format!("{c} cores"))))
			}
		}))
	});
	let content = html! {
		@if can_update {
			div class="ui-two" {
				form "data-on:submit"=(save) {
					(card(&html! {
						(card_section("Network and limits", Some("Changing the public port or a limit recreates the container; its data is kept."), None))
						(card_content(&html! {
							label class=(LABEL) {
								"Public port"
								input class=(INPUT) type="text" inputmode="numeric" placeholder="Not published" "data-bind:public_port";
								span class="ui-hint" { "Publishes the database on the server's host, 1024 to 65535. Leave empty to keep it reachable only by your applications." }
							}
							div class="ui-pair" {
								label class=(LABEL) {
									"Memory limit in MB"
									input class=(INPUT) type="text" inputmode="numeric" placeholder="No limit" "data-bind:memory_limit_mb";
								}
								label class=(LABEL) {
									"CPU limit in cores"
									input class=(INPUT) type="text" inputmode="decimal" placeholder="No limit" "data-bind:cpu_limit";
								}
							}
						}))
					}))
					(save_bar(&["public_port", "memory_limit_mb", "cpu_limit"]))
				}
				(details)
			}
		} @else {
			(details)
		}
	};
	Ok(page(&s, &ctx, &project, &d, Tab::Settings, &content).await)
}

fn fact(label: &str, value: &str) -> Markup {
	html! {
		div {
			dt { (label) }
			dd { (value) }
		}
	}
}

async fn job_log_stream(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> Response {
	match service::latest_job(&s.db, ctx.user.id, ctx.team.id, project, database).await {
		Ok(job) => job_log(
			&s,
			job,
			"job-log",
			StreamAccess::watch(&s, token, ctx.user.id, ctx.team.id),
		),
		Err(e) => log_failure("job-log", &e),
	}
}

/// A log stream that could not start: say so inside the log and stop the "Live" indicator.
pub(super) fn log_failure(target: &str, e: &ServerError) -> Response {
	let message = error::message(e);
	let line = html! {
		div class="break-all whitespace-pre-wrap text-muted-foreground" { (message) }
	};
	sse::patch_into(&format!("#{target}"), ElementPatchMode::Append, &line)
		.and(sse::signals(&json!({ "_live": false })))
		.into_response()
}

// --- settings -----------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct SettingsSignals {
	#[serde(deserialize_with = "lenient")]
	public_port: String,
	#[serde(deserialize_with = "lenient")]
	memory_limit_mb: String,
	#[serde(deserialize_with = "lenient")]
	cpu_limit: String,
	#[serde(deserialize_with = "lenient")]
	backup_target_id: String,
	backup_schedule: String,
	#[serde(deserialize_with = "lenient")]
	backup_keep: String,
	pitr_enabled: bool,
	pitr_base_schedule: String,
}

impl SettingsSignals {
	pub(crate) fn schedule(&self) -> Option<&str> {
		let schedule = self.backup_schedule.trim();
		(!schedule.is_empty()).then_some(schedule)
	}

	pub(crate) fn input(&self) -> Result<SettingsInput, ServerError> {
		Ok(SettingsInput {
			public_port: number(&self.public_port, "Public port")?,
			memory_limit_mb: number(&self.memory_limit_mb, "Memory limit")?,
			cpu_limit: number(&self.cpu_limit, "CPU limit")?,
			backup_target_id: id(&self.backup_target_id, "backup target", BackupTargetId)?,
			backup_schedule: self.schedule().map(str::to_owned),
			backup_keep: number(&self.backup_keep, "Backups to keep")?,
			pitr_enabled: Some(self.pitr_enabled),
			pitr_base_schedule: Some(self.pitr_base_schedule.trim().to_owned())
				.filter(|schedule| !schedule.is_empty()),
		})
	}
}

/// What the schedule field says under it: nothing set, the next three runs, or why the
/// expression is not valid.
pub(crate) fn schedule_hint(schedule: Option<&Result<Vec<OffsetDateTime>, String>>) -> Markup {
	html! {
		div id="schedule-hint" class="text-sm font-normal" role="status" {
			@match schedule {
				None => p class="text-muted-foreground" { "No schedule: backups run only when you start them." },
				Some(Ok(runs)) => {
					p class="text-muted-foreground" { "Next runs" }
					ol class="mt-1 flex flex-col gap-0.5 font-mono text-xs text-muted-foreground" {
						@for run in runs { li { (when(*run)) } }
					}
				},
				Some(Err(why)) => p class="text-destructive" { "Not a valid schedule: " (why) },
			}
		}
	}
}

async fn schedule_preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
	ReadSignals(sig): ReadSignals<SettingsSignals>,
) -> Response {
	let Some(schedule) = sig.schedule() else {
		return sse::patch(&schedule_hint(None)).into_response();
	};
	match service::preview_schedule(&s.db, ctx.user.id, ctx.team.id, project, database, schedule)
		.await
	{
		Ok(result) => sse::patch(&schedule_hint(Some(&result))).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
	ReadSignals(sig): ReadSignals<SettingsSignals>,
) -> Response {
	let result = async {
		let input = sig.input()?;
		// A bad cron is the field's problem; say it under the field.
		let runs = sig
			.schedule()
			.map(|schedule| service::upcoming_runs(schedule, service::PREVIEW_RUNS));
		if let Some(Err(_)) = &runs {
			return Ok(Err(schedule_hint(runs.as_ref())));
		}
		let saved =
			service::update_settings(&s, ctx.user.id, ctx.team.id, project, database, input)
				.await?;
		Ok::<_, ServerError>(Ok((saved, runs)))
	}
	.await;
	match result {
		Ok(Err(hint)) => sse::patch(&hint)
			.and(sse::signals(&json!({ "_error": "" })))
			.into_response(),
		Ok(Ok(((updated, true), _))) => reloaded(&ctx, &updated),
		Ok(Ok(((_, false), runs))) => sse::patch(&schedule_hint(runs.as_ref()))
			.and(sse::signals(&json!({ "_error": "" })))
			.and(sse::toast("Settings saved"))
			.and(save_bar_saved())
			.into_response(),
		Err(e) => error::action(&e),
	}
}
