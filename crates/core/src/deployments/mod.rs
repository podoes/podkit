//! Deployments: one append-only row per attempt to build and run an
//! application, its status state machine, and the queries over the
//! `deployments` table.

pub mod diff;
pub mod promote;
#[cfg(test)]
mod promote_tests;
mod routes;
pub mod routing;
pub mod run;
pub mod service;
pub mod stages;

use crate::uploads::store::Archive;
use sqlx::PgExecutor;
use time::OffsetDateTime;

use crate::applications::Application;
use crate::error::ServerError;
use crate::ids::{ApplicationId, DeploymentId, UserId};
use crate::jobs::{self, JobFailure, JobKind, LockKey};
use crate::state::AppState;

pub use routes::{DeploymentResponse, diff_router, router};

/// Lifecycle state of a single deployment attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum DeploymentStatus {
	/// Created, not yet picked up by a worker.
	Queued,
	/// Image build in progress.
	Building,
	/// Build finished, container is being created and started.
	Deploying,
	/// Container is up and considered healthy.
	Running,
	/// Build or deploy failed. Terminal.
	Failed,
	/// Was running and was manually stopped, or replaced by a newer deploy. Terminal.
	Stopped,
	/// Was running until the container exited and the agent gave up restarting it.
	Crashed,
	/// Cancelled while queued or in progress. Terminal.
	Cancelled,
}

impl DeploymentStatus {
	/// Returns the lowercase string form used for storage and display.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Queued => "queued",
			Self::Building => "building",
			Self::Deploying => "deploying",
			Self::Running => "running",
			Self::Failed => "failed",
			Self::Stopped => "stopped",
			Self::Crashed => "crashed",
			Self::Cancelled => "cancelled",
		}
	}

	/// Allowed transitions: `queued -> building -> deploying -> running`;
	/// `queued`, `building` and `deploying` may also fail or be cancelled;
	/// `running -> {stopped|crashed}`; `crashed -> stopped`. Anything else
	/// (skip, backward, or out of a terminal state) is rejected.
	#[must_use]
	pub fn can_transition_to(self, next: Self) -> bool {
		use DeploymentStatus::{
			Building, Cancelled, Crashed, Deploying, Failed, Queued, Running, Stopped,
		};

		matches!(
			(self, next),
			(Queued, Building | Failed | Cancelled)
				| (Building, Deploying | Failed | Cancelled)
				| (Deploying, Running | Failed | Cancelled)
				| (Running, Stopped | Crashed)
				| (Crashed, Stopped)
		)
	}
}

/// A status transition the state machine does not allow.
#[derive(Debug, thiserror::Error)]
#[error("invalid deployment status transition: {from:?} -> {to:?}")]
pub struct InvalidTransition {
	/// Status the deployment was in.
	pub from: DeploymentStatus,
	/// Status that was requested.
	pub to: DeploymentStatus,
}

/// One attempt to build and run an application at a specific commit. A
/// retry after failure creates a *new* row, since deployments are an
/// append-only history of attempts; the state machine only governs
/// transitions within one attempt's own lifecycle.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Deployment {
	/// Unique id of this deployment attempt.
	pub id: DeploymentId,
	/// The application being deployed.
	pub application_id: ApplicationId,
	/// Current lifecycle state.
	pub status: DeploymentStatus,
	/// Git commit sha being deployed, once known.
	pub commit_sha: Option<String>,
	/// Tag of the image built for this deployment, once built.
	pub image_tag: Option<String>,
	/// Id of the running container, once created.
	pub container_id: Option<String>,
	/// Failure detail, set when `status` is `Failed`.
	pub error_message: Option<String>,
	/// When the build started, once it starts.
	pub started_at: Option<OffsetDateTime>,
	/// When the attempt reached a terminal state.
	pub finished_at: Option<OffsetDateTime>,
	/// The deployment of another environment whose image this one runs, while it exists.
	pub promoted_from: Option<DeploymentId>,
	/// The name of that deployment's environment, kept after it is deleted.
	pub promoted_from_environment: Option<String>,
}

