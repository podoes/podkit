//! Sleeping when idle (#224, `docs/sleep.md`).
//!
//! An application that sleeps has its container stopped by the agent after
//! [`Settings::sleep_after_s`] seconds without a request. podgate holds the next request for up
//! to [`Settings::wake_timeout_s`] seconds while the agent starts the container again. Both halves
//! are podgate's: it counts the idle time and holds the request, and tells the agent through its
//! event feed ([`events`]). Traefik has neither, so a server that runs it refuses the setting.
//!
//! The setting lives on the application's row. `applications.sleeping` is only what the agent
//! last reported, for the header to say "Sleeping".

pub mod events;
mod routes;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;

pub use routes::router;

use crate::applications::Application;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::change::Change;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, ProjectId, TeamId, UserId};
use crate::scope;
use crate::servers::Server;
use crate::state::AppState;

/// The shortest idle time, in seconds.
pub const MIN_IDLE_S: i32 = 60;
/// The longest idle time: a day.
pub const MAX_IDLE_S: i32 = 86_400;
/// How long a request waits for a sleeping application unless told otherwise.
pub const DEFAULT_WAKE_TIMEOUT_S: i32 = 30;
/// The longest a request may wait: podgate's own limit.
pub const MAX_WAKE_TIMEOUT_S: i32 = 3600;

/// What an application's sleep is set to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SleepSettings"))]
pub struct Settings {
	/// Seconds without a request after which it sleeps; `None` keeps it awake.
	pub sleep_after_s: Option<i32>,
	/// Seconds a request waits for it to wake before it gets a `503`.
	pub wake_timeout_s: i32,
}

impl Settings {
	/// Checks the limits the columns enforce, with a message the form can show.
	///
	/// # Errors
	/// [`ServerError::Validation`] naming the field.
	pub fn validate(&self) -> Result<(), ServerError> {
		if let Some(idle) = self.sleep_after_s
			&& !(MIN_IDLE_S..=MAX_IDLE_S).contains(&idle)
		{
			return Err(ServerError::Validation(format!(
				"The idle time must be between {MIN_IDLE_S} and {MAX_IDLE_S} seconds"
			)));
		}
		if !(1..=MAX_WAKE_TIMEOUT_S).contains(&self.wake_timeout_s) {
			return Err(ServerError::Validation(format!(
				"The wake timeout must be between 1 and {MAX_WAKE_TIMEOUT_S} seconds"
			)));
		}
		Ok(())
	}

	/// What the agent is told; `None` when the application stays awake.
	#[must_use]
	pub fn spec(&self) -> Option<proto::Sleep> {
		Some(proto::Sleep {
			idle_secs: u32::try_from(self.sleep_after_s?).ok()?,
			wake_timeout_secs: u32::try_from(self.wake_timeout_s).ok()?,
		})
	}
}

/// A change to the settings: a field left out keeps what is stored, `sleep_after_s: null` turns
/// sleeping off.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SleepUpdate"))]
pub struct Update {
	#[serde(default)]
	pub sleep_after_s: Change<i32>,
	#[serde(default)]
	pub wake_timeout_s: Option<i32>,
}

impl Update {
	/// `current` with this change applied.
	#[must_use]
	pub fn apply(self, current: Settings) -> Settings {
		Settings {
			sleep_after_s: match self.sleep_after_s {
				Change::Keep => current.sleep_after_s,
				Change::Clear => None,
				Change::Set(seconds) => Some(seconds),
			},
			wake_timeout_s: self.wake_timeout_s.unwrap_or(current.wake_timeout_s),
		}
	}
}

/// The settings, whether the agent last said it sleeps, and why sleeping cannot be turned on yet.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SleepView"))]
pub struct View {
	#[serde(flatten)]
	pub settings: Settings,
	pub sleeping: bool,
	pub refusals: Vec<String>,
}

/// The settings of one application.
pub async fn settings(
	db: impl PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Settings, sqlx::Error> {
	sqlx::query_as::<_, Settings>(
		"SELECT sleep_after_s, wake_timeout_s FROM applications WHERE id = $1",
	)
	.bind(app)
	.fetch_one(db)
	.await
}

/// Whether any application on the host of `server`, whichever team's row it is on, is set to
/// sleep.
pub async fn any_on_server(
	db: &sqlx::PgPool,
	server: crate::ids::ServerId,
) -> Result<bool, sqlx::Error> {
	let hosts: Vec<i64> = crate::servers::host_ids(db, server)
		.await?
		.into_iter()
		.map(|h| h.0)
		.collect();
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM applications WHERE server_id = ANY($1) AND sleep_after_s IS NOT NULL)",
	)
	.bind(&hosts)
	.fetch_one(db)
	.await
}

