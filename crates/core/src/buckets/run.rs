//! Bucket jobs. Each takes the lock of the bucket's volume, so none runs beside a backup or a
//! restore of the data.

use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt;
use proto::bucket::{BucketSetup, BucketState, FEATURE_BUCKETS};
use proto::{ContainerInfo, ContainerState, Event, Stream};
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

/// The bucket's container when its engine writes to the data volume. A bucket that is not
/// `running` can still have one, left by a failed restart.
pub(crate) async fn writer(client: &AgentClient, bucket: &Bucket) -> AppResult<Option<String>> {
	let Some(container) = bucket.container_id.as_deref() else {
		return Ok(None);
	};
	let writes = match bucket.status {
		BucketStatus::Running => true,
		BucketStatus::Stopped | BucketStatus::Deleting => false,
		// Asked, so that one that is gone is not "started again" afterwards.
		BucketStatus::Pending | BucketStatus::Failed => {
			let listed: Vec<ContainerInfo> = client
				.json(
					Method::GET,
					&format!("/v1/containers?prefix=podkit-bucket-{}-", bucket.id),
					None::<&()>,
				)
				.await?;
			listed.iter().any(|c| {
				c.id == container
					&& matches!(
						c.state,
						ContainerState::Running | ContainerState::Restarting
					)
			})
		}
	};
	Ok(writes.then(|| container.to_owned()))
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

/// What the row says of a change that did not reach the engine.
const NOT_APPLIED: &str = "The engine was not updated, so earlier keys and settings may still work";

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
	let message = if kind == JobKind::BucketConfigure {
		format!("{NOT_APPLIED}: {message}")
	} else {
		message.to_owned()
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
	let client = s.agents.client(s, &server).await.map_err(agent_failure)?;
	match job.kind {
		JobKind::BucketDeploy => {
			let deployed = match check_agent(&client, &server).await {
				Ok(()) => deploy(s, job, cancel, log, &bucket, &client).await,
				Err(e) => Err(agent_failure(e)),
			};
			match deployed {
				Err(failure) => Err(close_access(s, &client, id, failure).await),
				Ok(()) => Ok(()),
			}
		}
		JobKind::BucketConfigure => {
			// Not only a `running` row: a restart that failed before it replaced the
			// container leaves the old engine serving.
			let Some(container) = bucket
				.container_id
				.as_deref()
				.filter(|_| bucket.status != BucketStatus::Stopped)
			else {
				// Its next start sets the engine up from the row.
				return Ok(());
			};
			check_agent(&client, &server).await.map_err(agent_failure)?;
			configure(s, &client, &bucket, container)
				.await
				.map_err(agent_failure)?;
			sqlx::query(
				"UPDATE buckets SET status_message = NULL
				WHERE id = $1 AND (status = 'running' OR starts_with(status_message, $2))",
			)
			.bind(id)
			.bind(NOT_APPLIED)
			.execute(&s.db)
			.await
			.map_err(|e| db_failure(&e))?;
			Ok(())
		}
		JobKind::BucketStop => {
			if let Some(container) = bucket.container_id.as_deref() {
				client
					.send(Method::POST, &format!("/v1/containers/{container}/stop"))
					.await
					.map_err(agent_failure)?;
			}
			sqlx::query("UPDATE buckets SET former_domain = NULL WHERE id = $1")
				.bind(id)
				.execute(&s.db)
				.await
				.map_err(|e| db_failure(&e))?;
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
	let admitted = if bucket.container_id.is_some() {
		crate::quotas::guard::rerun(&s.db, team, &spec).await
	} else {
		crate::quotas::guard::deploy(&s.db, team, &spec).await
	};
	let admitted = admitted.map_err(|e| failed(e.to_string()))?;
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
	let current = super::find(&s.db, bucket.id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("storage bucket not found"))?;
	configure(s, client, &current, &container)
		.await
		.map_err(agent_failure)?;
	// The routes are those of the row the spec was built from: a change since then has a
	// deploy of its own queued.
	sqlx::query(
		"UPDATE buckets SET former_domain = NULL
		WHERE id = $1 AND public = $2 AND domain IS NOT DISTINCT FROM $3 AND public_prefix = $4",
	)
	.bind(bucket.id)
	.bind(bucket.public)
	.bind(&bucket.domain)
	.bind(&bucket.public_prefix)
	.execute(&s.db)
	.await
	.map_err(|e| db_failure(&e))?;
	set_status(s, bucket.id, BucketStatus::Running, None)
		.await
		.map_err(|e| db_failure(&e))
}

/// After a deploy that failed while public access was being moved or closed: removes the
/// engine that may still serve the old routes.
async fn close_access(
	s: &AppState,
	client: &AgentClient,
	id: BucketId,
	failure: JobFailure,
) -> JobFailure {
	match super::find(&s.db, id).await {
		Ok(Some(bucket)) if bucket.former_domain.is_some() => {}
		_ => return failure,
	}
	let removed = client
		.send(
			Method::DELETE,
			&format!("/v1/services/{}", super::service_name(id)),
		)
		.await;
	let outcome = match removed {
		Ok(()) => {
			if let Err(e) = sqlx::query(
				"UPDATE buckets SET former_domain = NULL, container_id = NULL WHERE id = $1",
			)
			.bind(id)
			.execute(&s.db)
			.await
			{
				return db_failure(&e);
			}
			"The bucket's engine was removed, so that the old public access is closed: restart it to bring it back"
		}
		Err(e) => {
			warn!(bucket = id.0, "removing the engine failed: {e}");
			"The old public access is still open: stop the bucket once its server answers"
		}
	};
	match failure {
		JobFailure::Cancelled => JobFailure::Cancelled,
		JobFailure::Failed(m) => failed(format!("{m}. {outcome}")),
	}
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
