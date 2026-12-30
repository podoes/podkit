//! The Deploy job: turns one queued deployment row into a running
//! container by streaming `POST /v1/deploy` to the application's server
//! agent and mirroring the agent's events onto the deployment row and the
//! job log.

use futures_util::StreamExt;
use proto::{
	Build, BuildOptions, DeploySpec, Event, GitAuth, Phase, RegistryAuth, Routing, Source, Strategy,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{Deployment, DeploymentStatus};
use crate::agents::AgentClient;
use crate::agents::FleetError;
use crate::agents::Launch;
use crate::applications::{self, Application, BuildStrategy, SourceKind, StoredRegistryAuth};
use crate::builds;
use crate::dns_providers;
use crate::error::ServerError;
use crate::health_gate::machine::{Machine, Signal};
use crate::ids::{DeploymentId, TeamId};
use crate::jobs::{Job, JobFailure, define_db_failure, failed};
use crate::logs::JobLog;
use crate::previews::{self, Pin};
use crate::servers::Server;
use crate::state::AppState;
use crate::{
	deployments, env_vars, links, networks, policies, predeploy, registries, scope, shared_env,
	uploads, volumes,
};

const LOST_CONNECTION: &str = "lost connection to server agent";

define_db_failure!(pub(super) db_failure, "deploy job database error");

/// What a later re-run of this deployment's container may keep.
async fn remember(
	state: &AppState,
	deployment: DeploymentId,
	spec: &DeploySpec,
	origin: &[String],
) -> Result<(), sqlx::Error> {
	let facts = policies::ran(&state.db, spec, Some(origin)).await?;
	policies::origin::record_facts(&state.db, deployment, &facts).await
}

/// Pulls `pin`, the digest that ran, instead of the tag the application names now. The
/// application's registry login goes only to its own registry.
fn pin_image(spec: &mut DeploySpec, pin: Option<&str>, set: Option<&str>) {
	let (
		Some(pin),
		Source::Image {
			reference,
			auth,
			pull: true,
		},
	) = (pin, &mut spec.source)
	else {
		return;
	};
	if !set.is_some_and(|set| policies::origin::same_registry(set, pin)) {
		*auth = None;
	}
	pin.clone_into(reference);
}

/// Whether `deployment` puts back what this application already ran, and whether it is a
/// move or a failover doing so.
async fn is_rerun(db: &sqlx::PgPool, deployment: &Deployment) -> Result<(bool, bool), sqlx::Error> {
	sqlx::query_as(
		"SELECT d.predeploy IS NOT DISTINCT FROM 'skip' OR EXISTS (SELECT 1 FROM deployments e
				WHERE e.application_id = d.application_id AND e.image_tag = d.image_tag
					AND e.id <> d.id
					AND (e.status IN ('running', 'stopped') OR e.deployed_config IS NOT NULL)),
			d.predeploy IS NOT DISTINCT FROM 'skip'
		FROM deployments d WHERE d.id = $1",
	)
	.bind(deployment.id.0)
	.fetch_one(db)
	.await
}

