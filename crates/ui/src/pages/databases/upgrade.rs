//! The Upgrade tab of a Postgres database: the preflight, the upgrade while it runs, and the
//! last one with its roll back while the old data is kept.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::Input;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use super::{Tab, action_error, database_url, forbid_unless_allowed, load, page};
use crate::components::{dialog, empty_state, glyph, icon};
use crate::error;
use crate::extract::TeamCtx;
use crate::sse;
use crate::sse::js_string;
use crate::status::poll;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::databases::Database;
use podkit_core::databases::service;
use podkit_core::databases::upgrade::preflight::Level;
use podkit_core::databases::upgrade::{self, Phase, RETENTION_DAYS, Report, Upgrade};
use podkit_core::error::ServerError;
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::state::AppState;

const DB: &str = "/teams/{team_id}/projects/{project_id}/databases/{database_id}";

pub fn router() -> Router<AppState> {
	Router::new()
		.route(&format!("{DB}/upgrade"), get(upgrade_page).post(start))
		.route(&format!("{DB}/upgrade/state"), get(state_fragment))
		.route(&format!("{DB}/upgrade/preflight"), post(preflight))
		.route(&format!("{DB}/upgrade/rollback"), post(roll_back))
		.route(&format!("{DB}/upgrade/delete-copy"), post(delete_copy))
}

const ROLLBACK: Id<'static> = Id::new("rollback-dialog");
const DELETE_COPY: Id<'static> = Id::new("delete-copy-dialog");

type DbPath = Path<(TeamId, ProjectId, DatabaseId)>;