impl Deployment {
	/// Moves to `next` if [`DeploymentStatus::can_transition_to`] allows it,
	/// stamping `started_at`/`finished_at`. A rejected transition leaves the
	/// deployment untouched.
	///
	/// # Errors
	/// Returns [`InvalidTransition`] if the transition isn't allowed.
	pub fn transition(&mut self, next: DeploymentStatus) -> Result<(), InvalidTransition> {
		use DeploymentStatus::{
			Building, Cancelled, Crashed, Deploying, Failed, Queued, Running, Stopped,
		};

		if !self.status.can_transition_to(next) {
			return Err(InvalidTransition {
				from: self.status,
				to: next,
			});
		}

		self.status = next;
		match next {
			Building => self.started_at = Some(OffsetDateTime::now_utc()),
			Running | Failed | Stopped | Crashed | Cancelled => {
				self.finished_at = Some(OffsetDateTime::now_utc());
			}
			Queued | Deploying => {}
		}

		Ok(())
	}
}

/// Inserts a new deployment row in the `queued` state. `commit_sha` and
/// `image_tag` are pre-filled only for restarts and rollbacks, which reuse
/// an already-built image instead of building from source. Only tests insert a row without
/// queueing its job; everything else goes through [`queue`].
#[cfg(test)]
pub async fn insert(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
	triggered_by: Option<UserId>,
	commit_sha: Option<&str>,
	image_tag: Option<&str>,
) -> Result<Deployment, sqlx::Error> {
	insert_from(
		db,
		application_id,
		triggered_by,
		commit_sha,
		image_tag,
		None,
	)
	.await?
	.ok_or(sqlx::Error::RowNotFound)
}

/// Where a promoted deployment came from: the deployment whose image it runs and the name
/// of that deployment's environment.
#[derive(Debug, Clone, Copy)]
pub struct Origin<'a> {
	pub deployment: DeploymentId,
	pub environment: &'a str,
}

/// [`insert`], recording the deployment it was promoted from when there is one.
async fn insert_from(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
	triggered_by: Option<UserId>,
	commit_sha: Option<&str>,
	image_tag: Option<&str>,
	origin: Option<Origin<'_>>,
) -> Result<Option<Deployment>, sqlx::Error> {
	// Nothing is inserted for an application that is being deleted: its containers would
	// outlive the row. One that is gone is left to the foreign key, which answers 404.
	sqlx::query_as!(
		Deployment,
		r#"
			INSERT INTO deployments (id, application_id, triggered_by, commit_sha, image_tag,
				promoted_from, promoted_from_environment)
			SELECT $1, $2, $3, $4, $5, $6, $7
			WHERE NOT EXISTS (
				SELECT 1 FROM applications
				WHERE id = $2 AND deleting_since > NOW() - INTERVAL '10 minutes')
			RETURNING
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
		"#,
		DeploymentId::generate().0,
		application_id.0,
		triggered_by.map(|u| u.0),
		commit_sha,
		image_tag,
		origin.map(|o| o.deployment.0),
		origin.map(|o| o.environment),
	)
	.fetch_optional(db)
	.await
}

/// Whether a queued deployment may run the application's pre-deploy command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Predeploy {
	/// The deploy decides ([`crate::predeploy::applies`]).
	AsConfigured,
	/// A move or a failover puts what already ran somewhere else.
	Skip,
}

fn being_deleted() -> ServerError {
	ServerError::Conflict("This application is being deleted.".to_owned())
}

/// Inserts a queued deployment for `app` and enqueues its Deploy job, which
/// is the single entry point for deploy, restart, rollback, promotion and webhook.
/// With `reuse`, the new row carries that deployment's image and commit so
/// the job redeploys it without cloning or building.
///
/// # Errors
/// [`ServerError::Validation`] when `reuse` never produced an image, or a
/// database error.
pub async fn queue(
	state: &AppState,
	app: &Application,
	triggered_by: Option<UserId>,
	reuse: Option<&Deployment>,
) -> Result<Deployment, ServerError> {
	crate::moves::ensure_not_moving(&state.db, app).await?;
	queue_from(state, app, triggered_by, reuse, None, "push", None).await
}

/// [`queue`], naming what started a deploy nobody asked for (`push`, `auto-update`) in its
/// audit event.
///
/// # Errors
/// See [`queue`].
pub async fn queue_as(
	state: &AppState,
	app: &Application,
	triggered_by: Option<UserId>,
	reuse: Option<&Deployment>,
	trigger: &str,
) -> Result<Deployment, ServerError> {
	crate::moves::ensure_not_moving(&state.db, app).await?;
	queue_from(state, app, triggered_by, reuse, None, trigger, None).await
}