/// Runs one Deploy job. Every `Err` is mapped onto the deployment row by
/// the worker (`jobs::fail_target`), so this only moves the row through
/// `building -> deploying -> running` on the way to success.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise
/// [`JobFailure::Failed`] with a message safe to show the deployment owner.
#[allow(
	clippy::too_many_lines,
	reason = "the deploy stream is one loop over the agent's events"
)]
pub async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let mut deployment = deployments::find_by_id(&state.db, DeploymentId(job.target_id))
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("deployment not found"))?;
	let application = applications::find_by_id(&state.db, deployment.application_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("application not found"))?;
	let (team, server) = load_server(state, &application).await?;

	refuse_starter(state, team, deployment.id).await?;

	// Putting back what already ran keeps what it ran with, whatever the policy rules say
	// now: an image that ran here before, or a move or failover. Both are decided before the
	// build, which names an image.
	let (rerun, moved) = is_rerun(&state.db, &deployment)
		.await
		.map_err(|e| db_failure(&e))?;
	let origin = policies::origin::of(&state.db, &application, &deployment, moved)
		.await
		.map_err(|e| db_failure(&e))?;
	policies::origin::record(&state.db, deployment.id, &origin.facts)
		.await
		.map_err(|e| db_failure(&e))?;
	// What a re-run goes back to is read before this deployment names an image of its own.
	let keep = if rerun {
		Some(
			policies::origin::ran_before(&state.db, &deployment, &origin.facts)
				.await
				.map_err(|e| db_failure(&e))?,
		)
	} else {
		None
	};
	// Decided before the build, which names an image for a deployment that had none.
	let runs_predeploy = predeploy::applies(
		&state.db,
		application.id,
		deployment.id,
		deployment.image_tag.as_deref(),
	)
	.await
	.map_err(|e| db_failure(&e))?;
	if runs_predeploy {
		predeploy::set_state(&state.db, deployment.id, predeploy::State::Pending)
			.await
			.map_err(|e| db_failure(&e))?;
	}
	advance(state, &mut deployment, DeploymentStatus::Building).await?;

	// A git application is built before anything starts: on its own server (taking one of
	// its build places), or on a build server and moved over.
	let mut build_slot = None;
	if application.source_kind != SourceKind::Image && deployment.image_tag.is_none() {
		let plan = builds::plan_for(&state.db, team, application.id, server.id)
			.await
			.map_err(|e| db_failure(&e))?;
		if plan.remote {
			build_elsewhere(
				state,
				team,
				&application,
				&mut deployment,
				&server,
				&plan,
				cancel,
				log,
				rerun,
			)
			.await?;
		} else {
			build_slot = Some(take_slot(&plan, &server.name, cancel, log).await?);
		}
	}

	// A promotion runs the image of a deployment in another environment; when that one runs
	// on another server, the image is moved here first, the way a remote build's is.
	bring_promoted_image(state, team, &deployment, &server, cancel, log).await?;

	let (mut spec, notes) = build_spec(state, &application, &deployment, &server).await?;
	let configured = predeploy::settings(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?;
	if runs_predeploy {
		spec.predeploy = configured.clone().spec();
	}
	pin_image(
		&mut spec,
		origin.pin.as_deref(),
		application.image.as_deref(),
	);
	for note in &notes {
		log.push(proto::Stream::System, note).await;
	}

	let client = state.agents.client(state, &server).await.map_err(|e| {
		warn!(server = %server.id, "cannot reach server agent: {e}");
		match e {
			ServerError::ServerNotReady => failed(e.to_string()),
			_ => failed("server agent unavailable"),
		}
	})?;
	require_features(&client, &spec, &server).await?;
	if let Source::Git { commit, build, .. } = &spec.source {
		require_commit_pin(state, &application, &client, commit.as_deref()).await?;
		require_build_modes(state, &application, &client, build).await?;
	}
	// Held until the build has read it; dropping it removes the copy on the server.
	let mut _staged = None;
	if let Source::Upload { path, build, .. } = &mut spec.source {
		require_build_modes(state, &application, &client, build).await?;
		let (guard, at) =
			uploads::stage::stage(state, &client, &server.name, deployment.id).await?;
		*path = at;
		_staged = Some(guard);
	}
	let admitted =
		crate::quotas::guard::app(&state.db, team, &spec, &origin.facts, keep.as_deref()).await;
	let admitted = admitted.map_err(|e| failed(e.to_string()))?;
	// Only an admitted deploy changes who may reach a preview: a refused one leaves it as it
	// was. The spec already carries the rules that are written here.
	previews::protect_again(state, application.id)
		.await
		.map_err(|e| failed(e.to_string()))?;
	let mut events = client.deploy(admitted).await.map_err(|e| {
		warn!(server = %server.id, "failed to start deploy stream: {e}");
		match e {
			// A refusal of the control plane's own, which says what to do.
			FleetError::Conflict(why) => failed(why),
			_ => failed("server agent unavailable"),
		}
	})?;

	let mut deploying = false;
	let mut in_predeploy = false;
	// Only a deploy with a health gate has a health to follow.
	let mut health = spec
		.health
		.is_some()
		.then(|| Machine::new(0, std::time::Duration::ZERO, false, false));
	loop {
		let event = tokio::select! {
			() = cancel.cancelled() => {
				settle_health(state, &deployment, None).await;
				return Err(JobFailure::Cancelled);
			}
			event = events.next() => event,
		};
		match event {
			Some(Ok(Event::Log { stream, line })) => log.push(stream, &line).await,
			Some(Ok(Event::Phase { phase })) => {
				let next = match phase {
					Phase::PreDeploy => Some(predeploy::State::Running),
					// The container is being started, so the command before it passed.
					Phase::Starting if in_predeploy => Some(predeploy::State::Done),
					_ => None,
				};
				if let Some(next) = next {
					in_predeploy = next == predeploy::State::Running;
					if let Err(e) = predeploy::set_state(&state.db, deployment.id, next).await {
						warn!(
							deployment = deployment.id.0,
							"failed to store the pre-deploy state: {e}"
						);
					}
				}
				if phase == Phase::HealthCheck {
					follow_health(state, &deployment, &mut health, Signal::Started, None).await;
				}
				if !deploying
					&& matches!(
						phase,
						Phase::PreDeploy
							| Phase::Starting
							| Phase::HealthCheck
							| Phase::Swapping
							| Phase::Canary
					) {
					// The build is over: the next one may take its place.
					drop(build_slot.take());
					advance(state, &mut deployment, DeploymentStatus::Deploying).await?;
					deploying = true;
				}
			}
			Some(Ok(Event::Deployed {
				container_id,
				image,
				commit_sha,
			})) => {
				follow_health(state, &deployment, &mut health, Signal::Deployed, None).await;
				if !deploying {
					advance(state, &mut deployment, DeploymentStatus::Deploying).await?;
				}
				deployment.container_id = Some(container_id);
				deployment.image_tag = Some(image);
				if commit_sha.is_some() {
					deployment.commit_sha = commit_sha;
				}
				advance(state, &mut deployment, DeploymentStatus::Running).await?;
				if let Err(e) = remember(state, deployment.id, &spec, &origin.facts).await {
					warn!(
						deployment = deployment.id.0,
						"failed to keep what the policies saw run: {e}"
					);
				}
				record_running(state, team, &application, &deployment, &spec, &configured).await;
				return Ok(());
			}
			Some(Ok(Event::Failed { message })) => {
				let message = log.redact(&message).into_owned();
				follow_health(
					state,
					&deployment,
					&mut health,
					Signal::DeployFailed,
					Some(&message),
				)
				.await;
				settle_health(state, &deployment, Some(&message)).await;
				return Err(JobFailure::Failed(message));
			}
			Some(Ok(
				Event::DumpWritten { .. }
				| Event::Progress { .. }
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
				warn!(deployment = deployment.id.0, "deploy stream failed: {e}");
				settle_health(state, &deployment, None).await;
				return Err(failed(LOST_CONNECTION));
			}
			None => {
				settle_health(state, &deployment, None).await;
				return Err(failed(LOST_CONNECTION));
			}
		}
	}
}

/// Refuses a deploy whose starter has lost the right to it since it was queued.
async fn refuse_starter(
	state: &AppState,
	team: TeamId,
	deployment: DeploymentId,
) -> Result<(), JobFailure> {
	// A deploy a person started (the dashboard, an API token) does not run once the
	// administrator has suspended them. A webhook or a schedule started by nobody does.
	let starter_suspended: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM deployments d JOIN users u ON u.id = d.triggered_by
			WHERE d.id = $1 AND u.suspended_at IS NOT NULL)",
	)
	.bind(deployment.0)
	.fetch_one(&state.db)
	.await
	.map_err(|e| db_failure(&e))?;
	if starter_suspended {
		return Err(failed(ServerError::AccountSuspended.to_string()));
	}

	// Nor once an Owner has removed them from the team. Not being a member is not enough: the
	// owner of a lent server who drains it queues deploys of the borrowing team's applications.
	let starter_removed: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM deployments d JOIN users u ON u.id = d.triggered_by
			JOIN removed_team_members r ON r.team_id = $2 AND r.email = lower(u.email)
			WHERE d.id = $1 AND NOT EXISTS (SELECT 1 FROM team_members m
				WHERE m.team_id = $2 AND m.user_id = u.id))",
	)
	.bind(deployment.0)
	.bind(team.0)
	.fetch_one(&state.db)
	.await
	.map_err(|e| db_failure(&e))?;
	if starter_removed {
		return Err(failed(
			"The person who started this deploy was removed from the team.",
		));
	}
	Ok(())
}

