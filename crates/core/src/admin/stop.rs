//! `stop everything` of a suspended team: queues the stop of every running application,
//! database, model, stack and storage bucket through the stop paths each already has, and ends
//! its sandboxes.
//! Reads and backups
//! are untouched.

use sqlx::PgPool;

use crate::error::AppResult;
use crate::ids::{ApplicationId, BucketId, DatabaseId, ModelId, ProjectId, StackId, TeamId};
use crate::jobs::JobKind;
use crate::state::AppState;
use crate::{databases, deployments, models, sandboxes, scope, stacks};

/// What `stop everything` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stopped {
	pub applications: u32,
	pub databases: u32,
	pub models: u32,
	pub stacks: u32,
	pub buckets: u32,
	pub sandboxes: u32,
	/// What could not be stopped (one sentence each); the rest was.
	pub failed: Vec<String>,
}

async fn ids(db: &PgPool, sql: &'static str, team: TeamId) -> Result<Vec<(i64, i64)>, sqlx::Error> {
	sqlx::query_as(sql).bind(team.0).fetch_all(db).await
}

/// Stops what runs in `team`. One resource failing does not stop the rest.
///
/// # Errors
/// The database cannot be read.
pub async fn everything(s: &AppState, team: TeamId) -> AppResult<Stopped> {
	let mut out = Stopped::default();

	for (id, project) in ids(
		&s.db,
		"SELECT a.id, a.project_id FROM applications a JOIN projects p ON p.id = a.project_id
		WHERE p.team_id = $1 ORDER BY a.id",
		team,
	)
	.await?
	{
		let stopped = async {
			let app =
				scope::application(&s.db, team, ProjectId(project), ApplicationId(id)).await?;
			deployments::service::stop_running(s, team, &app).await
		}
		.await;
		match stopped {
			Ok(Some(_)) => out.applications += 1,
			Ok(None) => {}
			Err(e) => out.failed.push(format!("application {id}: {e}")),
		}
	}

	for (id, project) in ids(
		&s.db,
		"SELECT d.id, d.project_id FROM databases d JOIN projects p ON p.id = d.project_id
		WHERE p.team_id = $1 AND d.status = 'running' ORDER BY d.id",
		team,
	)
	.await?
	{
		let queued = async {
			let database = scope::database(&s.db, team, ProjectId(project), DatabaseId(id)).await?;
			databases::enqueue(s, JobKind::DatabaseStop, &database).await
		}
		.await;
		match queued {
			Ok(()) => out.databases += 1,
			Err(e) => out.failed.push(format!("database {id}: {e}")),
		}
	}

	for (id, project) in ids(
		&s.db,
		"SELECT m.id, m.project_id FROM models m JOIN projects p ON p.id = m.project_id
		WHERE p.team_id = $1 AND m.status IN ('running', 'starting') ORDER BY m.id",
		team,
	)
	.await?
	{
		let queued = async {
			let model = scope::model(&s.db, team, ProjectId(project), ModelId(id)).await?;
			models::enqueue(s, JobKind::ModelStop, &model).await
		}
		.await;
		match queued {
			Ok(()) => out.models += 1,
			Err(e) => out.failed.push(format!("model {id}: {e}")),
		}
	}

	for (id, project) in ids(
		&s.db,
		"SELECT k.id, k.project_id FROM stacks k JOIN projects p ON p.id = k.project_id
		WHERE p.team_id = $1 AND k.status = 'running' ORDER BY k.id",
		team,
	)
	.await?
	{
		let queued = async {
			let stack = scope::stack(&s.db, team, ProjectId(project), StackId(id)).await?;
			stacks::enqueue(s, JobKind::StackStop, &stack, stack.id.0)
				.await
				.map(|_| ())
		}
		.await;
		match queued {
			Ok(()) => out.stacks += 1,
			Err(e) => out.failed.push(format!("stack {id}: {e}")),
		}
	}
	stop_buckets(s, team, &mut out).await?;
	out.sandboxes = sandboxes::service::kill_all(s, team).await?;
	Ok(out)
}

/// Queues the stop of every bucket whose engine may be running.
async fn stop_buckets(s: &AppState, team: TeamId, out: &mut Stopped) -> AppResult<()> {
	for (id, _) in ids(
		&s.db,
		"SELECT b.id, p.id FROM buckets b JOIN environments e ON e.id = b.environment_id
		JOIN projects p ON p.id = e.project_id
		WHERE p.team_id = $1 AND b.status NOT IN ('stopped', 'deleting') ORDER BY b.id",
		team,
	)
	.await?
	{
		let queued = async {
			let bucket = crate::buckets::find(&s.db, BucketId(id))
				.await?
				.ok_or(crate::error::ServerError::NotFound)?;
			crate::buckets::run::enqueue(s, JobKind::BucketStop, &bucket).await
		}
		.await;
		match queued {
			Ok(()) => out.buckets += 1,
			Err(e) => out.failed.push(format!("storage bucket {id}: {e}")),
		}
	}
	Ok(())
}
