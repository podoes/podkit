//! The pre-deploy command (`docs/builds.md`): a shell command run once per deploy, in the new
//! image, before any new container starts. The agent runs it in a container of its own; see
//! `agent/src/predeploy.rs`.
//!
//! Which deployments run it is decided by [`applies`]; `deployments.predeploy` records where one
//! stands.

mod routes;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;

pub use routes::router;

use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DeploymentId, ProjectId, TeamId, UserId};
use crate::scope;
use crate::state::AppState;

pub const DEFAULT_TIMEOUT_SECS: u32 = 600;
pub const MAX_TIMEOUT_SECS: u32 = 3600;
pub const MAX_COMMAND_CHARS: usize = 4096;

/// An application's pre-deploy setting. An empty command runs nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PredeploySettings"))]
pub struct Settings {
	pub command: String,
	pub timeout_secs: u32,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			command: String::new(),
			timeout_secs: DEFAULT_TIMEOUT_SECS,
		}
	}
}

impl Settings {
	/// The settings `command` and `timeout_secs` describe; a command of white space is none.
	///
	/// # Errors
	/// [`ServerError::Validation`] naming the field.
	pub fn new(command: &str, timeout_secs: u32) -> AppResult<Self> {
		let command = if command.trim().is_empty() {
			""
		} else {
			command
		};
		if command.contains('\0') {
			return Err(ServerError::Validation(
				"The pre-deploy command must not contain a NUL character.".to_owned(),
			));
		}
		if command.chars().count() > MAX_COMMAND_CHARS {
			return Err(ServerError::Validation(format!(
				"The pre-deploy command is longer than {MAX_COMMAND_CHARS} characters."
			)));
		}
		if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
			return Err(ServerError::Validation(format!(
				"The pre-deploy timeout must be between 1 and {MAX_TIMEOUT_SECS} seconds."
			)));
		}
		Ok(Self {
			command: command.to_owned(),
			timeout_secs,
		})
	}

	/// What the agent is told, `None` when there is no command.
	#[must_use]
	pub fn spec(self) -> Option<proto::PreDeploy> {
		(!self.command.is_empty()).then_some(proto::PreDeploy {
			command: self.command,
			timeout_secs: self.timeout_secs,
		})
	}
}

/// What a request changes; a field left out keeps the stored value, an empty command removes it.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(feature = "openapi", schemars(rename = "PredeployUpdate"))]
pub struct Update {
	pub command: Option<String>,
	pub timeout_secs: Option<u32>,
}

/// Where a deployment stands with the command (`deployments.predeploy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum State {
	/// It must not run: the deployment moves or fails over what already ran.
	Skip,
	/// The deploy will run it and has not reached it yet.
	Pending,
	/// Running, or failed there.
	Running,
	Done,
}

/// The application's setting; the default for one that is gone.
pub async fn settings(
	db: impl PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Settings, sqlx::Error> {
	let row: Option<(Option<String>, i32)> = sqlx::query_as(
		"SELECT predeploy_command, predeploy_timeout_secs FROM applications WHERE id = $1",
	)
	.bind(app)
	.fetch_optional(db)
	.await?;
	Ok(
		row.map_or_else(Settings::default, |(command, timeout)| Settings {
			command: command.unwrap_or_default(),
			timeout_secs: u32::try_from(timeout).unwrap_or(DEFAULT_TIMEOUT_SECS),
		}),
	)
}

/// Stores `settings`, which [`Settings::new`] accepted.
pub async fn save(
	db: impl PgExecutor<'_>,
	app: ApplicationId,
	settings: &Settings,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE applications SET predeploy_command = NULLIF($2, ''), predeploy_timeout_secs = $3, updated_at = NOW() \
		 WHERE id = $1",
	)
	.bind(app)
	.bind(&settings.command)
	.bind(i32::try_from(settings.timeout_secs).unwrap_or(i32::MAX))
	.execute(db)
	.await?;
	Ok(())
}

/// Whether the deploy of `deployment` runs the application's command. `reuses` is the image it
/// was queued with: none for a build or a pull, which always runs it. A deployment that reuses
/// an image runs it only when that image never ran for this application (a promotion, or a retry
/// of a release whose command never succeeded), so a restart or a rollback does not repeat it.
pub async fn applies(
	db: impl PgExecutor<'_>,
	app: ApplicationId,
	deployment: DeploymentId,
	reuses: Option<&str>,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT d.predeploy IS DISTINCT FROM 'skip' AND a.predeploy_command IS NOT NULL
			AND NOT EXISTS (SELECT 1 FROM deployments e
				WHERE e.application_id = $1 AND e.image_tag = $3 AND e.id <> $2
					AND (e.status IN ('running', 'stopped') OR e.deployed_config IS NOT NULL))
		FROM deployments d JOIN applications a ON a.id = d.application_id
		WHERE d.id = $2",
	)
	.bind(app)
	.bind(deployment.0)
	.bind(reuses)
	.fetch_optional(db)
	.await
	.map(Option::unwrap_or_default)
}

/// Records where `deployment` stands.
pub async fn set_state(
	db: impl PgExecutor<'_>,
	deployment: DeploymentId,
	state: State,
) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE deployments SET predeploy = $2 WHERE id = $1")
		.bind(deployment.0)
		.bind(state)
		.execute(db)
		.await?;
	Ok(())
}

/// The application's setting. Needs `read application`.
///
/// # Errors
/// `Forbidden`; the application is not the team's.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Settings> {
	authorize(&s.db, user, team, Action::Read, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	Ok(settings(&s.db, application.id).await?)
}

/// Changes the setting; it applies from the next deploy. Needs `update application`.
///
/// # Errors
/// `Forbidden`; the application is not the team's; an invalid command or timeout.
pub async fn set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	update: Update,
) -> AppResult<Settings> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let before = settings(&s.db, application.id).await?;
	let after = Settings::new(
		update.command.as_deref().unwrap_or(&before.command),
		update.timeout_secs.unwrap_or(before.timeout_secs),
	)?;
	if after != before {
		save(&s.db, application.id, &after).await?;
		// The command may hold a password somebody typed inline, so only that it changed is
		// recorded.
		let shown = |c: &str| if c.is_empty() { "none" } else { "set" };
		let mut diff = Diff::new().changed("timeout_secs", before.timeout_secs, after.timeout_secs);
		if before.command != after.command {
			diff = diff.set(
				"command",
				if shown(&before.command) == "set" && shown(&after.command) == "set" {
					"changed"
				} else {
					shown(&after.command)
				},
			);
		}
		audit::log(
			&s.db,
			user,
			team,
			"app.predeploy",
			Target::new("application", application.id)
				.named(&application.slug)
				.in_project(application.project_id),
			diff,
		)
		.await;
	}
	Ok(after)
}