/// Refuses, before anything is sent, what the server's agent is too old to do.
async fn require_features(
	client: &AgentClient,
	spec: &DeploySpec,
	server: &Server,
) -> Result<(), JobFailure> {
	if spec.canary.is_none() && spec.predeploy.is_none() {
		return Ok(());
	}
	let health = client
		.health()
		.await
		.map_err(|_| failed("the agent did not answer"))?;
	let has = |feature: &str| health.features.iter().any(|f| f == feature);
	if spec.canary.is_some() && !has(proto::FEATURE_CANARY) {
		return Err(failed(crate::canary::NEEDS_NEWER_AGENT));
	}
	// An older agent would ignore the command and deploy without running it.
	if spec.predeploy.is_some() && !has(proto::FEATURE_PREDEPLOY) {
		return Err(failed(format!(
			"the agent on {} (version {}) is too old to run the pre-deploy command: update podkit-agent",
			server.name, health.version
		)));
	}
	Ok(())
}

/// What follows a deploy that came up: the moved domains are let go, what it ran with is kept,
/// its image is scanned and the deployments it replaced are stopped. None of it fails the
/// deploy.
async fn record_running(
	state: &AppState,
	team: TeamId,
	application: &Application,
	deployment: &Deployment,
	spec: &DeploySpec,
	configured: &predeploy::Settings,
) {
	if let Some(routing) = &spec.routing
		&& let Err(e) = crate::domains::release_moved(state, application.id, routing).await
	{
		warn!(
			deployment = deployment.id.0,
			"failed to release the moved domains: {e}"
		);
	}
	let mut ran = deployments::diff::Fingerprint::of(spec, application, &state.secrets);
	ran.set_predeploy(configured);
	if let Some(session) = crate::secret_providers::session::current() {
		ran.keep_references(spec, &session.templates(), &state.secrets);
		if let Err(e) = session
			.record(
				state,
				team,
				application.project_id,
				deployment.id,
				application.id,
			)
			.await
		{
			warn!(
				deployment = deployment.id.0,
				"failed to keep what the deployment read from secret providers: {e}"
			);
		}
	}
	if let Err(e) = deployments::diff::store(&state.db, deployment.id, &ran).await {
		warn!(
			deployment = deployment.id.0,
			"failed to keep what the deployment ran with: {e}"
		);
	}
	if let Err(e) = crate::sleep::mark_awake(&state.db, application.id).await {
		warn!(
			deployment = deployment.id.0,
			"failed to mark the application awake: {e}"
		);
	}
	// Queued, never awaited: the deploy is done whether or not the scan ever runs.
	if let Some(image) = deployment.image_tag.as_deref() {
		crate::scanning::queue(
			state,
			application.server_id,
			crate::scanning::Target {
				kind: crate::scanning::ResourceKind::Application,
				resource_id: application.id.0,
				image_ref: image,
				deployment: Some(deployment.id),
			},
		)
		.await;
	}
	if let Err(e) = deployments::retire_others(&state.db, application.id, deployment.id).await {
		warn!(
			deployment = deployment.id.0,
			"failed to mark replaced deployments stopped: {e}"
		);
	}
}

