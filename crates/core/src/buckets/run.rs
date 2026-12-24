//! Bucket jobs. Each takes the lock of the bucket's volume, so none runs beside a backup or a
//! restore of the data.

use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt;
use proto::bucket::{BucketSetup, BucketState, FEATURE_BUCKETS};
use proto::{Event, Stream};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{Bucket, BucketStatus};
use crate::agents::AgentClient;
use crate::error::{AppResult, ServerError};
use crate::ids::BucketId;
use crate::jobs::{self, Job, JobFailure, JobKind};
use crate::logs::JobLog;
use crate::servers::{self, Server};
use crate::state::AppState;

/// The agent waits up to a minute for a starting engine before it sets it up.
const SETUP_TIMEOUT: Duration = Duration::from_secs(120);

fn failed(message: impl Into<String>) -> JobFailure {
	JobFailure::Failed(message.into())
}

fn db_failure(e: &sqlx::Error) -> JobFailure {
	tracing::error!("bucket job database error: {e}");
	failed("database error")
}

/// Keeps the messages a bucket's owner may see and hides the rest.
fn agent_failure(e: ServerError) -> JobFailure {
	match e {
		ServerError::Conflict(m) | ServerError::Validation(m) => failed(m),
		ServerError::ServerNotReady => failed(ServerError::ServerNotReady.to_string()),
		e => {
			warn!("agent request failed: {e}");
			failed("server agent unavailable")
		}
	}
}

/// Queues one job of `bucket`.
///
/// # Errors
/// The database fails.
pub(crate) async fn enqueue(s: &AppState, kind: JobKind, bucket: &Bucket) -> AppResult<()> {
	jobs::enqueue(
		s,
		kind,
		bucket.server_id,
		bucket.id.0,
		format!("volume:{}", bucket.volume_id),
	)
	.await?;
	Ok(())
}

/// Refuses a server whose agent cannot set a bucket up.
pub(crate) async fn check_agent(client: &AgentClient, server: &Server) -> AppResult<()> {
	let health = client.health().await?;
	if health.features.iter().any(|f| f == FEATURE_BUCKETS) {
		return Ok(());
	}
	Err(ServerError::Conflict(format!(
		"the agent on server {} (version {}) is too old for storage buckets: update podkit-agent",
		server.name, health.version
	)))
}

/// The agent of the bucket's server, once it can handle buckets.
pub(crate) async fn client(s: &AppState, bucket: &Bucket) -> AppResult<AgentClient> {
	let server = servers::find(&s.db, bucket.server_id)
		.await?
		.ok_or(ServerError::ServerNotFound)?;
	let client = s.agents.client(s, &server).await?;
	check_agent(&client, &server).await?;
	Ok(client)
}

/// Makes the running engine match the row, and records what it holds.
pub(crate) async fn configure(
	s: &AppState,
	client: &AgentClient,
	bucket: &Bucket,
	container: &str,
) -> AppResult<BucketState> {
	let setup: BucketSetup = super::setup(s, bucket).await?;
	let state: BucketState = client
		.json_within(
			SETUP_TIMEOUT,
			Method::PUT,
			&format!("/v1/containers/{container}/bucket"),
			Some(&setup),
		)
		.await?;
	sqlx::query("UPDATE buckets SET used_bytes = $2 WHERE id = $1")
		.bind(bucket.id)
		.bind(i64::try_from(state.bytes).unwrap_or(i64::MAX))
		.execute(&s.db)
		.await?;
	Ok(state)
}

async fn set_status(
	s: &AppState,
	id: BucketId,
	status: BucketStatus,
	message: Option<&str>,
) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE buckets SET status = $2, status_message = $3 WHERE id = $1")
		.bind(id)
		.bind(status)
		.bind(message)
		.execute(&s.db)
		.await
		.map(|_| ())
}

/// Records on the row why a job of it did not succeed.
pub(crate) async fn fail(
	s: &AppState,
	kind: JobKind,
	id: BucketId,
	failure: &JobFailure,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
	let message = match failure {
		JobFailure::Cancelled => "cancelled",
		JobFailure::Failed(m) => m.as_str(),
	};
	// A change that did not reach a running engine leaves it running as it was.
	let status = (kind != JobKind::BucketConfigure).then_some(BucketStatus::Failed);
	sqlx::query(
		"UPDATE buckets SET status = COALESCE($2, status), status_message = $3 WHERE id = $1",
	)
	.bind(id)
	.bind(status)
	.bind(message)
	.execute(&s.db)
	.await
}