#[derive(Deserialize)]
struct Version {
	version: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UpgradeSignals {
	upgrade_ack: bool,
	upgrade_confirm: String,
}

/// What a phase reads as.
fn phase_words(u: &Upgrade) -> String {
	let (from, to) = (&u.from_version, &u.to_version);
	match u.phase {
		Phase::Queued => "Waiting to start.".to_owned(),
		Phase::Preparing => "Checking and backing up. Nothing has changed yet.".to_owned(),
		Phase::Copying => {
			format!("Copying into PostgreSQL {to}. The database is offline until it ends.")
		}
		Phase::Swapped => format!("Starting PostgreSQL {to}."),
		Phase::Reverting => format!("The copy failed. Starting PostgreSQL {from} again."),
		Phase::RollingBack => format!("Rolling back to PostgreSQL {from}."),
		Phase::Done => "Upgraded.".to_owned(),
		Phase::Failed => format!("Failed. PostgreSQL {from} kept running."),
		Phase::RolledBack => format!("Rolled back to PostgreSQL {from}."),
	}
}

/// The four things the preflight looks at, before it has run.
fn not_run() -> Markup {
	html! {
		ul class="ui-preflight" {
			@for (title, what) in [
				("Enough disk for a copy", "The server needs room for a second copy of the data."),
				("A backup", "Taken and restore tested before anything changes, when a target is set."),
				("Extensions support the new version", "An extension the new image lacks blocks the upgrade."),
				("Applications that connect", "They lose their connections while the upgrade runs."),
			] {
				li {
					span class="ui-check-state" { "Not run" }
					span {
						b { (title) }
						span class="cn-help" { (what) }
					}
				}
			}
		}
	}
}

fn run_button(base: &str, version: &str, again: bool) -> Markup {
	let post = format!(
		"@post({})",
		js_string(&format!("{base}/upgrade/preflight?version={version}"))
	);
	Button::new(if again {
		"Run preflight again"
	} else {
		"Run preflight"
	})
	.icon(glyph("refresh-cw"))
	.attr("data-on:click", post)
	.flag("data-indicator:_checking")
	.attr("data-attr:disabled", "$_checking")
	.attr("data-busy-label", "Checking\u{2026}")
	.render()
}

/// The findings, and the button that starts the upgrade when nothing blocks it.
fn findings(base: &str, report: &Report, consumers: &[String]) -> Markup {
	let start = format!(
		"@post({})",
		js_string(&format!("{base}/upgrade?version={}", report.to_version))
	);
	let blocked = report.has(Level::Block);
	let warned = report.has(Level::Warning);
	let label = format!("Upgrade to {}", report.to_version);
	let mut upgrade = Button::new(&label)
		.variant(Variant::Primary)
		.disabled(blocked)
		.flag("data-indicator:_acting");
	if !blocked {
		upgrade = upgrade.attr("data-on:click", start);
		if warned {
			upgrade = upgrade.attr("data-attr:disabled", "!$upgrade_ack || $_acting");
		}
	}
	html! {
		div id="db-preflight" class="flex flex-col gap-4" {
			ul class="ui-preflight" {
				@for f in &report.findings {
					li {
						@match f.level {
							Level::Pass => span class="ui-check-state" data-level="pass" { (icon("check")) "Pass" },
							Level::Warning => span class="ui-check-state" data-level="warning" { (icon("triangle-alert")) "Warning" },
							Level::Block => span class="ui-check-state" data-level="block" { (icon("x")) "Blocks the upgrade" },
						}
						span {
							b { (f.title) }
							span class="cn-help" { (f.detail) }
						}
					}
				}
			}
			@if !consumers.is_empty() {
				p class="cn-help" { "Applications that connect: " (consumers.join(", ")) "." }
			}
			@if warned && !blocked {
				(Checkbox::new(Label("I have read the warnings"), "upgrade_ack").flag("data-bind:upgrade_ack"))
			}
			div class="flex flex-wrap justify-end gap-3" {
				(run_button(base, &report.to_version, true))
				(upgrade)
			}
		}
	}
}

/// The last upgrade: how it went, and what can still be done with the copy that is kept.
fn last_upgrade(ctx: &TeamCtx, database: &Database, base: &str, last: Option<&Upgrade>) -> Markup {
	let can = |action| ctx.perms.can(action, Resource::DatabaseUpgrade);
	let body = html! {
			@if let Some(u) = last {
				div class="flex flex-col gap-3" {
					p {
						b { (u.from_version) " \u{2192} " (u.to_version) }
						" \u{b7} " (fmt::recent(u.created_at))
					}
					p role="status" { (phase_words(u)) }
					@if let Some(e) = &u.error {
						p class="text-sm text-destructive" { (e) }
					}
					@if let (Some(version), Some(until)) = (u.kept_version(), u.kept_until) {
						@if !u.phase.open() && until > time::OffsetDateTime::now_utc() {
							p class="cn-help" { "The PostgreSQL " (version) " data is kept until " (fmt::utc(until)) "." }
						}
					}
					div class="flex flex-wrap gap-3" {
						@if u.can_roll_back() && can(Action::Update) {
							(Button::new(&format!("Roll back to {}", u.from_version))
								.icon(glyph("rotate-ccw"))
								.opens(ROLLBACK))
							(roll_back_dialog(database, base, u))
						}
						@if let Some(version) = u.kept_version() {
							@if !u.phase.open() && u.kept_until.is_some_and(|t| t > time::OffsetDateTime::now_utc()) && can(Action::Delete) {
								(Button::new(&format!("Delete {version} data now"))
									.variant(Variant::Danger)
									.icon(glyph("trash-2"))
									.opens(DELETE_COPY))
								(delete_dialog(base, version))
							}
						}
					}
				}
			} @else {
				(empty_state("rotate-ccw", "No upgrade yet", Some("Roll back is available while the old data directory exists."), None))
			}
	};
	let kept =
		format!("After an upgrade the old data directory is kept for {RETENTION_DAYS} days.");
	Card::new()
		.title("Last upgrade")
		.description(&kept)
		.body(body)
		.render()
}

fn roll_back_dialog(database: &Database, base: &str, u: &Upgrade) -> Markup {
	let post = format!("@post({})", js_string(&format!("{base}/upgrade/rollback")));
	dialog(
		ROLLBACK.as_str(),
		&format!("Roll back to PostgreSQL {}?", u.from_version),
		Some("Everything written since the upgrade is lost. The database is offline meanwhile."),
		&Input::new(
			Label(&format!("Type {} to confirm", database.name)),
			"upgrade_confirm",
		)
		.autocomplete("off")
		.flag("data-bind:upgrade_confirm")
		.render(),
		&html! {
			(Button::new("Cancel").closes(ROLLBACK))
			(Button::new("Roll back")
				.variant(Variant::DangerSolid)
				.attr("data-on:click", post)
				.flag("data-indicator:_acting")
				.attr("data-attr:disabled", format_args!("$_acting || $upgrade_confirm !== {}", js_string(&database.name))))
		},
	)
}

fn delete_dialog(base: &str, version: &str) -> Markup {
	let post = format!(
		"@post({})",
		js_string(&format!("{base}/upgrade/delete-copy"))
	);
	dialog(
		DELETE_COPY.as_str(),
		&format!("Delete the PostgreSQL {version} data?"),
		Some("It cannot be brought back, and there is no rolling back afterwards."),
		&html! {},
		&html! {
			(Button::new("Keep it").closes(DELETE_COPY))
			(Button::new("Delete")
				.variant(Variant::DangerSolid)
				.attr("data-on:click", post)
				.flag("data-indicator:_acting")
				.attr("data-attr:disabled", "$_acting"))
		},
	)
}

/// Everything under the tabs.
fn content(ctx: &TeamCtx, database: &Database, base: &str, last: Option<&Upgrade>) -> Markup {
	let targets = upgrade::targets(database);
	let open = last.filter(|u| u.phase.open());
	let can_start = ctx.perms.can(Action::Create, Resource::DatabaseUpgrade);
	let to = open
		.map(|u| u.to_version.as_str())
		.or_else(|| targets.first().copied());
	html! {
		div id="db-upgrade" class="flex flex-col gap-6"
			data-signals=(json!({ "upgrade_ack": false, "upgrade_confirm": "" }).to_string()) {
			(poll(&format!("{base}/upgrade/state"), open.is_some()))
			(Card::new()
				.title("Major version upgrade")
				.description("The data is copied into a new volume. Nothing changes until you start.")
				.body(html! {
					div class="flex flex-col gap-4" {
					div class="ui-upgrade-path" {
						div {
							span class="cn-help" { "From" }
							b { "PostgreSQL " (open.map_or(database.version.as_str(), |u| u.from_version.as_str())) }
						}
						(icon("chevron-right"))
						div {
							span class="cn-help" { "To" }
							b {
								@if let Some(to) = to { "PostgreSQL " (to) } @else { "No newer version yet" }
							}
						}
					}
					@if let Some(u) = open {
						p role="status" { (phase_words(u)) }
						@if let Some(message) = &database.status_message {
							p class="text-sm text-destructive" { (message) }
						}
					} @else if let Some(to) = targets.first() {
						div id="db-preflight" class="flex flex-col gap-4" {
							(not_run())
							@if can_start {
								div class="flex flex-wrap justify-end gap-3" { (run_button(base, to, false)) }
							}
						}
					}
				}
				}))
			(last_upgrade(ctx, database, base, last))
		}
	}
}

async fn current(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
) -> Result<(Database, Option<Upgrade>), ServerError> {
	upgrade::status(s, ctx.user.id, ctx.team.id, project, database).await
}

async fn upgrade_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Upgrade)?;
	let (project, d) = load(&s, &ctx, project, database).await?;
	if !Tab::Upgrade.applies(d.database.engine) {
		return Err(error::page(&ctx, &ServerError::DatabaseNotFound));
	}
	let (found, last) = current(&s, &ctx, project.id, d.database.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = database_url(ctx.team.id, project.id, found.id);
	let content = content(&ctx, &found, &base, last.as_ref());
	Ok(page(&s, &ctx, &project, &d, Tab::Upgrade, &content).await)
}