/// [`queue`] for the archive `upload` that `podkit up` just sent.
///
/// # Errors
/// See [`queue`].
pub async fn queue_upload(
	state: &AppState,
	app: &Application,
	triggered_by: UserId,
	upload: i64,
) -> Result<Deployment, ServerError> {
	crate::moves::ensure_not_moving(&state.db, app).await?;
	queue_from(
		state,
		app,
		Some(triggered_by),
		None,
		None,
		"upload",
		Some(upload),
	)
	.await
}

/// [`queue`] for a promotion: `source` is a deployment of the matching application in
/// another environment, and the new deployment of `app` runs its image. The Deploy job
/// brings the image over first when the two applications run on different servers.
///
/// # Errors
/// As [`queue`].
pub async fn queue_promotion(
	state: &AppState,
	app: &Application,
	triggered_by: UserId,
	source: &Deployment,
	source_environment: &str,
) -> Result<Deployment, ServerError> {
	let origin = Origin {
		deployment: source.id,
		environment: source_environment,
	};
	crate::moves::ensure_not_moving(&state.db, app).await?;
	check_promotion(state, app, source).await?;
	queue_from(
		state,
		app,
		Some(triggered_by),
		Some(source),
		Some(origin),
		"promote",
		None,
	)
	.await
}

/// The policy rules on where the promoted image came from, judged against the application it
/// is promoted to. The deploy job judges it again.
async fn check_promotion(
	state: &AppState,
	app: &Application,
	source: &Deployment,
) -> Result<(), ServerError> {
	let team = crate::projects::team_of(&state.db, app.project_id)
		.await?
		.ok_or(ServerError::ProjectNotFound)?;
	let keys = crate::policies::origin::of_deployment(&state.db, source.id).await?;
	let facts: Vec<_> = keys
		.iter()
		.filter_map(|k| crate::policies::Fact::parse(k))
		.collect();
	let resource = crate::policies::Resource::new(crate::policies::Kind::Application, app.id.0);
	let _cleared = crate::policies::check(&state.db, team, Some(resource), &facts).await?;
	Ok(())
}

/// The deploy a move runs on the target (`moves::run`): `app` already points at it. With
/// `reuse`, the image and commit of that deployment (copied there first); without, a fresh
/// build or pull. No quota check, since the application is counted already, and no audit
/// event: the move has its own.
///
/// # Errors
/// [`ServerError::Validation`] when `reuse` has no image; the database fails.
pub async fn queue_for_move(
	state: &AppState,
	app: &Application,
	triggered_by: Option<UserId>,
	reuse: Option<&Deployment>,
) -> Result<Deployment, ServerError> {
	let image_tag = match reuse {
		Some(d) => Some(d.image_tag.as_deref().ok_or_else(|| {
			ServerError::Validation("that deployment never produced an image".to_owned())
		})?),
		None => None,
	};
	let live = latest_running(&state.db, app.id).await?;
	let archive = reuse
		.or(live.as_ref())
		.map_or(Archive::Newest, |d| Archive::Of(d.id));
	insert_and_enqueue(
		state,
		app,
		triggered_by,
		reuse.and_then(|d| d.commit_sha.as_deref()),
		image_tag,
		None,
		Predeploy::Skip,
		archive,
	)
	.await
}

/// A deployment for an application that failover put on a new server: it builds the commit
/// that was live (a git source) or pulls the image reference again, since the old server's
/// image cannot be copied. The deploy job reads the commit from the row.
///
/// # Errors
/// The database fails.
pub async fn queue_for_failover(
	state: &AppState,
	app: &Application,
) -> Result<Deployment, ServerError> {
	let live = latest_running(&state.db, app.id).await?;
	insert_and_enqueue(
		state,
		app,
		None,
		live.as_ref().and_then(|d| d.commit_sha.as_deref()),
		None,
		None,
		Predeploy::Skip,
		live.as_ref().map_or(Archive::Newest, |d| Archive::Of(d.id)),
	)
	.await
}

