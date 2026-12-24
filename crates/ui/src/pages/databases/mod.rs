//! Database pages: an Operate surface, the resource page of one database.
//!
//! A head (engine logo, kind, name with its status, then address, server and size, with
//! Restart, Open console and a menu) over a row of tabs, each a page of its own: Overview
//! (figures, pooling, the connection strings and who connects), Data (designed, coming
//! later), Backups (see `pages::backups`), Upgrade, Monitoring, Logs (with the latest job)
//! and Settings, whose pages are the port and limits, the networks, security, the Quadlet
//! units, the terminal, and the identifiers with the danger zone. The create flow is one
//! page, `create`.
//!
//! The password is write-only in spirit: no page and no signal carries it. It exists in the
//! response to the **Reveal** action and nowhere else, and that response may not be stored.

use axum::Router;
use maud::{Markup, html};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::components::{TabItem, copy_field, tabs_with_soon};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::databases::service::DatabaseDetail;
use podkit_core::databases::{Database, EngineKind};
use podkit_core::error::ServerError;
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::jobs::JobStatus;
use podkit_core::projects;
use podkit_core::projects::Project;
use podkit_core::state::AppState;

mod advanced;
mod coming;
mod connection;
mod create;
mod general;
mod header;
mod logs;
mod monitoring;
mod networks_tab;
mod quadlet_tab;

mod security;
mod terminal_tab;
mod upgrade;
pub(crate) use general::{SettingsSignals, schedule_hint};
pub(crate) use header::{reloaded, resource_head};

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	Router::new()
		.merge(create::router())
		.merge(header::router())
		.merge(general::router())
		.merge(connection::router())
		.merge(logs::router())
		.merge(terminal_tab::router())
		.merge(monitoring::router())
		.merge(networks_tab::router())
		.merge(security::router())
		.merge(quadlet_tab::router())
		.merge(advanced::router())
		.merge(coming::router())
		.merge(upgrade::router())
}

// --- urls and small pieces ----------------------------------------------------

pub fn project_url(team: TeamId, project: ProjectId) -> String {
	format!("/teams/{team}/projects/{project}")
}

fn databases_url(team: TeamId, project: ProjectId) -> String {
	format!("{}/databases", project_url(team, project))
}

pub fn database_url(team: TeamId, project: ProjectId, database: DatabaseId) -> String {
	format!("{}/{database}", databases_url(team, project))
}

fn crumbs<'a>(ctx: &TeamCtx, project: &'a Project, last: &'a str) -> Vec<Crumb<'a>> {
	vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(
			project.name.as_str(),
			Some(project_url(ctx.team.id, project.id)),
		),
		(last, None),
	]
}

pub fn engine_label(engine: EngineKind) -> &'static str {
	match engine {
		EngineKind::Postgres => "PostgreSQL",
		EngineKind::Mysql => "MySQL",
		EngineKind::Mongodb => "MongoDB",
		EngineKind::Redis => "Redis",
	}
}

pub fn engine_value(engine: EngineKind) -> &'static str {
	match engine {
		EngineKind::Postgres => "postgres",
		EngineKind::Mysql => "mysql",
		EngineKind::Mongodb => "mongodb",
		EngineKind::Redis => "redis",
	}
}

const ENGINES: [EngineKind; 4] = [
	EngineKind::Postgres,
	EngineKind::Mysql,
	EngineKind::Mongodb,
	EngineKind::Redis,
];

fn parse_engine(raw: &str) -> Result<EngineKind, ServerError> {
	ENGINES
		.into_iter()
		.find(|e| engine_value(*e) == raw)
		.ok_or_else(|| ServerError::Validation("Pick an engine.".to_owned()))
}

/// `2026-11-18 03:00 UTC`.
pub(crate) fn when(t: OffsetDateTime) -> String {
	format!(
		"{:04}-{:02}-{:02} {:02}:{:02} UTC",
		t.year(),
		u8::from(t.month()),
		t.day(),
		t.hour(),
		t.minute()
	)
}

/// `03:00 UTC` today, `Nov 18` earlier this year, `2025-11-18` before that.
pub(crate) fn recent(t: OffsetDateTime) -> String {
	let now = OffsetDateTime::now_utc();
	if t.date() == now.date() {
		format!("{:02}:{:02} UTC", t.hour(), t.minute())
	} else if t.year() == now.year() {
		format!("{} {}", &t.month().to_string()[..3], t.day())
	} else {
		t.date().to_string()
	}
}

/// A signal value as text, whether Datastar sent it as a string, a number or nothing.
fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
	Ok(match Value::deserialize(d)? {
		Value::String(s) => s,
		Value::Number(n) => n.to_string(),
		_ => String::new(),
	})
}

fn number<T: std::str::FromStr>(raw: &str, what: &str) -> Result<Option<T>, ServerError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	raw.parse()
		.map(Some)
		.map_err(|_| ServerError::Validation(format!("{what} must be a number.")))
}