/// Runs one Bucket* job.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise [`JobFailure::Failed`] with a
/// message safe to show the bucket's owner.
pub(crate) async fn run(
	s: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let id = BucketId(job.target_id);
	let Some(bucket) = super::find(&s.db, id).await.map_err(|e| db_failure(&e))? else {
		return Err(failed("storage bucket not found"));
	};
	let remove = matches!(job.kind, JobKind::BucketRemove | JobKind::BucketPurge);
	if bucket.status == BucketStatus::Deleting && !remove {
		return Err(failed("the storage bucket is being deleted"));
	}
	let server = servers::find(&s.db, bucket.server_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("target server not found"))?;
	let client = s
		.agents
		.client(s, &server)
		.await
		.map_err(agent_failure)?;
	match job.kind {
		JobKind::BucketDeploy => {
			check_agent(&client, &server).await.map_err(agent_failure)?;
			deploy(s, job, cancel, log, &bucket, &client).await
		}
		JobKind::BucketConfigure => {
			let Some(container) = bucket
				.container_id
				.as_deref()
				.filter(|_| bucket.status == BucketStatus::Running)
			else {
				// Its next start sets the engine up from the row.
				return Ok(());
			};
			check_agent(&client, &server).await.map_err(agent_failure)?;
			configure(s, &client, &bucket, container)
				.await
				.map_err(agent_failure)?;
			set_status(s, id, BucketStatus::Running, None)
				.await
				.map_err(|e| db_failure(&e))
		}
		JobKind::BucketStop => {
			if let Some(container) = bucket.container_id.as_deref() {
				client
					.send(Method::POST, &format!("/v1/containers/{container}/stop"))
					.await
					.map_err(agent_failure)?;
			}
			set_status(s, id, BucketStatus::Stopped, None)
				.await
				.map_err(|e| db_failure(&e))
		}
		JobKind::BucketRemove => remove_bucket(s, log, &bucket, &client, false).await,
		JobKind::BucketPurge => remove_bucket(s, log, &bucket, &client, true).await,
		_ => Err(failed("not a bucket job")),
	}
}

async fn deploy(
	s: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	bucket: &Bucket,
	client: &AgentClient,
) -> Result<(), JobFailure> {
	// Leaves `running` so the status sync does not flag the container this deploy replaces.
	set_status(s, bucket.id, BucketStatus::Pending, None)
		.await
		.map_err(|e| db_failure(&e))?;
	let spec = super::spec(s, job.id.0, bucket)
		.await
		.map_err(agent_failure)?;
	let team: crate::ids::TeamId = sqlx::query_scalar(
		"SELECT p.team_id FROM environments e JOIN projects p ON p.id = e.project_id
		WHERE e.id = $1",
	)
	.bind(bucket.environment_id)
	.fetch_one(&s.db)
	.await
	.map_err(|e| db_failure(&e))?;
	let admitted = crate::quotas::guard::deploy(&s.db, team, &spec)
		.await
		.map_err(|e| failed(e.to_string()))?;
	let mut events = client.deploy(admitted).await.map_err(agent_failure)?;
	let container = loop {
		let event = tokio::select! {
			() = cancel.cancelled() => return Err(JobFailure::Cancelled),
			event = events.next() => event,
		};
		match event {
			Some(Ok(Event::Log { stream, line })) => log.push(stream, &line).await,
			Some(Ok(Event::Deployed { container_id, .. })) => break container_id,
			Some(Ok(Event::Failed { message })) => return Err(JobFailure::Failed(message)),
			Some(Ok(_)) => {}
			Some(Err(e)) => {
				warn!(bucket = bucket.id.0, "bucket deploy stream failed: {e}");
				return Err(failed("lost connection to server agent"));
			}
			None => return Err(failed("lost connection to server agent")),
		}
	};
	sqlx::query("UPDATE buckets SET container_id = $2 WHERE id = $1")
		.bind(bucket.id)
		.bind(&container)
		.execute(&s.db)
		.await
		.map_err(|e| db_failure(&e))?;
	log.push(Stream::System, "setting up the bucket and its keys")
		.await;
	// Read again: the keys may have changed while the image was pulled.
	let bucket = super::find(&s.db, bucket.id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("storage bucket not found"))?;
	configure(s, client, &bucket, &container)
		.await
		.map_err(agent_failure)?;
	set_status(s, bucket.id, BucketStatus::Running, None)
		.await
		.map_err(|e| db_failure(&e))
}

/// Removes the container and the row. With `purge` the data volume goes too; without it the
/// volume stays as a standalone one.
async fn remove_bucket(
	s: &AppState,
	log: &mut JobLog,
	bucket: &Bucket,
	client: &AgentClient,
	purge: bool,
) -> Result<(), JobFailure> {
	log.push(Stream::System, "removing the bucket's container")
		.await;
	client
		.send(
			Method::DELETE,
			&format!("/v1/services/{}", super::service_name(bucket.id)),
		)
		.await
		.map_err(agent_failure)?;
	let volume = crate::volumes::find(&s.db, bucket.volume_id)
		.await
		.map_err(|e| db_failure(&e))?;
	if purge && let Some(volume) = volume.as_ref().filter(|v| v.source_id.is_none()) {
		log.push(Stream::System, "removing the data volume").await;
		client
			.send(Method::DELETE, &format!("/v1/volumes/{}", volume.name))
			.await
			.map_err(agent_failure)?;
	}
	let mut tx = s.db.begin().await.map_err(|e| db_failure(&e))?;
	sqlx::query("DELETE FROM buckets WHERE id = $1")
		.bind(bucket.id)
		.execute(&mut *tx)
		.await
		.map_err(|e| db_failure(&e))?;
	if purge {
		sqlx::query("DELETE FROM volumes WHERE id = $1")
			.bind(bucket.volume_id)
			.execute(&mut *tx)
			.await
			.map_err(|e| db_failure(&e))?;
	}
	tx.commit().await.map_err(|e| db_failure(&e))
}