/// Inserts the deployment and its Deploy job in one transaction. The deployment's foreign key
/// holds the application row against a delete until the job is there, so the delete (which
/// takes that row first, `mark_deleting`) either sees the job and cancels it or finds the
/// application marked and refuses this one: no job is left for a deployment the delete took.
#[allow(
	clippy::too_many_arguments,
	reason = "the columns of the new row and what its job may do"
)]
async fn insert_and_enqueue(
	state: &AppState,
	app: &Application,
	triggered_by: Option<UserId>,
	commit_sha: Option<&str>,
	image_tag: Option<&str>,
	origin: Option<Origin<'_>>,
	predeploy: Predeploy,
	archive: Archive,
) -> Result<Deployment, ServerError> {
	let mut tx = state.db.begin().await?;
	let deployment = insert_from(
		&mut *tx,
		app.id,
		triggered_by,
		commit_sha,
		image_tag,
		origin,
	)
	.await?
	.ok_or_else(being_deleted)?;
	if predeploy == Predeploy::Skip {
		crate::predeploy::set_state(&mut *tx, deployment.id, crate::predeploy::State::Skip).await?;
	}
	if app.source_kind == crate::applications::SourceKind::Upload {
		let builds = image_tag.is_none();
		crate::uploads::store::attach(&mut tx, app.id, deployment.id, archive, builds).await?;
	}
	jobs::insert(
		&mut *tx,
		JobKind::Deploy,
		app.server_id,
		deployment.id.0,
		LockKey::App(app.id),
	)
	.await?;
	tx.commit().await?;
	state.jobs.notify.notify_one();
	Ok(deployment)
}

async fn queue_from(
	state: &AppState,
	app: &Application,
	triggered_by: Option<UserId>,
	reuse: Option<&Deployment>,
	origin: Option<Origin<'_>>,
	trigger: &str,
	uploaded: Option<i64>,
) -> Result<Deployment, ServerError> {
	let image_tag = reuse
		.map(|t| {
			t.image_tag.as_deref().ok_or_else(|| {
				ServerError::Validation(
					"target deployment never produced an image to redeploy".to_string(),
				)
			})
		})
		.transpose()?;
	let commit_sha = reuse.and_then(|t| t.commit_sha.as_deref());
	let builds = reuse.is_none() && app.source_kind != crate::applications::SourceKind::Image;
	crate::quotas::service::check_deploy_app(state, app, "application", builds).await?;
	if builds {
		crate::quotas::service::check_builds(state, app).await?;
	}

	let deployment = insert_and_enqueue(
		state,
		app,
		triggered_by,
		commit_sha,
		image_tag,
		origin,
		Predeploy::AsConfigured,
		match (uploaded, reuse) {
			(Some(id), _) => Archive::Uploaded(id),
			(None, Some(d)) => Archive::Of(d.id),
			(None, None) => Archive::Newest,
		},
	)
	.await?;
	if triggered_by.is_none()
		&& let Some(ctx) = crate::audit::system_in_project(&state.db, app.project_id).await
	{
		crate::audit::record(
			&state.db,
			&ctx,
			if reuse.is_some() {
				"app.rollback"
			} else {
				"app.deploy"
			},
			crate::audit::Target::new("application", app.id)
				.named(&app.slug)
				.in_project(app.project_id),
			crate::audit::Diff::new()
				.set("deployment_id", deployment.id.0)
				.set("trigger", trigger.to_owned()),
		)
		.await;
	}
	Ok(deployment)
}

/// The server a promoted deployment's image is on now: the server of the application the
/// deployment it came from belongs to. `None` for a deployment that was not promoted, or
/// whose source has since been deleted.
pub async fn promotion_source_server(
	db: impl PgExecutor<'_>,
	id: DeploymentId,
) -> Result<Option<crate::ids::ServerId>, sqlx::Error> {
	sqlx::query_scalar!(
		r#"
			SELECT a.server_id AS "server_id: crate::ids::ServerId"
			FROM deployments d
			JOIN deployments src ON src.id = d.promoted_from
			JOIN applications a ON a.id = src.application_id
			WHERE d.id = $1
		"#,
		id.0,
	)
	.fetch_optional(db)
	.await
}

/// Persists the mutable fields of `d` (status plus what changes alongside
/// it) as one attempt progresses through its own lifecycle.
pub async fn update(db: impl PgExecutor<'_>, d: &Deployment) -> Result<(), sqlx::Error> {
	sqlx::query!(
		r#"
			UPDATE deployments SET
				status = $2,
				commit_sha = $3,
				image_tag = $4,
				container_id = $5,
				error_message = $6,
				started_at = $7,
				finished_at = $8
			WHERE id = $1
		"#,
		d.id.0,
		d.status.as_str(),
		d.commit_sha,
		d.image_tag,
		d.container_id,
		d.error_message,
		d.started_at,
		d.finished_at,
	)
	.execute(db)
	.await?;
	Ok(())
}