fn id<T>(raw: &str, what: &str, make: fn(i64) -> T) -> Result<Option<T>, ServerError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	raw.parse::<i64>()
		.map(|n| Some(make(n)))
		.map_err(|_| ServerError::Validation(format!("Pick a valid {what}.")))
}

/// A read-only field with a button that copies its value (`field::copy_field`: the
/// Clipboard API where the page is a secure context, a selected input over plain HTTP).
pub(crate) fn copy_row(label: &str, value: &str) -> Markup {
	let id: String = label
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() {
				c.to_ascii_lowercase()
			} else {
				'-'
			}
		})
		.collect();
	copy_field(&format!("copy-{id}"), label, value)
}

/// What a refusal of an action reads as in the header's error line.
pub(crate) fn action_error(msg: &str) -> sse::Events {
	sse::signals(&json!({ "_action_error": msg }))
}

// --- the tabs ---------------------------------------------------------------------------

/// Every page of a database. The row shows the design's seven; what used to be tabs of their
/// own (networks, security, quadlet, terminal and the danger zone) are the pages of
/// **Settings**, at the addresses they always had.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
	General,
	Data,
	Connection,
	Backups,
	Upgrade,
	Monitoring,
	Logs,
	Settings,
	Networks,
	Security,
	Terminal,
	Quadlet,
	Advanced,
}

impl Tab {
	const ROW: [Self; 7] = [
		Self::General,
		Self::Data,
		Self::Backups,
		Self::Upgrade,
		Self::Monitoring,
		Self::Logs,
		Self::Settings,
	];

	const SETTINGS: [Self; 6] = [
		Self::Settings,
		Self::Networks,
		Self::Security,
		Self::Quadlet,
		Self::Terminal,
		Self::Advanced,
	];

	const fn label(self) -> &'static str {
		match self {
			Self::General => "Overview",
			Self::Data => "Data",
			Self::Connection => "Connection",
			Self::Backups => "Backups",
			Self::Upgrade => "Upgrade",
			Self::Monitoring => "Monitoring",
			Self::Logs => "Logs",
			Self::Settings => "Settings",
			Self::Networks => "Networks",
			Self::Security => "Security",
			Self::Terminal => "Terminal",
			Self::Quadlet => "Quadlet",
			Self::Advanced => "Advanced",
		}
	}

	/// The path under the database's page.
	const fn path(self) -> &'static str {
		match self {
			Self::General => "",
			Self::Data => "/data",
			Self::Connection => "/connection",
			Self::Backups => "/backups",
			Self::Upgrade => "/upgrade",
			Self::Monitoring => "/monitoring",
			Self::Logs => "/logs",
			Self::Settings => "/settings",
			Self::Networks => "/networks",
			Self::Security => "/security",
			Self::Terminal => "/terminal",
			Self::Quadlet => "/quadlet",
			Self::Advanced => "/advanced",
		}
	}

	/// Whether the design has this page for the engine: tables for the SQL engines, the
	/// major upgrade for PostgreSQL.
	pub(crate) const fn applies(self, engine: EngineKind) -> bool {
		match self {
			Self::Data => matches!(engine, EngineKind::Postgres | EngineKind::Mysql),
			Self::Upgrade => matches!(engine, EngineKind::Postgres),
			_ => true,
		}
	}

	/// What a person must be allowed for the tab to be shown (and its page to open). The
	/// rows of tables are as sensitive as the password, so they need the same permission as
	/// the connection strings. An upgrade has a permission of its own.
	pub(crate) fn allowed(self, ctx: &TeamCtx) -> bool {
		let can = |action, resource| ctx.perms.can(action, resource);
		match self {
			Self::General | Self::Logs | Self::Settings => true,
			Self::Terminal => can(Action::Create, Resource::Terminal),
			Self::Connection | Self::Data => can(Action::Update, Resource::Database),
			Self::Upgrade => can(Action::Read, Resource::DatabaseUpgrade),
			Self::Backups => can(Action::Read, Resource::Backup),
			Self::Monitoring | Self::Networks => can(Action::Read, Resource::Database),
			Self::Security => can(Action::Read, Resource::Scan),
			Self::Quadlet => crate::pages::quadlet::tab_allowed(ctx, Resource::Database),
			Self::Advanced => {
				can(Action::Update, Resource::Database) || can(Action::Delete, Resource::Database)
			}
		}
	}
}