/// Takes one of the build places of the server that builds, waiting for a free one.
async fn take_slot(
	plan: &builds::Plan,
	server_name: &str,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<builds::slots::Slot, JobFailure> {
	if let Some(slot) = builds::slots::try_take(plan.server, plan.max_concurrent) {
		return Ok(slot);
	}
	log.push(
		proto::Stream::System,
		&format!(
			"waiting for a build place on {server_name} (it builds {} at a time)",
			plan.max_concurrent
		),
	)
	.await;
	builds::slots::acquire(plan.server, plan.max_concurrent, cancel)
		.await
		.ok_or(JobFailure::Cancelled)
}

/// Builds a git application on its build server and moves the image to `server`. On return
/// the deployment names the image, so the deploy that follows runs it without building.
#[allow(
	clippy::too_many_arguments,
	reason = "the team is the application's, which for a lent server is not the server's"
)]
async fn build_elsewhere(
	state: &AppState,
	team: TeamId,
	application: &Application,
	deployment: &mut Deployment,
	server: &Server,
	plan: &builds::Plan,
	cancel: &CancellationToken,
	log: &mut JobLog,
	rerun: bool,
) -> Result<(), JobFailure> {
	let builder = scope::server(&state.db, team, plan.server)
		.await
		.map_err(|_| failed("the build server no longer exists"))?;
	if builder.status != crate::servers::ServerStatus::Active {
		return Err(failed(format!(
			"the build server {} is not ready (its agent is not running)",
			builder.name
		)));
	}
	let source = app_source(state, application, deployment).await?;
	log.push(
		proto::Stream::System,
		&format!("building on {}", builder.name),
	)
	.await;
	let slot = take_slot(plan, &builder.name, cancel, log).await?;
	let builder_client = state.agents.client(state, &builder).await.map_err(|e| {
		warn!(server = %builder.id, "cannot reach the build server's agent: {e}");
		failed("the build server's agent is unavailable")
	})?;
	let mut _staged = None;
	let (repo_url, git_ref, commit, auth, build, upload) = match source {
		Source::Git {
			repo_url,
			git_ref,
			commit,
			auth,
			build,
			..
		} => (repo_url, git_ref, commit, auth, build, None),
		Source::Upload { sha256, build, .. } => {
			let (guard, path) =
				uploads::stage::stage(state, &builder_client, &builder.name, deployment.id).await?;
			_staged = Some(guard);
			(
				String::new(),
				String::new(),
				Some(sha256),
				GitAuth::None,
				build,
				Some(path),
			)
		}
		Source::Image { .. } => return Err(failed("application has no source to build")),
	};
	if upload.is_none() {
		require_commit_pin(state, application, &builder_client, commit.as_deref()).await?;
	}
	require_build_modes(state, application, &builder_client, &build).await?;
	let uploaded = upload.is_some();
	let request = proto::BuildRequest {
		service: format!("app-{}", application.id),
		repo_url,
		git_ref,
		commit,
		auth,
		build,
		options: BuildOptions {
			allow_private_git: Some(state.outbound.allow_private()),
			..plan.options()
		},
		upload,
	};
	let admitted = if rerun {
		crate::quotas::guard::rebuild(&state.db, team, &request).await
	} else {
		crate::quotas::guard::build(&state.db, team, &request).await
	};
	let admitted = admitted.map_err(|e| failed(e.to_string()))?;
	let (image, commit_sha) =
		builds::delivery::build(&builder_client, admitted, cancel, log).await?;
	drop(slot);

	let target = state.agents.client(state, server).await.map_err(|e| {
		warn!(server = %server.id, "cannot reach server agent: {e}");
		failed("server agent unavailable")
	})?;
	builds::delivery::deliver(&builder_client, &target, &image, cancel, log).await?;
	deployment.image_tag = Some(image);
	// An archive's build is named by its digest, which is no commit.
	deployment.commit_sha = (!uploaded).then_some(commit_sha);
	Ok(())
}

/// Moves a promoted deployment's image from the server of the deployment it came from to
/// `server`, when they differ. Nothing for any other deployment.
///
/// # Errors
/// The source server is gone or not ready, either agent cannot be reached, or the move
/// fails ([`builds::delivery::deliver`]).
async fn bring_promoted_image(
	state: &AppState,
	team: TeamId,
	deployment: &Deployment,
	server: &Server,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let Some(from) = deployments::promotion_source_server(&state.db, deployment.id)
		.await
		.map_err(|e| db_failure(&e))?
		.filter(|from| *from != server.id)
	else {
		return Ok(());
	};
	let Some(image) = deployment.image_tag.as_deref() else {
		return Err(failed("the promoted deployment has no image"));
	};
	let source = scope::resource_server(&state.db, team, from)
		.await
		.map_err(|_| failed("the server the image was promoted from no longer exists"))?;
	if source.status != crate::servers::ServerStatus::Active {
		return Err(failed(format!(
			"the server the image is on ({}) is not ready (its agent is not running)",
			source.name
		)));
	}
	log.push(
		proto::Stream::System,
		&format!(
			"promoted image is on {}, copying it to {}",
			source.name, server.name
		),
	)
	.await;
	let from_client = state.agents.client(state, &source).await.map_err(|e| {
		warn!(server = %source.id, "cannot reach the source server's agent: {e}");
		failed(format!("the agent of {} is unavailable", source.name))
	})?;
	let to_client = state.agents.client(state, server).await.map_err(|e| {
		warn!(server = %server.id, "cannot reach server agent: {e}");
		failed("server agent unavailable")
	})?;
	builds::delivery::deliver(&from_client, &to_client, image, cancel, log).await
}

/// Feeds the health machine and stores the state it reaches. Best effort: the deploy itself
/// does not depend on this row.
async fn follow_health(
	state: &AppState,
	deployment: &Deployment,
	health: &mut Option<Machine>,
	signal: Signal,
	detail: Option<&str>,
) {
	let Some(machine) = health else {
		return;
	};
	let before = machine.state;
	machine.on(signal, std::time::Duration::ZERO);
	let Some(now) = machine.state.filter(|s| Some(*s) != before) else {
		return;
	};
	if let Err(e) = crate::health_gate::set_state(&state.db, deployment.id, now, detail).await {
		warn!(
			deployment = deployment.id.0,
			"failed to store health state: {e}"
		);
	}
}