/// Sets a status (and optionally an error message) on one row without
/// loading it first, stamping `started_at`/`finished_at` the way
/// [`Deployment::transition`] does. Does not check the state machine; the
/// caller decides whether the move is legal. Returns the updated row.
pub async fn set_status(
	db: impl PgExecutor<'_>,
	id: DeploymentId,
	status: DeploymentStatus,
	error_message: Option<&str>,
) -> Result<Deployment, sqlx::Error> {
	sqlx::query_as!(
		Deployment,
		r#"
			UPDATE deployments SET
				status = $2::varchar,
				error_message = COALESCE($3, error_message),
				started_at = CASE WHEN $2::varchar = 'building' THEN NOW() ELSE started_at END,
				finished_at = CASE
					WHEN $2::varchar IN ('running', 'failed', 'stopped', 'crashed', 'cancelled') THEN NOW()
					ELSE finished_at
				END
			WHERE id = $1
			RETURNING
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
		"#,
		id.0,
		status.as_str(),
		error_message,
	)
	.fetch_one(db)
	.await
}

/// Looks up a deployment by id alone, with no application or team check.
/// Only for the job runner, which gets the id from a job row it created.
pub async fn find_by_id(
	db: impl PgExecutor<'_>,
	id: DeploymentId,
) -> Result<Option<Deployment>, sqlx::Error> {
	sqlx::query_as!(
		Deployment,
		r#"
			SELECT
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
			FROM deployments
			WHERE id = $1
		"#,
		id.0,
	)
	.fetch_optional(db)
	.await
}

/// Looks up a deployment by id, scoped to its application so a deployment
/// id from another application never resolves.
pub async fn find(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
	id: DeploymentId,
) -> Result<Option<Deployment>, sqlx::Error> {
	sqlx::query_as!(
		Deployment,
		r#"
			SELECT
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
			FROM deployments
			WHERE id = $2 AND application_id = $1
		"#,
		application_id.0,
		id.0,
	)
	.fetch_optional(db)
	.await
}

/// Lists an application's deployments, newest first. `before` is the
/// keyset cursor: only ids strictly below it are returned.
pub async fn list(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
	before: Option<DeploymentId>,
	limit: i64,
) -> Result<Vec<Deployment>, sqlx::Error> {
	sqlx::query_as!(
		Deployment,
		r#"
			SELECT
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
			FROM deployments
			WHERE application_id = $1 AND ($2::BIGINT IS NULL OR id < $2)
			ORDER BY id DESC
			LIMIT $3
		"#,
		application_id.0,
		before.map(|b| b.0),
		limit,
	)
	.fetch_all(db)
	.await
}

/// The restart target: the newest deployment that produced an image.
pub async fn latest_with_image(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
) -> Result<Option<Deployment>, sqlx::Error> {
	sqlx::query_as!(
		Deployment,
		r#"
			SELECT
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
			FROM deployments
			WHERE application_id = $1 AND image_tag IS NOT NULL
			ORDER BY id DESC
			LIMIT 1
		"#,
		application_id.0,
	)
	.fetch_optional(db)
	.await
}

/// The application's newest deployment still marked `running`.
pub async fn latest_running(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
) -> Result<Option<Deployment>, sqlx::Error> {
	sqlx::query_as!(
		Deployment,
		r#"
			SELECT
				id AS "id!: DeploymentId",
				application_id AS "application_id!: ApplicationId",
				status AS "status!: DeploymentStatus",
				commit_sha, image_tag, container_id, error_message,
				started_at, finished_at,
				promoted_from AS "promoted_from: DeploymentId", promoted_from_environment
			FROM deployments
			WHERE application_id = $1 AND status = 'running'
			ORDER BY id DESC
			LIMIT 1
		"#,
		application_id.0,
	)
	.fetch_optional(db)
	.await
}

/// Marks every other `running` or `crashed` deployment of the application
/// `stopped`: the one that just went live replaced them.
pub async fn retire_others(
	db: impl PgExecutor<'_>,
	application_id: ApplicationId,
	current: DeploymentId,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE deployments SET status = 'stopped', finished_at = NOW()
		WHERE application_id = $1 AND id <> $2 AND status IN ('running', 'crashed')",
		application_id.0,
		current.0,
	)
	.execute(db)
	.await?;
	Ok(())
}

