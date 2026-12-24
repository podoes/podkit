//! What the sidebar's foot and badges say about the team right now. Read on every page, so
//! each is one query over indexes: the newest deployment of each application, and two counts.

use sqlx::PgPool;

use crate::auth::permission::{Action, Permissions, Resource};
use crate::deployments::DeploymentStatus;
use crate::health_gate::State as GateState;
use crate::ids::TeamId;

/// The deployment the card is about.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct LiveDeploy {
	pub id: i64,
	pub application: i64,
	pub project: i64,
	pub name: String,
	pub status: DeploymentStatus,
	/// Built from git, as opposed to a ready-made image.
	pub git: bool,
	/// The application waits for a health check.
	pub gated: bool,
	/// Where the health check stands, once it has started.
	pub gate: Option<GateState>,
	/// Where it stands with the pre-deploy command.
	pub predeploy: Option<crate::predeploy::State>,
}

/// The deployment in flight, else one that just ended: live for two minutes, failed for ten.
/// Only an application's newest deployment counts, so an old failure that was redeployed
/// says nothing. `dismissed` is the one the person closed.
///
/// # Errors
/// The database rejects the read.
pub async fn live_deploy(
	db: &PgPool,
	perms: &Permissions,
	team: TeamId,
	dismissed: Option<i64>,
) -> Result<Option<LiveDeploy>, sqlx::Error> {
	if !perms.can(Action::Read, Resource::Deployment)
		|| !perms.can(Action::Read, Resource::Application)
	{
		return Ok(None);
	}
	sqlx::query_as::<_, LiveDeploy>(
		"SELECT d.id, a.id AS application, a.project_id AS project, a.name::TEXT AS name,
			d.status, a.source_kind = 'git' AS git,
			EXISTS (SELECT 1 FROM application_health c WHERE c.application_id = a.id) AS gated,
			(SELECT h.state FROM deployment_health h WHERE h.deployment_id = d.id) AS gate,
			d.predeploy
		FROM applications a
		JOIN projects p ON p.id = a.project_id
		CROSS JOIN LATERAL (
			SELECT id, status, finished_at, predeploy FROM deployments
			WHERE application_id = a.id ORDER BY id DESC LIMIT 1
		) d
		WHERE p.team_id = $1 AND d.id IS DISTINCT FROM $2
			AND (d.status IN ('queued', 'building', 'deploying')
				OR (d.status = 'running' AND d.finished_at > NOW() - INTERVAL '2 minutes')
				OR (d.status IN ('failed', 'crashed') AND d.finished_at > NOW() - INTERVAL '10 minutes'))
		ORDER BY d.status IN ('queued', 'building', 'deploying') DESC, d.id DESC
		LIMIT 1",
	)
	.bind(team)
	.bind(dismissed)
	.fetch_optional(db)
	.await
}

/// Things wrong that Monitoring would show, each only for a role that may read them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct Wrong {
	/// Uptime checks that are down.
	pub checks: i64,
	/// Scheduled jobs whose last run failed.
	pub jobs: i64,
}

impl Wrong {
	#[must_use]
	pub const fn total(self) -> i64 {
		self.checks + self.jobs
	}
}

/// Counts what is [`Wrong`] in the team.
///
/// # Errors
/// The database rejects the read.
pub async fn wrong_count(
	db: &PgPool,
	perms: &Permissions,
	team: TeamId,
) -> Result<Wrong, sqlx::Error> {
	let uptime = perms.can(Action::Read, Resource::Uptime);
	let cron = perms.can(Action::Read, Resource::Cron);
	if !uptime && !cron {
		return Ok(Wrong::default());
	}
	sqlx::query_as(
		"SELECT (SELECT COUNT(*) FROM uptime_checks
				WHERE $2 AND team_id = $1 AND enabled AND state = 'down') AS checks,
			(SELECT COUNT(*) FROM cron_tasks t JOIN projects p ON p.id = t.project_id
				WHERE $3 AND p.team_id = $1 AND t.enabled AND t.last_outcome = 'failed') AS jobs",
	)
	.bind(team)
	.bind(uptime)
	.bind(cron)
	.fetch_one(db)
	.await
}
