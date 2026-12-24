//! The `PitrRestore` job: builds a new database from a base backup and the WAL after it.
//!
//! The agent unpacks the base into the new database's data volume and the WAL into a volume
//! of its own, and leaves the data directory set to recover to the target time. The database
//! is then provisioned like any other, with that volume mounted at `/wal-restore`; the server
//! replays the WAL and promotes. Once it has, the container is recreated without the WAL
//! volume, which is removed.

use axum::http::Method;
use proto::{
	DrillRequest, Event, PitrFinishRequest, PitrPlan, PitrRelaxRequest, PitrRestoreRequest,
	Stream as LogStream, WalObject,
};
use sqlx::PgExecutor;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use super::{
	Plan, WalObjectInfo, plan, target_time_setting, usable_bases, wal_objects, wal_prefix,
};
use crate::agents::AgentClient;
use crate::backups::drills::{self, Drill};
use crate::backups::{call, db_failure, failed, s3};
use crate::databases::run::{data_volume, provision, wal_restore_volume};
use crate::databases::{self, Database, engines};
use crate::ids::{DatabaseId, RestoreDrillId};
use crate::jobs::{Job, JobFailure};
use crate::logs::JobLog;
use crate::state::AppState;

/// How long the new server may take to replay the WAL.
const RECOVERY_TIMEOUT_S: u32 = 3600;

/// Whether `database` was made by a restore to a time and is still replaying its WAL, so its
/// container must mount the WAL volume.
pub async fn recovering(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM pitr_restores WHERE database_id = $1 AND state = 'recovering')",
	)
	.bind(database)
	.fetch_one(db)
	.await
}

/// Records that the server has replayed the WAL and promoted.
pub async fn set_recovered(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE pitr_restores SET state = 'done' WHERE database_id = $1")
		.bind(database)
		.execute(db)
		.await?;
	Ok(())
}

/// What the agent is asked for a drill of a point-in-time database: its image and environment
/// in a copy with limits, rebuilt from the newest base backup and all the WAL after it
/// ([`super::drill_plan`]), whatever the archive reached when the drill was queued. Also returns the agent of the database's server and the database's name.
pub(crate) async fn drill_request(
	state: &AppState,
	id: RestoreDrillId,
	drill: &Drill,
) -> Result<(AgentClient, DrillRequest, String), JobFailure> {
	let database = databases::find_by_id(&state.db, drill.database_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("database not found"))?;
	let access = super::service::access(state, &database)
		.await
		.map_err(failed)?;
	let credentials = databases::decrypt_credentials(&state.secrets, &database).map_err(|e| {
		tracing::error!(database = database.id.0, "{e}");
		failed("failed to read database credentials")
	})?;
	let (chosen, spec, _) = read_archive(state, &database, &access, super::drill_plan).await?;
	let mut body = drills::request(id, &database, &credentials, String::new());
	body.pitr = Some(PitrPlan {
		base_url: presign(&access, &chosen.base.key)?,
		wal: wal_urls(&access, &chosen.wal)?,
		target_time: None,
		data_path: spec.data_path(&database.version).to_owned(),
	});
	Ok((access.client, body, database.name))
}

/// The base backup and WAL a restore of `database` to `target` reads, the engine's spec and the
/// WAL of the archive that follows what it reads.
async fn read_plan(
	state: &AppState,
	database: &Database,
	access: &super::service::Access,
	target: OffsetDateTime,
) -> Result<(Plan, &'static engines::EngineSpec, Vec<WalObjectInfo>), JobFailure> {
	read_archive(state, database, access, |bases, wal, until| {
		plan(bases, wal, until, target)
	})
	.await
}