/// A deploy that ends without a verdict (cancelled, lost connection) must not stay "waiting
/// for health". Without a detail the row goes; a rollback's row stays, as unhealthy, so the
/// timeline keeps saying what it was.
async fn settle_health(state: &AppState, deployment: &Deployment, detail: Option<&str>) {
	let result = crate::health_gate::settle_waiting(&state.db, deployment.id, detail).await;
	if let Err(e) = result {
		warn!(
			deployment = deployment.id.0,
			"failed to settle health state: {e}"
		);
	}
}

/// The job runs without a team context, so the server is resolved through the application's
/// project. The team returned is the application's, which for a lent server is not the
/// server's own.
pub(crate) async fn load_server(
	state: &AppState,
	application: &Application,
) -> Result<(TeamId, Server), JobFailure> {
	let team = sqlx::query_scalar!(
		r#"SELECT team_id AS "team_id!: TeamId" FROM projects WHERE id = $1"#,
		application.project_id.0,
	)
	.fetch_optional(&state.db)
	.await
	.map_err(|e| db_failure(&e))?
	.ok_or_else(|| failed("project not found"))?;

	let server = scope::resource_server(&state.db, team, application.server_id)
		.await
		.map_err(|e| match e {
			ServerError::ServerNotFound => failed("target server not found"),
			ServerError::Sqlx(e) => db_failure(&e),
			_ => failed("failed to look up target server"),
		})?;
	Ok((team, server))
}