/// What the page polls while an upgrade is open. When it ends the whole page is read again,
/// since the head shows the version and the state.
async fn state_fragment(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
) -> Response {
	match current(&s, &ctx, project, database).await {
		Ok((database, last)) if last.as_ref().is_some_and(|u| u.phase.open()) => {
			let base = database_url(ctx.team.id, database.project_id, database.id);
			sse::patch(&content(&ctx, &database, &base, last.as_ref())).into_response()
		}
		Ok(_) => sse::reload().into_response(),
		Err(e) => action_error(&error::message(&e)).into_response(),
	}
}

/// The applications that hold the database's address, when the person may know.
async fn consumer_names(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
) -> Vec<String> {
	service::consumers(s, ctx.user.id, ctx.team.id, project, database)
		.await
		.map(|found| found.into_iter().map(|c| c.name).collect())
		.unwrap_or_default()
}

async fn preflight(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	Query(q): Query<Version>,
) -> Response {
	let checked =
		upgrade::run_preflight(&s, ctx.user.id, ctx.team.id, project, database, &q.version).await;
	match checked {
		Ok(report) => {
			let consumers = consumer_names(&s, &ctx, project, database).await;
			let base = database_url(ctx.team.id, project, database);
			sse::signals(&json!({ "_action_error": "", "upgrade_ack": false }))
				.and(sse::patch(&findings(&base, &report, &consumers)))
				.into_response()
		}
		Err(e) => action_error(&error::message(&e)).into_response(),
	}
}

