//! Database jobs: provision (deploy the engine container), start, stop and
//! remove. Every `Err` is mapped onto the database row by the worker
//! (`jobs::fail_target`), so success paths only move the row forward.

use axum::http::Method;
use futures_util::StreamExt;
use proto::{DeploySpec, Event, PublishedPort, Source, Strategy, Stream, VolumeMount};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{Database, DatabaseStatus, engines};
use crate::agents::AgentClient;
use crate::agents::Launch;
use crate::databases;
use crate::error::ServerError;
use crate::ids::DatabaseId;
use crate::jobs::{
	Job, JobCtx, JobFailure, JobKind, define_agent_failure, define_db_failure, failed,
};
use crate::logs::JobLog;
use crate::networks;
use crate::servers;
use crate::state::AppState;

const LOST_CONNECTION: &str = "lost connection to server agent";

define_db_failure!(db_failure, "database job database error");

define_agent_failure!();

/// Runs one Database* job.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise
/// [`JobFailure::Failed`] with a message safe to show the database owner.
pub async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let cx = &mut JobCtx {
		state,
		job,
		cancel,
		log,
	};
	let database = databases::find_by_id(&state.db, DatabaseId(job.target_id))
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("database not found"))?;
	let remove = matches!(job.kind, JobKind::DatabaseRemove | JobKind::DatabasePurge);
	if database.status == DatabaseStatus::Deleting && !remove {
		return Err(failed("database is being deleted"));
	}
	// A pooler job does nothing to an upgrading database, and a removal ends the upgrade.
	if !remove && !matches!(job.kind, JobKind::DatabaseUpgrade | JobKind::DatabasePooler) {
		crate::databases::upgrade::refuse_during(&state.db, database.id)
			.await
			.map_err(|e| failed(e.to_string()))?;
	}

	let server = servers::find(&state.db, database.server_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("target server not found"))?;
	let client = state.agents.client(state, &server).await.map_err(|e| {
		warn!(server = %server.id, "cannot reach server agent: {e}");
		match e {
			ServerError::ServerNotReady => failed(e.to_string()),
			_ => failed("server agent unavailable"),
		}
	})?;

	match job.kind {
		JobKind::DatabaseProvision => {
			provision(cx, &database, &client, true).await?;
			follow_pooler(state, job, cx.log, &database, &client).await;
			Ok(())
		}
		JobKind::DatabaseStart | JobKind::DatabaseStop => {
			let start = job.kind == JobKind::DatabaseStart;
			set_running(state, cx.log, &database, &client, start).await?;
			follow_pooler(state, job, cx.log, &database, &client).await;
			Ok(())
		}
		JobKind::DatabasePooler => {
			crate::databases::pooler::converge(state, job.id.0, database.id, &client)
				.await
				.map_err(|e| failed(e.to_string()))
		}
		JobKind::PitrRestore => crate::backups::pitr::run_restore(cx, &database, &client).await,
		JobKind::DatabaseUpgrade => crate::databases::upgrade::run(cx, &database, &client).await,
		JobKind::DatabaseRemove => remove_database(state, cx.log, &database, &client, false).await,
		JobKind::DatabasePurge => remove_database(state, cx.log, &database, &client, true).await,
		_ => Err(failed("not a database job")),
	}
}

/// Brings the database's pooler after the database. Its failure is the pooler's, recorded on its
/// row and in the log: the database itself is fine.
async fn follow_pooler(
	state: &AppState,
	job: &Job,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
) {
	if let Err(e) = crate::databases::pooler::converge(state, job.id.0, database.id, client).await {
		log.push(Stream::System, &format!("connection pooler: {e}"))
			.await;
	}
}