fn tab_row(ctx: &TeamCtx, database: &Database, active: Tab) -> Markup {
	let base = database_url(ctx.team.id, database.project_id, database.id);
	let shown = |t: &Tab| t.allowed(ctx) && t.applies(database.engine);
	let in_settings = Tab::SETTINGS.contains(&active);
	let links: Vec<(Tab, String)> = Tab::ROW
		.into_iter()
		.filter(shown)
		.map(|t| (t, format!("{base}{}", t.path())))
		.collect();
	let items: Vec<TabItem<'_>> = links
		.iter()
		.map(|(tab, href)| TabItem {
			label: tab.label(),
			href,
			current: *tab == active || (in_settings && *tab == Tab::Settings),
		})
		.collect();
	html! {
		(tabs_with_soon("Database sections", &items, &["Data"]))
		@if in_settings {
			nav class="ui-range ui-subnav" aria-label="Database settings" {
				@for tab in Tab::SETTINGS.into_iter().filter(shown) {
					a class="ui-range-link" href={ (base) (tab.path()) }
						aria-current=[(tab == active).then_some("page")] {
						@if tab == Tab::Settings { "General" } @else { (tab.label()) }
					}
				}
			}
		}
	}
}

/// A tab's page that needs `tab.allowed` before anything is read.
pub(crate) fn forbid_unless_allowed(
	ctx: &TeamCtx,
	tab: Tab,
) -> Result<(), axum::response::Response> {
	if tab.allowed(ctx) {
		Ok(())
	} else {
		Err(error::page(ctx, &ServerError::Forbidden))
	}
}

// --- loading and the frame -----------------------------------------------------------------

pub(crate) async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
) -> Result<(Project, DatabaseDetail), axum::response::Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let detail = podkit_core::databases::service::detail(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		project.id,
		database,
	)
	.await
	.map_err(fail)?;
	Ok((project, detail))
}

/// True while the status, or a queued or running job, can still change it.
pub(crate) fn busy(d: &DatabaseDetail) -> bool {
	use crate::status::Status;
	d.database.status.in_flight()
		|| matches!(d.job, Some((_, JobStatus::Queued | JobStatus::Running)))
}

/// What every tab's signals start as: the saved settings (the General and Backups forms
/// post them all together), and the slots the header, the dialogs and the actions use.
fn frame_signals(database: &Database) -> String {
	let text = |n: Option<String>| n.unwrap_or_default();
	json!({
		"public_port": text(database.public_port.map(|n| n.to_string())),
		"memory_limit_mb": text(database.memory_limit_mb.map(|n| n.to_string())),
		"cpu_limit": text(database.cpu_limit.map(|n| n.to_string())),
		"backup_target_id": text(database.backup_target_id.map(|n| n.0.to_string())),
		"backup_schedule": database.backup_schedule.clone().unwrap_or_default(),
		"backup_keep": database.backup_keep.to_string(),
		"pitr_enabled": database.pitr_enabled,
		"pitr_base_schedule": database.pitr_base_schedule.clone(),
		"pitr_time": "", "pitr_name": "", "_pitr_error": "",
		"confirm": "", "purge": false, "restore_id": "", "backup_id": "",
		"_restore_label": "", "_delete_label": "", "_error": "", "_action_error": "", "_acting": false,
		"_delete_error": "", "_reveal_error": "", "_dialog_error": "", "_close": "",
	})
	.to_string()
}

/// The page frame of every tab: header, tab row, `content`, and the dialogs the header's
/// menu opens. The dialogs sit outside the header, which polling re-renders.
pub(crate) async fn page(
	s: &AppState,
	ctx: &TeamCtx,
	project: &Project,
	d: &DatabaseDetail,
	active: Tab,
	content: &Markup,
) -> Markup {
	let database = &d.database;
	// The environment crumb names the database's own environment, not the first one.
	let mut ctx = ctx.clone();
	if let Some(scope) = &mut ctx.scope
		&& let Some(env) = scope
			.environments
			.iter()
			.find(|e| e.id == database.environment_id)
	{
		scope.environment = env.clone();
	}
	// Somebody who may not read variables gets no banner and no names.
	let outdated = podkit_core::databases::service::outdated_consumers(
		s,
		ctx.user.id,
		ctx.team.id,
		database.project_id,
		database.id,
	)
	.await
	.unwrap_or_default();
	// Named in the delete dialog.
	let users: Vec<String> = if ctx.perms.can(Action::Delete, Resource::Database) {
		podkit_core::databases::service::consumers(
			s,
			ctx.user.id,
			ctx.team.id,
			database.project_id,
			database.id,
		)
		.await
		.map(|found| found.into_iter().map(|c| c.name).collect())
		.unwrap_or_default()
	} else {
		Vec::new()
	};
	let body = html! {
		div class="flex flex-col gap-6" data-signals=(frame_signals(database)) {
			(header::header(s, &ctx, d).await)
			(header::outdated(&ctx, database, &outdated))
			(tab_row(&ctx, database, active))
			(content)
			(header::dialogs(&ctx, database, &users))
		}
	};
	let title = match active {
		Tab::General => database.name.clone(),
		tab => format!("{} · {}", tab.label(), database.name),
	};
	app_page(&ctx, &title, &crumbs(&ctx, project, &database.name), &body)
}