fn done(result: Result<(), ServerError>) -> Response {
	match result {
		Ok(()) => sse::reload().into_response(),
		Err(e) => action_error(&error::message(&e)).into_response(),
	}
}

async fn start(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	Query(q): Query<Version>,
	datastar::axum::ReadSignals(signals): datastar::axum::ReadSignals<UpgradeSignals>,
) -> Response {
	done(
		upgrade::start(
			&s,
			ctx.user.id,
			ctx.team.id,
			project,
			database,
			&q.version,
			signals.upgrade_ack,
		)
		.await
		.map(drop),
	)
}

async fn roll_back(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	datastar::axum::ReadSignals(signals): datastar::axum::ReadSignals<UpgradeSignals>,
) -> Response {
	done(
		upgrade::roll_back(
			&s,
			ctx.user.id,
			ctx.team.id,
			project,
			database,
			&signals.upgrade_confirm,
		)
		.await
		.map(drop),
	)
}

async fn delete_copy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
) -> Response {
	done(upgrade::delete_kept(&s, ctx.user.id, ctx.team.id, project, database).await)
}

#[cfg(test)]
mod unit {
	use podkit_core::databases::upgrade::preflight::Finding;

	use super::*;

	fn button(levels: &[Level]) -> String {
		let report = Report {
			from_version: "17".to_owned(),
			to_version: "18".to_owned(),
			findings: levels
				.iter()
				.map(|level| Finding {
					title: "Extensions",
					level: *level,
					detail: "pgvector".to_owned(),
				})
				.collect(),
			bytes: 0,
			downtime_secs: 0,
		};
		let html = findings("/d", &report, &[]).into_string();
		let end = html.find("<span>Upgrade to 18</span>").unwrap();
		html[html[..end].rfind("<button").unwrap()..end].to_owned()
	}

	#[test]
	fn the_upgrade_button_is_guarded_by_what_the_preflight_found() {
		let blocked = button(&[Level::Block]);
		assert!(blocked.contains(" disabled"), "{blocked}");
		assert!(!blocked.contains("data-on:click"), "{blocked}");
		let warned = button(&[Level::Warning]);
		assert!(
			warned.contains("data-attr:disabled=\"!$upgrade_ack || $_acting\""),
			"{warned}"
		);
		let clean = button(&[Level::Pass]);
		assert!(clean.contains("/d/upgrade?version=18"), "{clean}");
		assert!(!clean.contains("disabled"), "{clean}");
	}
}