/// Deploys the database's container and records it. With `ready` the database is `running` once
/// it is up; without it the container id is recorded and the status stays `pending`, for a
/// container a job still replaces (the server that replays the WAL of a restore to a time).
pub(crate) async fn provision(
	cx: &mut JobCtx<'_>,
	database: &Database,
	client: &AgentClient,
	ready: bool,
) -> Result<(), JobFailure> {
	let JobCtx {
		state, job, cancel, ..
	} = *cx;
	// Leaves `running` so the status sync does not flag the container this deploy replaces.
	// An upgrade's database stays `upgrading` until the upgrade says otherwise.
	sqlx::query(
		"UPDATE databases SET status = 'pending', status_message = NULL, updated_at = NOW()
		WHERE id = $1 AND status <> 'upgrading'",
	)
	.bind(database.id)
	.execute(&state.db)
	.await
	.map_err(|e| db_failure(&e))?;

	let spec = full_spec(state, job.id.0, database).await?;
	let team = crate::projects::team_of(&state.db, database.project_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("the database's project no longer exists"))?;
	// What it last ran with is kept, whatever the rules say now; a new port is judged.
	let admitted = crate::quotas::guard::rerun(&state.db, team, &spec)
		.await
		.map_err(|e| failed(e.to_string()))?;
	let mut events = client.deploy(admitted).await.map_err(|e| {
		warn!(server = %database.server_id, "failed to start database deploy stream: {e}");
		failed("server agent unavailable")
	})?;

	loop {
		let event = tokio::select! {
			() = cancel.cancelled() => return Err(JobFailure::Cancelled),
			event = events.next() => event,
		};
		match event {
			Some(Ok(Event::Log { stream, line })) => cx.log.push(stream, &line).await,
			Some(Ok(Event::Deployed {
				container_id,
				image,
				..
			})) => {
				mark_deployed(&state.db, database.id, &container_id, ready)
					.await
					.map_err(|e| db_failure(&e))?;
				crate::policies::ran(&state.db, &spec, None)
					.await
					.map_err(|e| db_failure(&e))?;
				crate::scanning::queue(
					state,
					database.server_id,
					crate::scanning::Target {
						kind: crate::scanning::ResourceKind::Database,
						resource_id: database.id.0,
						image_ref: &image,
						deployment: None,
					},
				)
				.await;
				return Ok(());
			}
			Some(Ok(Event::Failed { message })) => return Err(JobFailure::Failed(message)),
			Some(Ok(
				Event::Phase { .. }
				| Event::Progress { .. }
				| Event::DumpWritten { .. }
				| Event::Exited { .. }
				| Event::VolumeDumped { .. }
				| Event::PartsUploaded { .. }
				| Event::BaseBackedUp { .. }
				| Event::TablesCounted { .. }
				| Event::Built { .. }
				| Event::Done
				| Event::Unknown,
			)) => {}
			Some(Err(e)) => {
				warn!(
					database = database.id.0,
					"database deploy stream failed: {e}"
				);
				return Err(failed(LOST_CONNECTION));
			}
			None => return Err(failed(LOST_CONNECTION)),
		}
	}
}

/// Records the container a deploy started; the database is `running` only when `ready`.
pub(crate) async fn mark_deployed(
	db: &sqlx::PgPool,
	id: DatabaseId,
	container_id: &str,
	ready: bool,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE databases SET container_id = $2,
			status = CASE WHEN $3 THEN 'running' ELSE status END, status_message = NULL,
			updated_at = NOW() WHERE id = $1",
	)
	.bind(id)
	.bind(container_id)
	.bind(ready)
	.execute(db)
	.await
	.map(|_| ())
}

/// What provisioning sends the agent: [`deploy_spec`] on the environment's network and the
/// networks the database was attached to. The Quadlet view uses it too (`instance_id` 0), so
/// the units match what runs.
pub(crate) async fn full_spec(
	state: &AppState,
	instance_id: i64,
	database: &Database,
) -> Result<DeploySpec, JobFailure> {
	let mut spec = spec_with_env(state, instance_id, database).await?;
	spec.attach = networks::attach::for_resource(
		&state.db,
		networks::attach::Home {
			kind: networks::ResourceKind::Database,
			id: database.id.0,
			environment: database.environment_id,
			server: database.server_id,
		},
		&spec.network_aliases,
	)
	.await
	.map_err(|e| db_failure(&e))?;
	Ok(spec)
}