#[allow(
	clippy::too_many_lines,
	reason = "the merged cards each added a step; one flow reads better unsplit"
)]
pub(crate) async fn build_spec(
	state: &AppState,
	application: &Application,
	deployment: &Deployment,
	server: &Server,
) -> Result<(DeploySpec, Vec<String>), JobFailure> {
	let container_port = u16::try_from(application.container_port)
		.map_err(|_| failed("application container_port is out of range"))?;

	let mut source = app_source(state, application, deployment).await?;
	if let (
		Some(id),
		Source::Image {
			auth, pull: true, ..
		},
	) = (application.registry_id, &mut source)
	{
		*auth = Some(
			registries::service::auth_for(state, id)
				.await
				.map_err(|e| {
					tracing::error!(
						application = application.id.0,
						"saved registry unusable: {e}"
					);
					failed("failed to load the saved registry login")
				})?,
		);
	}

	// Served by the proxy of another server (its edge): this server answers the edge's
	// requests on its private entrypoint, and the edge holds certificates and access rules.
	let edge = crate::edge::edge_server(&state.db, application)
		.await
		.map_err(|e| db_failure(&e))?;
	let custom =
		super::routing::custom_routing(state, application, edge.as_ref().unwrap_or(server)).await?;
	let (volumes, files) = volumes::spec(&state.db, &state.secrets, application.id)
		.await
		.map_err(|e| {
			tracing::error!("failed to load volumes: {e}");
			failed("failed to load volumes")
		})?;
	let persistent = volumes
		.iter()
		.filter(|v| !matches!(v.source, proto::VolumeSource::Tmpfs { .. }))
		.count();
	// A volume can only be mounted by one container at a time, unless the owner marked the
	// volumes shared: then the copies roll like any others.
	let replica_config = crate::replicas::config(&state.db, application.id)
		.await
		.map_err(|e| {
			tracing::error!("failed to load replica settings: {e}");
			failed("failed to load the replica settings")
		})?;
	if let Some(config) = &replica_config {
		// A volume added after the setting was saved is caught here, before anything starts.
		config
			.check_volumes(persistent)
			.map_err(|e| failed(e.to_string()))?;
	}
	let scaled = replica_config.is_some_and(|c| c.is_scaled());
	// A tmpfs is the container's own, so it keeps nothing from running side by side.
	let strategy = if persistent == 0 || scaled {
		Strategy::Rolling
	} else {
		Strategy::Recreate
	};
	let health = crate::health_gate::config(&state.db, application.id)
		.await
		.map_err(|e| {
			tracing::error!("failed to load health settings: {e}");
			failed("failed to load the health settings")
		})?
		.map(|config| config.to_gate(container_port));

	// An MCP server is reached through the gateway on its environment's network, by its
	// alias: it is never routed publicly, and a stdio one runs behind the agent's bridge.
	let mcp = crate::mcp_servers::find(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?;
	let aliases: Vec<String> = mcp
		.iter()
		.flat_map(|_| {
			[
				crate::mcp_servers::alias(&application.slug),
				crate::mcp_servers::unique_alias(application.id),
			]
		})
		// A tailnet sidecar reaches the application through this alias.
		.chain(
			crate::tailscale::service::wants_alias(&state.db, application.id)
				.await
				.map_err(|e| db_failure(&e))?
				.then(|| crate::tailscale::spec::target_alias(application.id)),
		)
		.collect();
	let mut options = proto::ContainerOptions {
		files,
		..Default::default()
	};
	if let Some(mcp) = mcp
		.as_ref()
		.filter(|m| m.transport == crate::mcp_servers::Transport::Stdio)
	{
		options.mcp_bridge = Some(proto::McpBridge {
			port: container_port,
			path: mcp.path.clone(),
			command: mcp.args(&state.secrets).map_err(|e| {
				tracing::error!(application = application.id.0, "{e}");
				failed("failed to read the MCP command")
			})?,
		});
	}
	let request_log = crate::request_log::service::enabled(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?;
	// Internal-only takes the application off the ingress, the way an MCP server is.
	let routing = (mcp.is_none() && !custom.internal_only).then(|| {
		let http_hosts = vec![applications::public_hostname(&application.slug, server)];
		match &edge {
			Some(_) => Routing {
				http_hosts,
				https_hosts: Vec::new(),
				dns_hosts: Vec::new(),
				paths: Vec::new(),
				www: Vec::new(),
				https_port: None,
				access: custom.access.clone(),
				edge_hosts: custom.hosts(),
				tunnel_hosts: Vec::new(),
				request_log,
			},
			None => Routing {
				http_hosts,
				https_hosts: custom.https_hosts.clone(),
				dns_hosts: custom.dns_hosts.clone(),
				paths: custom.paths.clone(),
				www: custom.www.clone(),
				https_port: Some(state.config.ingress_for(server).https_port).filter(|p| *p != 443),
				access: custom.access.clone(),
				edge_hosts: Vec::new(),
				tunnel_hosts: custom.tunnel_hosts.clone(),
				request_log,
			},
		}
	});
	let ingress = dns_providers::ingress_for(state, server)
		.await
		.map_err(|e| {
			tracing::error!("failed to load DNS providers: {e}");
			failed("failed to load DNS providers")
		})?;
	if edge.is_some() && routing.is_some() && ingress.private.is_none() {
		return Err(failed(
			"the application is served from another server, which needs this one to have a private address",
		));
	}
	let routed = routing.is_some();
	let sleep = crate::sleep::settings(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?
		.spec()
		.filter(|_| routed);
	if sleep.is_some() && edge.is_some() {
		return Err(failed(
			"Sleeping when idle needs the application to be served by its own server's proxy.",
		));
	}
	let mut canary = crate::canary::settings(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?
		.filter(|_| routed);
	if canary.is_some()
		&& crate::canary::claimed_plain(&state.db, deployment.id)
			.await
			.map_err(|e| db_failure(&e))?
	{
		canary = None;
	}
	if let Some(policy) = &canary {
		policy.check_ramp().map_err(failed)?;
	}
	let canary = canary.map(|policy| policy.spec());
	if canary.is_some() && edge.is_some() {
		return Err(failed(
			"Canary rollouts need the application to be served by its own server's proxy.",
		));
	}
	// Only a label: the check that redeploys runs in the control plane.
	let auto_update = application.source_kind == SourceKind::Image
		&& crate::auto_update::enabled(&state.db, application.id)
			.await
			.map_err(|e| db_failure(&e))?;

	Ok((
		DeploySpec {
			service: format!("app-{}", application.id),
			instance_id: deployment.id.0,
			source,
			env: load_env(state, application).await?,
			command: None,
			container_port: Some(container_port),
			routing,
			network_aliases: Vec::new(),
			volumes,
			published_ports: Vec::new(),
			memory_bytes: application
				.memory_limit_mb
				.map(|mb| i64::from(mb) * 1024 * 1024),
			cpu_cores: application.cpu_limit.map(f64::from),
			strategy,
			gpus: None,
			entrypoint: None,
			shm_bytes: None,
			stop_timeout_s: None,
			networks: Vec::new(),
			options,
			attach: networks::attach::for_resource(
				&state.db,
				networks::attach::Home {
					kind: networks::ResourceKind::Application,
					id: application.id.0,
					environment: application.environment_id,
					server: application.server_id,
				},
				&aliases,
			)
			.await
			.map_err(|e| {
				tracing::error!("failed to resolve networks: {e}");
				failed("failed to resolve the application's networks")
			})?,
			ingress,
			health,
			replicas: replica_config.map(|c| c.spec(routed)),
			auto_update,
			sleep,
			canary,
			egress: None,
			predeploy: None,
			ready: None,
		},
		custom.notes,
	))
}

/// What runs for `application` now, as the Quadlet view shows it: [`build_spec`] for the
/// newest running deployment (or else the newest that produced an image), so the units match
/// the container. An application never deployed gets the spec its first deploy would send,
/// except that a git one is not cloned: no credential is minted for a page view, and the
/// source says what would be built.
pub(crate) async fn current_spec(
	state: &AppState,
	application: &Application,
) -> Result<DeploySpec, JobFailure> {
	let running = deployments::latest_running(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?
		.filter(|d| d.image_tag.is_some());
	let deployment = match running {
		Some(d) => Some(d),
		None => deployments::latest_with_image(&state.db, application.id)
			.await
			.map_err(|e| db_failure(&e))?,
	};
	let unbuilt = deployment.is_none() && application.source_kind != SourceKind::Image;
	let deployment = deployment.unwrap_or_else(|| Deployment {
		id: DeploymentId(0),
		application_id: application.id,
		status: DeploymentStatus::Queued,
		commit_sha: None,
		// Stands in for the build, which a view never starts; replaced below.
		image_tag: unbuilt.then(|| format!("podkit-app-{}:latest", application.id)),
		container_id: None,
		error_message: None,
		started_at: None,
		finished_at: None,
		promoted_from: None,
		promoted_from_environment: None,
	});
	let (_, server) = load_server(state, application).await?;
	let (mut spec, _) = build_spec(state, application, &deployment, &server).await?;
	if unbuilt {
		let build = build_for(state, application).await?;
		spec.source = match application.source_kind {
			SourceKind::Upload => Source::Upload {
				path: String::new(),
				sha256: String::new(),
				build,
				options: proto::BuildOptions::default(),
			},
			_ => Source::Git {
				repo_url: application.repo_url.clone().unwrap_or_default(),
				git_ref: application.git_ref.clone(),
				commit: None,
				auth: GitAuth::None,
				build,
				options: proto::BuildOptions::default(),
			},
		};
	}
	Ok(spec)
}

/// How the agent builds `application`: its strategy, with the settings that belong to it.
async fn build_for(state: &AppState, application: &Application) -> Result<Build, JobFailure> {
	Ok(match application.build_strategy {
		BuildStrategy::Dockerfile => Build::Dockerfile {
			path: application.dockerfile_path.clone(),
		},
		BuildStrategy::Nixpacks => Build::Nixpacks,
		BuildStrategy::Railpack => Build::Railpack,
		BuildStrategy::Static => Build::Static(
			builds::static_settings(&state.db, application.id)
				.await
				.map_err(|e| db_failure(&e))?
				.site(),
		),
	})
}

/// Why an agent cannot build `build` for this deploy, or `Ok`. A Railpack or static build needs
/// [`proto::FEATURE_BUILD_MODES`]; without it the agent would fail the request with an error
/// about an unknown variant. Railpack runs `BuildKit` privileged, which is root on a rootful
/// agent, so a fork's preview (code a maintainer only approved to build) is not built that way.
pub(crate) fn build_refusal(
	build: &Build,
	features: &[String],
	(rootless, version): (Option<bool>, &str),
	fork_preview: bool,
) -> Option<String> {
	if matches!(build, Build::Dockerfile { .. } | Build::Nixpacks) {
		return None;
	}
	if !features.iter().any(|f| f == proto::FEATURE_BUILD_MODES) {
		return Some(format!(
			"the agent (version {version}) cannot build with Railpack or as a static site; update podkit-agent"
		));
	}
	(matches!(build, Build::Railpack) && fork_preview && rootless != Some(true)).then(|| {
		"a fork's preview is not built with Railpack on a server whose Podman is not rootless; Railpack runs BuildKit as root there"
			.to_owned()
	})
}

/// Applies [`build_refusal`] to what the agent reports.
pub(crate) async fn require_build_modes(
	state: &AppState,
	application: &Application,
	client: &crate::agents::AgentClient,
	build: &Build,
) -> Result<(), JobFailure> {
	if matches!(build, Build::Dockerfile { .. } | Build::Nixpacks) {
		return Ok(());
	}
	let health = client
		.health()
		.await
		.map_err(|_| failed("the agent did not answer"))?;
	let fork = matches!(build, Build::Railpack) && fork_preview(state, application).await?;
	match build_refusal(
		build,
		&health.features,
		(health.rootless, &health.version),
		fork,
	) {
		Some(why) => Err(failed(why)),
		None => Ok(()),
	}
}

/// Whether `application` is the preview of a fork's pull request.
async fn fork_preview(state: &AppState, application: &Application) -> Result<bool, JobFailure> {
	Ok(matches!(
		previews::pin_for_application(&state.db, application.id)
			.await
			.map_err(|e| db_failure(&e))?,
		Some(Pin::Commit { fork: true, .. })
	))
}

/// The commit a build of `application` must check out: the one a preview is pinned to (a
/// fork's is the approved one), `None` for every other application.
///
/// # Errors
/// The application is a fork's preview that nobody approved, or the database fails.
async fn preview_commit(
	state: &AppState,
	application: &Application,
) -> Result<Option<String>, JobFailure> {
	match previews::pin_for_application(&state.db, application.id)
		.await
		.map_err(|e| db_failure(&e))?
	{
		Some(Pin::Commit { sha, .. }) => Ok(Some(sha)),
		Some(Pin::Unapproved) => Err(failed(
			"the changes of this fork were not approved; a maintainer comments /preview on the pull request to approve them",
		)),
		Some(Pin::Branch) | None => Ok(None),
	}
}

/// Refuses a fork's preview on an agent that would build the branch tip instead of the
/// approved commit: one that does not list [`proto::FEATURE_COMMIT_PIN`].
pub(crate) async fn require_commit_pin(
	state: &AppState,
	application: &Application,
	client: &crate::agents::AgentClient,
	commit: Option<&str>,
) -> Result<(), JobFailure> {
	if commit.is_none() {
		return Ok(());
	}
	if !fork_preview(state, application).await? {
		return Ok(());
	}
	let health = client
		.health()
		.await
		.map_err(|_| failed("the agent did not answer"))?;
	if health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_COMMIT_PIN)
	{
		return Ok(());
	}
	Err(failed(format!(
		"the agent (version {}) cannot build an exact commit, so a fork's preview is not built on it; update podkit-agent",
		health.version
	)))
}

/// What the agent runs. A deployment that already has an image (restart,
/// rollback) reuses it as it is on the server. Otherwise a git app is cloned
/// and built, and an image app pulls its reference again, so a redeploy or a
/// registry webhook picks up a moved tag. After a pull the agent reports the
/// digest reference, which is what a later rollback runs.
pub(crate) async fn app_source(
	state: &AppState,
	application: &Application,
	deployment: &Deployment,
) -> Result<Source, JobFailure> {
	if let Some(reference) = &deployment.image_tag {
		return Ok(Source::Image {
			reference: reference.clone(),
			pull: false,
			auth: None,
		});
	}
	match application.source_kind {
		SourceKind::Image => Ok(Source::Image {
			reference: application
				.image
				.clone()
				.ok_or_else(|| failed("application has no image"))?,
			pull: true,
			auth: registry_auth(state, application)?,
		}),
		SourceKind::Git => Ok(Source::Git {
			repo_url: application
				.repo_url
				.clone()
				.ok_or_else(|| failed("application has no repository"))?,
			git_ref: application.git_ref.clone(),
			commit: match preview_commit(state, application).await? {
				Some(pinned) => Some(pinned),
				// Only a failover deploy has a commit before it has built anything.
				None => deployment.commit_sha.clone(),
			},
			auth: git_auth(state, application).await?,
			build: build_for(state, application).await?,
			options: BuildOptions {
				allow_private_git: Some(state.outbound.allow_private()),
				..builds::options_for(&state.db, application)
					.await
					.map_err(|e| db_failure(&e))?
			},
		}),
		SourceKind::Upload => Ok(Source::Upload {
			// Where the archive is on the server that builds is known once it is sent.
			path: String::new(),
			sha256: uploads::store::of_deployment(&state.db, deployment.id)
				.await
				.map_err(|e| db_failure(&e))?
				.map(|u| u.sha256)
				.unwrap_or_default(),
			build: build_for(state, application).await?,
			options: builds::options_for(&state.db, application)
				.await
				.map_err(|e| db_failure(&e))?,
		}),
	}
}

pub(crate) fn registry_auth(
	state: &AppState,
	application: &Application,
) -> Result<Option<RegistryAuth>, JobFailure> {
	let Some(sealed) = application.registry_auth.as_deref() else {
		return Ok(None);
	};
	let stored = state
		.secrets
		.decrypt(sealed)
		.ok()
		.and_then(|json| serde_json::from_str::<StoredRegistryAuth>(&json).ok())
		.ok_or_else(|| {
			tracing::error!(
				application = application.id.0,
				"registry credential decrypt failed"
			);
			failed("failed to decrypt registry credentials")
		})?;
	Ok(Some(RegistryAuth {
		username: stored.username,
		password: stored.password,
		server: None,
	}))
}

/// One credential per application: an ssh key for ssh repo urls, a token
/// for https ones. `create`/`update` only ever store the matching one.
async fn git_auth(state: &AppState, application: &Application) -> Result<GitAuth, JobFailure> {
	let decrypt = |sealed: &[u8]| {
		state.secrets.decrypt(sealed).map_err(|e| {
			tracing::error!(
				application = application.id.0,
				"credential decrypt failed: {e}"
			);
			failed("failed to decrypt repository credential")
		})
	};
	// A provider application clones with what the provider gives now: a token minted for this
	// clone for a GitHub App, the stored access token for GitLab, Gitea and Bitbucket.
	if let (Some(provider), Some(repo)) =
		(application.git_provider_id, application.git_repo.as_deref())
	{
		let access = crate::git_providers::service::clone_access(state, provider, repo)
			.await
			.map_err(|e| {
				tracing::warn!(application = application.id.0, error = %e, "clone access failed");
				failed(format!("could not get access to the repository: {e}"))
			})?;
		return Ok(GitAuth::HttpsToken {
			token: access.token,
			username: access.username,
		});
	}
	if let Some(key) = application.deploy_key_id {
		let sealed = crate::ssh_keys::sealed_private_key(&state.db, key)
			.await
			.map_err(|e| {
				tracing::error!(
					application = application.id.0,
					"deploy key lookup failed: {e}"
				);
				failed("failed to load the deploy key")
			})?
			.ok_or_else(|| failed("the application's deploy key no longer exists"))?;
		let _ = crate::ssh_keys::touch(&state.db, key).await;
		return Ok(GitAuth::SshKey {
			private_key: decrypt(&sealed)?,
		});
	}
	if let Some(sealed) = application.git_token.as_deref() {
		return Ok(GitAuth::HttpsToken {
			token: decrypt(sealed)?,
			username: None,
		});
	}
	Ok(GitAuth::None)
}

pub async fn load_env(
	state: &AppState,
	application: &Application,
) -> Result<Vec<(String, String)>, JobFailure> {
	let rows = env_vars::list(&state.db, application.id)
		.await
		.map_err(|e| {
			tracing::error!("failed to load env vars: {e}");
			failed("failed to load env vars")
		})?;

	let mut env = Vec::with_capacity(rows.len());
	for row in rows {
		let value = state.secrets.decrypt(&row.value).map_err(|e| {
			tracing::error!(
				application = application.id.0,
				"env var {} decrypt failed: {e}",
				row.key
			);
			failed(format!("failed to decrypt env var {}", row.key))
		})?;
		env.push((row.key, value));
	}
	// Inherit the shared variables (team < project < environment); the application's own win.
	let mut env = shared_env::resolve::app_env(
		state,
		application.project_id,
		application.environment_id,
		env,
	)
	.await
	.map_err(|e| {
		tracing::error!(application = application.id.0, "shared variables: {e}");
		failed(e.to_string())
	})?;
	// The gateway's variables are podkit's to set: they win over a user's of the same name.
	let gateway = links::env(state, application.id).await.map_err(|e| {
		tracing::error!(
			application = application.id.0,
			"failed to load gateway env: {e}"
		);
		failed("failed to load the application's model links")
	})?;
	env.retain(|(key, _)| !gateway.iter().any(|(g, _)| g == key));
	env.extend(gateway);
	let mcp = crate::mcp_servers::env(state, application.id)
		.await
		.map_err(|e| {
			tracing::error!(
				application = application.id.0,
				"failed to load MCP env: {e}"
			);
			failed("failed to load the application's MCP links")
		})?;
	env.retain(|(key, _)| !mcp.iter().any(|(g, _)| g == key));
	env.extend(mcp);
	Ok(env)
}

/// Moves the row to `next` and persists it.
async fn advance(
	state: &AppState,
	deployment: &mut Deployment,
	next: DeploymentStatus,
) -> Result<(), JobFailure> {
	deployment
		.transition(next)
		.map_err(|e| failed(e.to_string()))?;
	deployments::update(&state.db, deployment)
		.await
		.map_err(|e| db_failure(&e))
}