/// Lists what the target holds of the database's archive and has `choose` pick from it. The
/// third part is the WAL of the archive that follows the choice.
async fn read_archive(
	state: &AppState,
	database: &Database,
	access: &super::service::Access,
	choose: impl FnOnce(
		&[super::Base],
		&[super::WalObjectInfo],
		Option<OffsetDateTime>,
	) -> Result<Plan, super::PlanError>,
) -> Result<(Plan, &'static engines::EngineSpec, Vec<WalObjectInfo>), JobFailure> {
	let generation = databases::generation(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	let prefix = wal_prefix(&access.target, database.id, generation);
	let listed = s3::list(&state.outbound, &access.target, &access.secret, &prefix)
		.await
		.map_err(|e| failed(format!("cannot list the WAL archive: {e}")))?;
	let bases = usable_bases(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	let completed: Vec<(String, OffsetDateTime)> = sqlx::query_as(
		"SELECT name, completed_at FROM pitr_wal_segments
			WHERE database_id = $1 AND generation = $2",
	)
	.bind(database.id)
	.bind(generation)
	.fetch_all(&state.db)
	.await
	.map_err(|e| db_failure(&e))?;
	let wal = wal_objects(&prefix, &listed, &completed.into_iter().collect());
	let chosen =
		choose(&bases, &wal, database.pitr_archived_until).map_err(|e| failed(e.to_string()))?;
	let further = chosen.further_wal(&wal);
	Ok((chosen, engines::spec(database.engine()), further))
}

fn presign(access: &super::service::Access, key: &str) -> Result<String, JobFailure> {
	s3::presign(&access.target, &access.secret, s3::Method::Get, key)
		.map(|url| url.to_string())
		.map_err(|e| failed(e.to_string()))
}

fn wal_urls(
	access: &super::service::Access,
	wal: &[WalObjectInfo],
) -> Result<Vec<WalObject>, JobFailure> {
	wal.iter()
		.map(|w| {
			Ok(WalObject {
				name: w.name.clone(),
				url: presign(access, &w.key)?,
			})
		})
		.collect()
}

/// Starts the new database's server with the WAL volume and waits until it has replayed the WAL
/// and promoted.
async fn replay(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
) -> Result<(), JobFailure> {
	log.push(LogStream::System, "starting the server to replay the WAL")
		.await;
	provision(state, job, cancel, log, database, client, false).await?;
	let container = databases::find_by_id(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?
		.and_then(|d| d.container_id)
		.ok_or_else(|| failed("database has no container"))?;
	let Event::Done = call(
		client,
		&format!("/v1/pitr/{container}/finish"),
		&PitrFinishRequest {
			timeout_s: RECOVERY_TIMEOUT_S,
		},
		cancel,
		log,
	)
	.await?
	else {
		return Err(failed(
			"server agent finished the recovery without confirming it",
		));
	};
	Ok(())
}

/// The server stopped before the target, which Postgres treats as a failure when the WAL it was
/// given ends first. The agent only lets it through when the server's log says that is why it
/// stopped. The first answer is more WAL, when the archive holds any after what was fetched: the
/// target can lie in it, for the choice of segments goes by recorded completion times. Only when
/// the whole archive was read does the target go, and the state is the last commit in it.
#[allow(clippy::too_many_arguments)]
async fn relax_and_replay(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	access: &super::service::Access,
	request: &PitrRestoreRequest,
	further: &[WalObjectInfo],
	mut replayed: Result<(), JobFailure>,
) -> Result<(), JobFailure> {
	let mut stages = Vec::new();
	if !further.is_empty() {
		stages.push((
			Some(wal_restore_volume(database.id)),
			wal_urls(access, further)?,
		));
	}
	stages.push((None, Vec::new()));
	for (wal_volume, wal) in stages {
		let Err(JobFailure::Failed(why)) = &replayed else {
			break;
		};
		log.push(LogStream::System, &format!("recovery stopped: {why}"))
			.await;
		let relax = PitrRelaxRequest {
			service: format!("db-{}", database.id),
			image: request.image.clone(),
			data_volume: request.data_volume.clone(),
			data_path: request.plan.data_path.clone(),
			wal_volume,
			wal,
		};
		match call(client, "/v1/pitr/relax", &relax, cancel, log).await {
			Ok(Event::Done) => {}
			Err(JobFailure::Failed(e)) => {
				log.push(LogStream::System, &format!("cannot replay further: {e}"))
					.await;
				break;
			}
			_ => break,
		}
		replayed = replay(state, job, cancel, log, database, client).await;
	}
	replayed
}

/// Runs one `PitrRestore` job for `database`, the new one.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise [`JobFailure::Failed`]; the worker
/// reports it on the database.
pub async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
) -> Result<(), JobFailure> {
	let (source_id, target_time): (DatabaseId, OffsetDateTime) = sqlx::query_as(
		"SELECT source_database_id, target_time FROM pitr_restores WHERE database_id = $1",
	)
	.bind(database.id)
	.fetch_optional(&state.db)
	.await
	.map_err(|e| db_failure(&e))?
	.ok_or_else(|| failed("this database was not made by a restore to a time"))?;
	let source = databases::find_by_id(&state.db, source_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("the database this one is restored from was deleted"))?;
	let access = super::service::access(state, &source)
		.await
		.map_err(failed)?;

	let (chosen, spec, further) = read_plan(state, &source, &access, target_time).await?;
	log.push(
		LogStream::System,
		&format!(
			"restoring {} to {}: base backup {} and {} WAL files",
			source.name,
			target_time_setting(target_time),
			chosen.base.key,
			chosen.wal.len()
		),
	)
	.await;

	let request = PitrRestoreRequest {
		image: spec.image(&database.version),
		data_volume: data_volume(database.id, 0),
		wal_volume: wal_restore_volume(database.id),
		plan: PitrPlan {
			base_url: presign(&access, &chosen.base.key)?,
			wal: wal_urls(&access, &chosen.wal)?,
			target_time: (!chosen.to_end).then(|| target_time_setting(target_time)),
			data_path: spec.data_path(&database.version).to_owned(),
		},
	};
	let Event::Done = call(client, "/v1/pitr/restore", &request, cancel, log).await? else {
		return Err(failed(
			"server agent finished the restore without confirming it",
		));
	};

	let mut replayed = replay(state, job, cancel, log, database, client).await;
	if request.plan.target_time.is_some() {
		replayed = relax_and_replay(
			state, job, cancel, log, database, client, &access, &request, &further, replayed,
		)
		.await;
	}
	replayed?;

	// The server is out of recovery: it no longer needs the WAL volume mounted.
	set_recovered(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	log.push(
		LogStream::System,
		"recovery finished; recreating the container",
	)
	.await;
	provision(state, job, cancel, log, database, client, true).await?;
	client
		.send(
			Method::DELETE,
			&format!("/v1/volumes/{}", wal_restore_volume(database.id)),
		)
		.await
		.map_err(|e| {
			tracing::warn!(
				database = database.id.0,
				"cannot remove the WAL volume: {e}"
			);
			failed("server agent unavailable")
		})
}