/// The agent's deploy request: the engine's, with the shared variables of the environment
/// under the engine's own. Provisioning goes through [`full_spec`]; the tests read this.
#[cfg(any(test, feature = "testing"))]
pub async fn deploy_spec(
	state: &AppState,
	job: &Job,
	database: &Database,
) -> Result<DeploySpec, JobFailure> {
	spec_with_env(state, job.id.0, database).await
}

async fn spec_with_env(
	state: &AppState,
	instance_id: i64,
	database: &Database,
) -> Result<DeploySpec, JobFailure> {
	let ingress = servers::ingress_of(state, database.server_id)
		.await
		.map_err(|e| db_failure(&e))?;
	let recovering = crate::backups::pitr::recovering(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	let generation = databases::generation(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	let mut spec = build_spec(
		state,
		instance_id,
		database,
		ingress,
		recovering,
		generation,
	)?;
	spec.env = crate::shared_env::resolve::inherited_env(
		state,
		database.project_id,
		database.environment_id,
		spec.env,
	)
	.await
	.map_err(|e| {
		tracing::error!(database = database.id.0, "shared variables: {e}");
		failed(e.to_string())
	})?;
	Ok(spec)
}

fn build_spec(
	state: &AppState,
	instance_id: i64,
	database: &Database,
	ingress: proto::Ingress,
	recovering: bool,
	generation: i64,
) -> Result<DeploySpec, JobFailure> {
	let credentials = databases::decrypt_credentials(&state.secrets, database).map_err(|e| {
		tracing::error!(database = database.id.0, "{e}");
		failed("failed to read database credentials")
	})?;
	let engine = engines::spec(database.engine());
	let published_ports = database
		.public_port
		.map(|port| {
			u16::try_from(port)
				.map(|host| PublishedPort::tcp(host, engine.port))
				.map_err(|_| failed("database public_port is out of range"))
		})
		.transpose()?
		.into_iter()
		.collect();

	let mut volumes = vec![VolumeMount {
		name: data_volume(database.id, generation),
		path: engine.data_path(&database.version).to_owned(),
		read_only: false,
		source: proto::VolumeSource::default(),
	}];
	let mut command: Option<Vec<String>> = engine
		.command
		.map(|c| c.iter().map(|part| (*part).to_owned()).collect());
	let mut entrypoint = None;
	if database.pitr_enabled {
		volumes.push(VolumeMount {
			name: wal_volume(database.id, generation),
			path: engines::WAL_SPOOL.to_owned(),
			read_only: false,
			source: proto::VolumeSource::default(),
		});
		command = Some(engines::pitr_command());
		entrypoint = Some(engines::pitr_entrypoint());
	}
	if recovering {
		volumes.push(VolumeMount {
			name: wal_restore_volume(database.id),
			path: engines::WAL_RESTORE.to_owned(),
			read_only: false,
			source: proto::VolumeSource::default(),
		});
	}

	let service = format!("db-{}", database.id);
	Ok(DeploySpec {
		network_aliases: vec![format!("podkit-{service}")],
		service,
		instance_id,
		source: Source::Image {
			reference: engine.image(&database.version),
			// Picks up patch releases of the major tag.
			pull: true,
			auth: None,
		},
		env: engine.env(&credentials),
		command,
		container_port: None,
		routing: None,
		volumes,
		published_ports,
		memory_bytes: database
			.memory_limit_mb
			.map(|mb| i64::from(mb) * 1024 * 1024),
		cpu_cores: database.cpu_limit.map(f64::from),
		strategy: Strategy::Recreate,
		gpus: None,
		entrypoint,
		shm_bytes: engines::shm_bytes(database.engine(), database.memory_limit_mb),
		stop_timeout_s: None,
		networks: Vec::new(),
		options: proto::ContainerOptions::default(),
		attach: Vec::new(),
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		ingress,
		predeploy: None,
		// A server that replays its WAL to a time may take hours, and the restore follows it.
		ready: database
			.engine()
			.ready_cmd()
			.filter(|_| !recovering)
			.map(str::to_owned),
	})
}

/// The volume of one copy of the data; generation 0 is the one the database was created with.
pub(crate) fn data_volume(id: DatabaseId, generation: i64) -> String {
	match generation {
		0 => format!("podkit-db-{id}-data"),
		g => format!("podkit-db-{id}-data-g{g}"),
	}
}

/// The spool the server of that copy archives its WAL into until it is shipped.
pub(crate) fn wal_volume(id: DatabaseId, generation: i64) -> String {
	match generation {
		0 => format!("podkit-db-{id}-wal"),
		g => format!("podkit-db-{id}-wal-g{g}"),
	}
}

/// The WAL a server recovering to a time replays; gone once it has promoted.
pub(crate) fn wal_restore_volume(id: DatabaseId) -> String {
	format!("podkit-db-{id}-walrestore")
}

async fn set_running(
	state: &AppState,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	start: bool,
) -> Result<(), JobFailure> {
	let Some(container_id) = database.container_id.as_deref() else {
		return Err(failed("database has no container; use restart"));
	};
	let (action, progressive, status) = if start {
		("start", "starting", DatabaseStatus::Running)
	} else {
		("stop", "stopping", DatabaseStatus::Stopped)
	};
	log.push(
		Stream::System,
		&format!("{progressive} container {container_id}"),
	)
	.await;
	client
		.send(
			Method::POST,
			&format!("/v1/containers/{container_id}/{action}"),
		)
		.await
		.map_err(agent_failure)?;
	databases::set_status(&state.db, database.id, status, None)
		.await
		.map_err(|e| db_failure(&e))
}

/// Removes the containers and, when `purge`, the data volume, then the row.
async fn remove_database(
	state: &AppState,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	purge: bool,
) -> Result<(), JobFailure> {
	log.push(Stream::System, "removing database containers")
		.await;
	if crate::databases::pooler::find(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?
		.is_some()
	{
		crate::databases::pooler::remove_containers(client, database.id)
			.await
			.map_err(agent_failure)?;
	}
	client
		.send(Method::DELETE, &format!("/v1/services/db-{}", database.id))
		.await
		.map_err(agent_failure)?;
	if purge {
		log.push(Stream::System, "removing data volume").await;
		// An upgrade leaves a second copy, and its temporary containers if it was cut off.
		let generations = crate::databases::upgrade::generations(&state.db, database.id)
			.await
			.map_err(|e| db_failure(&e))?;
		if generations.len() > 1 {
			client
				.send(
					Method::DELETE,
					&format!("/v1/database-upgrades/{}", database.id),
				)
				.await
				.map_err(agent_failure)?;
		}
		let volumes = generations
			.iter()
			.flat_map(|&g| [data_volume(database.id, g), wal_volume(database.id, g)])
			.chain([wal_restore_volume(database.id)]);
		for volume in volumes {
			client
				.send(Method::DELETE, &format!("/v1/volumes/{volume}"))
				.await
				.map_err(agent_failure)?;
		}
		// The data is being destroyed on purpose, and the archive is its history, in a path of
		// podkit's own. A target that cannot be reached does not hold the deletion back.
		match crate::backups::pitr::service::remove_archive(state, database).await {
			Ok(0) => {}
			Ok(removed) => {
				log.push(
					Stream::System,
					&format!(
						"removed {removed} point-in-time archive objects from the backup target"
					),
				)
				.await;
			}
			Err(why) => {
				tracing::warn!(
					database = database.id.0,
					"point-in-time archive left: {why}"
				);
				log.push(
					Stream::System,
					&format!("the point-in-time archive was not removed: {why}"),
				)
				.await;
			}
		}
	}
	databases::delete(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))
}

/// A failed job of the database itself leaves it failed; an upgrade keeps its own status.
pub(crate) async fn job_failed(
	state: &AppState,
	kind: JobKind,
	id: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	if matches!(kind, JobKind::DatabaseRemove | JobKind::DatabasePurge) {
		sqlx::query("UPDATE databases SET status = 'failed', updated_at = NOW() WHERE id = $1")
			.bind(id)
			.execute(&state.db)
			.await?;
		return Ok(());
	}
	sqlx::query(
		"UPDATE databases SET status = 'failed', status_message = $2, updated_at = NOW()
				WHERE id = $1 AND status <> 'upgrading'",
	)
	.bind(id)
	.bind(failure.message("cancelled"))
	.execute(&state.db)
	.await?;
	Ok(())
}