/// Ends the deployment of a failed or cancelled job.
pub(crate) async fn job_failed(
	state: &AppState,
	id: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	let status = match failure {
		JobFailure::Cancelled => "cancelled",
		JobFailure::Failed(_) => "failed",
	};
	// The status guard keeps a deployment that already went live from being rewritten.
	sqlx::query(
		"UPDATE deployments SET status = $2, error_message = $3, finished_at = NOW()
				WHERE id = $1 AND status IN ('queued', 'building', 'deploying')",
	)
	.bind(id)
	.bind(status)
	.bind(failure.message("cancelled"))
	.execute(&state.db)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn new_deployment() -> Deployment {
		Deployment {
			id: DeploymentId(1),
			application_id: ApplicationId(1),
			status: DeploymentStatus::Queued,
			commit_sha: None,
			image_tag: None,
			container_id: None,
			error_message: None,
			started_at: None,
			finished_at: None,
			promoted_from: None,
			promoted_from_environment: None,
		}
	}

	#[test]
	fn happy_path_forward_transitions_succeed() {
		let mut d = new_deployment();
		assert!(d.transition(DeploymentStatus::Building).is_ok());
		assert!(d.transition(DeploymentStatus::Deploying).is_ok());
		assert!(d.transition(DeploymentStatus::Running).is_ok());
		assert_eq!(d.status, DeploymentStatus::Running);
		assert!(d.finished_at.is_some());
	}

	#[test]
	fn build_failure_shortcuts_to_failed() {
		let mut d = new_deployment();
		d.transition(DeploymentStatus::Building).unwrap();
		assert!(d.transition(DeploymentStatus::Failed).is_ok());
		assert_eq!(d.status, DeploymentStatus::Failed);
	}

	#[test]
	fn skipping_a_state_is_rejected() {
		let mut d = new_deployment();
		assert!(d.transition(DeploymentStatus::Deploying).is_err());
		assert_eq!(
			d.status,
			DeploymentStatus::Queued,
			"rejected transition must not mutate state"
		);
	}

	#[test]
	fn backward_transition_is_rejected() {
		let mut d = new_deployment();
		d.transition(DeploymentStatus::Building).unwrap();
		d.transition(DeploymentStatus::Deploying).unwrap();
		d.transition(DeploymentStatus::Running).unwrap();
		assert!(d.transition(DeploymentStatus::Building).is_err());
	}

	#[test]
	fn transition_out_of_terminal_failed_is_rejected() {
		let mut d = new_deployment();
		d.transition(DeploymentStatus::Building).unwrap();
		d.transition(DeploymentStatus::Failed).unwrap();
		assert!(d.transition(DeploymentStatus::Deploying).is_err());
	}

	#[test]
	fn running_can_be_stopped() {
		let mut d = new_deployment();
		d.transition(DeploymentStatus::Building).unwrap();
		d.transition(DeploymentStatus::Deploying).unwrap();
		d.transition(DeploymentStatus::Running).unwrap();
		assert!(d.transition(DeploymentStatus::Stopped).is_ok());
	}

	#[test]
	fn in_progress_states_can_be_cancelled() {
		for steps in [
			&[][..],
			&[DeploymentStatus::Building][..],
			&[DeploymentStatus::Building, DeploymentStatus::Deploying][..],
		] {
			let mut d = new_deployment();
			for s in steps {
				d.transition(*s).unwrap();
			}
			assert!(d.transition(DeploymentStatus::Cancelled).is_ok());
			assert!(d.finished_at.is_some());
		}
	}

	#[test]
	fn queued_can_fail_without_building() {
		let mut d = new_deployment();
		assert!(d.transition(DeploymentStatus::Failed).is_ok());
	}

	#[test]
	fn running_can_crash_and_a_crash_can_be_stopped() {
		let mut d = new_deployment();
		d.transition(DeploymentStatus::Building).unwrap();
		d.transition(DeploymentStatus::Deploying).unwrap();
		d.transition(DeploymentStatus::Running).unwrap();
		assert!(d.transition(DeploymentStatus::Crashed).is_ok());
		assert!(d.transition(DeploymentStatus::Running).is_err());
		assert!(d.transition(DeploymentStatus::Stopped).is_ok());
	}

	#[test]
	fn terminal_states_have_no_exits() {
		use DeploymentStatus::{
			Building, Cancelled, Crashed, Deploying, Failed, Queued, Running, Stopped,
		};
		let all = [
			Queued, Building, Deploying, Running, Failed, Stopped, Crashed, Cancelled,
		];
		for from in [Failed, Stopped, Cancelled] {
			for to in all {
				assert!(!from.can_transition_to(to), "{from:?} -> {to:?}");
			}
		}
		assert!(!Running.can_transition_to(Failed));
		assert!(!Running.can_transition_to(Cancelled));
		assert!(!Crashed.can_transition_to(Failed));
	}
}