/// Whether the agent last reported the application's container stopped for being idle.
pub async fn is_sleeping(db: impl PgExecutor<'_>, app: ApplicationId) -> bool {
	sqlx::query_scalar("SELECT sleeping FROM applications WHERE id = $1")
		.bind(app)
		.fetch_one(db)
		.await
		.unwrap_or(false)
}

/// The application is awake: a deploy started its container, or someone stopped or restarted it.
pub async fn mark_awake(db: impl PgExecutor<'_>, app: ApplicationId) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE applications SET sleeping = FALSE WHERE id = $1 AND sleeping")
		.bind(app)
		.execute(db)
		.await?;
	Ok(())
}

/// Why `app` on `server` cannot sleep, one sentence each.
///
/// # Errors
/// The database fails.
pub async fn refusals(s: &AppState, app: &Application, server: &Server) -> AppResult<Vec<String>> {
	let mut out = Vec::new();
	if server.proxy_choice().unwrap_or(s.config.ingress_proxy) != proto::Proxy::Podgate {
		out.push("Sleeping when idle needs podgate on this server.".to_owned());
	}
	if crate::replicas::config(&s.db, app.id)
		.await?
		.is_some_and(|c| c.is_scaled())
	{
		out.push("Sleeping when idle needs one replica.".to_owned());
	}
	if crate::failover::mode_of(&s.db, app.id).await? == crate::failover::Mode::Auto {
		out.push("Sleeping when idle and automatic failover cannot be combined.".to_owned());
	}
	if crate::canary::settings(&s.db, app.id).await?.is_some() {
		out.push("Sleeping when idle and canary rollouts cannot be combined.".to_owned());
	}
	if crate::edge::edge_server(&s.db, app).await?.is_some() {
		out.push(
			"Sleeping when idle needs the application to be served by its own server's proxy."
				.to_owned(),
		);
	}
	Ok(out)
}

/// The application's sleep settings, and what stops it being turned on. Needs `read application`.
///
/// # Errors
/// `Forbidden`; the application is not the team's.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<View> {
	authorize(&s.db, user, team, Action::Read, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let server = scope::resource_server(&s.db, team, application.server_id).await?;
	let settings = settings(&s.db, application.id).await?;
	let refusals = if settings.sleep_after_s.is_some() {
		Vec::new()
	} else {
		refusals(s, &application, &server).await?
	};
	let sleeping = sqlx::query_scalar("SELECT sleeping FROM applications WHERE id = $1")
		.bind(application.id)
		.fetch_one(&s.db)
		.await?;
	Ok(View {
		settings,
		sleeping,
		refusals,
	})
}

/// Changes the application's sleep settings; they apply from its next deploy. Needs
/// `update application`.
///
/// # Errors
/// `Forbidden`; `Validation` for a value out of range, or for turning sleeping on where it
/// cannot work.
pub async fn set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	update: Update,
) -> AppResult<View> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let server = scope::resource_server(&s.db, team, application.server_id).await?;
	let before = settings(&s.db, application.id).await?;
	let after = update.apply(before);
	after.validate()?;
	if after.sleep_after_s.is_some() {
		let refused = refusals(s, &application, &server).await?;
		if !refused.is_empty() {
			return Err(ServerError::Validation(refused.join(" ")));
		}
	}
	sqlx::query(
		"UPDATE applications SET sleep_after_s = $2, wake_timeout_s = $3,
			sleeping = sleeping AND $2 IS NOT NULL, updated_at = NOW()
		WHERE id = $1",
	)
	.bind(application.id)
	.bind(after.sleep_after_s)
	.bind(after.wake_timeout_s)
	.execute(&s.db)
	.await?;
	if before != after {
		audit::log(
			&s.db,
			user,
			team,
			"app.sleep",
			Target::new("application", application.id)
				.named(&application.slug)
				.in_project(application.project_id),
			Diff::new()
				.changed(
					"sleep_after_s",
					before
						.sleep_after_s
						.map_or_else(|| "off".to_owned(), |v| v.to_string()),
					after
						.sleep_after_s
						.map_or_else(|| "off".to_owned(), |v| v.to_string()),
				)
				.changed(
					"wake_timeout_s",
					before.wake_timeout_s,
					after.wake_timeout_s,
				),
		)
		.await;
	}
	get(s, user, team, project, app).await
}
