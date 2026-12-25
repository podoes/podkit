//! Periodic status sync: agent health per server, then crash detection for the
//! deployments and databases the agent is supposed to be running.

use std::collections::HashMap;
use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt;
use proto::{ContainerInfo, ContainerState};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::{Server, ServerStatus};
use crate::agents::AgentClient;
use crate::error::ServerError;
use crate::ids::{ApplicationId, DatabaseId, DeploymentId, ServerId, UserId};
use crate::quotas::service::is_instance_admin;
use crate::state::AppState;

const INTERVAL: Duration = Duration::from_secs(30);
const CONCURRENT_SERVERS: usize = 8;
const CONTAINER_PREFIX: &str = "podkit-";

struct RunningDeployment {
	id: DeploymentId,
	application_id: ApplicationId,
	container_id: String,
}

struct RunningDatabase {
	id: DatabaseId,
	container_id: String,
}

/// Checks every active and local server every 30 s until `shutdown`.
pub async fn run(state: AppState, shutdown: CancellationToken) {
	loop {
		sweep(&state).await;
		tokio::select! {
			() = shutdown.cancelled() => return,
			() = tokio::time::sleep(INTERVAL) => {}
		}
	}
}

pub(crate) async fn sweep(state: &AppState) {
	let servers = match super::list_for_sync(&state.db).await {
		Ok(servers) => servers,
		Err(e) => {
			tracing::warn!(error = %e, "status sync could not list servers");
			return;
		}
	};
	// Every agent is asked first, so a team's servers are judged on one sweep as a whole: when
	// most of them miss it together, the fault may be podkit's own network (`super::health`).
	let probed: Vec<(Server, Probe)> = futures_util::stream::iter(servers)
		.map(|server| async move {
			let probe = probe(state, &server).await;
			(server, probe)
		})
		.buffer_unordered(CONCURRENT_SERVERS)
		.collect()
		.await;
	let checks: Vec<super::health::Probed> = probed
		.iter()
		.map(|(server, probe)| super::health::Probed {
			server: server.id,
			team: server.team_id,
			name: server.name.clone(),
			reached: probe.is_ok(),
		})
		.collect();
	let changes = super::health::record(state, &checks, time::OffsetDateTime::now_utc()).await;
	futures_util::stream::iter(probed)
		.for_each_concurrent(CONCURRENT_SERVERS, |(server, probe)| async move {
			settle(state, &server, probe).await;
		})
		.await;
	crate::edge::sweep(state).await;
	crate::failover::sweep(state, &changes).await;
}

/// What asking a server's agent found: the agent and what it reported, or why it did not answer.
type Probe = Result<(AgentClient, proto::Health), String>;

async fn probe(state: &AppState, server: &Server) -> Probe {
	let client = state
		.agents
		.client(state, server)
		.await
		.map_err(|e| e.to_string())?;
	let health = client.health().await.map_err(|e| e.to_string())?;
	Ok((client, health))
}

/// What the server's page says while its Traefik also routes containers podkit did not make. On
/// `local`, which every team has a row of, only the instance administrator's team is told: the
/// names of the machine's containers are theirs, as in the host view.
async fn route_warning(
	db: &PgPool,
	server: &Server,
	names: &[String],
) -> Result<Option<String>, sqlx::Error> {
	if names.is_empty() {
		return Ok(None);
	}
	if server.is_local {
		let members: Vec<i64> =
			sqlx::query_scalar("SELECT user_id FROM team_members WHERE team_id = $1")
				.bind(server.team_id)
				.fetch_all(db)
				.await?;
		let mut admins_team = false;
		for user in members {
			admins_team |= is_instance_admin(db, UserId(user)).await?;
		}
		if !admins_team {
			return Ok(None);
		}
	}
	Ok(Some(format!(
		"Traefik also routes containers podkit did not make: {}. Their labels could take an \
		 application's route. Remove each and run it again with the label \
		 podkit.service=<its name>, then deploy an application that has a domain: podkit then \
		 limits Traefik to its own containers.",
		names.join(", ")
	)))
}

/// Everything that follows from a server's check: its status, then, when it answered, the
/// work the agent's answer makes possible.
async fn settle(state: &AppState, server: &Server, probe: Probe) {
	let (client, health) = match probe {
		Ok(answer) => answer,
		Err(message) => return mark_unreachable(state, server, &message).await,
	};
	let warning = route_warning(&state.db, server, &health.unfiltered_routes)
		.await
		.unwrap_or_else(|e| {
			tracing::warn!(server = %server.id, error = %e, "status sync could not read who to tell about routes");
			None
		});
	if let Err(e) = super::mark_active(&state.db, server.id, warning.as_deref()).await {
		tracing::warn!(server = %server.id, error = %e, "status sync could not mark server active");
	}
	if let Err(e) = super::record_podman(&state.db, server.id, &health).await {
		tracing::warn!(server = %server.id, error = %e, "status sync could not store the Podman version");
	}
	if server.status == ServerStatus::Unreachable {
		crate::notifications::hooks::server_recovered(state, server.id.0).await;
	}
	// Best effort: a failure here says nothing about reachability.
	super::hardware::refresh(&state.db, server.id, &client).await;

	crate::failover::renew(state, server, &client, &health).await;

	crate::links::sync(state, server.id, &client).await;

	crate::egress::sync::reconcile(state, server, &client, &health).await;

	crate::dns_providers::reconcile(state, server, &client, &health).await;

	crate::cloudflare::service::reconcile(state, server, &client, &health).await;

	crate::sleep::events::pull(state, server, &client, &health).await;

	super::service::reconcile_proxy(state, server, &client).await;

	// Before the crash sweep: a release that died inside its rollback window is put back
	// rather than only marked crashed.
	crate::health_gate::watch::sweep(state, server.id, &client).await;

	if let Err(e) = crate::databases::upgrade::reconcile(state, server.id).await {
		tracing::warn!(server = %server.id, error = %e, "queueing database upgrades failed");
	}
	if let Err(e) = crate::databases::pooler::reconcile(state, server.id, &client).await {
		tracing::warn!(server = %server.id, error = %e, "status sync could not check poolers");
	}

	if let Err(e) = mark_crashed(state, server.id, &client).await {
		tracing::warn!(server = %server.id, error = %e, "status sync could not check containers");
	}
}

async fn mark_unreachable(state: &AppState, server: &Server, message: &str) {
	if let Err(e) = super::mark_unreachable(&state.db, server.id, message).await {
		tracing::warn!(server = %server.id, error = %e, "status sync could not mark server unreachable");
	}
	if server.status == ServerStatus::Active {
		crate::notifications::hooks::server_unreachable(state, server.id.0, message).await;
	}
}

/// Marks deployments `crashed` and databases and storage buckets `failed` when the container the
/// row says is running is gone or dead. An application being moved is left alone: for a
/// while its live row's container is on the other server.
async fn mark_crashed(
	state: &AppState,
	server: ServerId,
	client: &AgentClient,
) -> Result<(), ServerError> {
	let running = sqlx::query_as!(
		RunningDeployment,
		r#"
			SELECT d.id AS "id: DeploymentId", d.application_id AS "application_id: ApplicationId",
				d.container_id AS "container_id!"
			FROM deployments d
			JOIN applications a ON a.id = d.application_id
			WHERE a.server_id = $1 AND d.status = 'running' AND d.container_id IS NOT NULL
				-- A moving application's container is on the other server for a while.
				AND NOT EXISTS (SELECT 1 FROM application_moves m
					WHERE m.application_id = a.id AND m.status IN ('queued', 'running'))
		"#,
		server as ServerId
	)
	.fetch_all(&state.db)
	.await?;
	let databases = sqlx::query_as!(
		RunningDatabase,
		r#"
			SELECT id AS "id: DatabaseId", container_id AS "container_id!"
			FROM databases
			WHERE server_id = $1 AND status = 'running' AND container_id IS NOT NULL
		"#,
		server as ServerId
	)
	.fetch_all(&state.db)
	.await?;
	let buckets: Vec<(i64, String)> = sqlx::query_as(
		"SELECT id, container_id::TEXT FROM buckets
		WHERE server_id = $1 AND status = 'running' AND container_id IS NOT NULL",
	)
	.bind(server)
	.fetch_all(&state.db)
	.await?;
	if running.is_empty() && databases.is_empty() && buckets.is_empty() {
		return Ok(());
	}

	let containers: Vec<ContainerInfo> = client
		.json(
			Method::GET,
			&format!("/v1/containers?prefix={CONTAINER_PREFIX}"),
			None::<&()>,
		)
		.await?;
	let by_id: HashMap<&str, &ContainerInfo> =
		containers.iter().map(|c| (c.id.as_str(), c)).collect();

	for deployment in &running {
		let Some(message) = crash_message(&deployment.container_id, &by_id, || {
			// Agent container names are `podkit-{service}-{instance_id}`.
			format!("podkit-app-{}-{}", deployment.application_id, deployment.id)
		}) else {
			continue;
		};
		// One replica of several going down is not the deployment crashing: the others
		// still serve, and the agent keeps restarting it. The replica list shows it.
		if sibling_alive(&containers, deployment) {
			tracing::warn!(deployment = %deployment.id, "{message}, other replicas are still up");
			continue;
		}
		tracing::warn!(deployment = %deployment.id, "{message}");
		let done = sqlx::query!(
			"UPDATE deployments SET status = 'crashed', error_message = $2, finished_at = NOW() WHERE id = $1 AND status = 'running'",
			deployment.id as DeploymentId,
			message
		)
		.execute(&state.db)
		.await?;
		if done.rows_affected() > 0 {
			let target =
				crate::notifications::hooks::application(&state.db, deployment.application_id.0)
					.await;
			crate::notifications::hooks::crashed(state, target, &message).await;
		}
	}

	for database in &databases {
		// The instance id (a job id) is not stored, so a vanished container is named by its service.
		let Some(message) = crash_message(&database.container_id, &by_id, || {
			format!("podkit-db-{}", database.id)
		}) else {
			continue;
		};
		tracing::warn!(database = %database.id, "{message}");
		let done = sqlx::query!(
			"UPDATE databases SET status = 'failed', status_message = $2, updated_at = NOW() WHERE id = $1 AND status = 'running'",
			database.id as DatabaseId,
			message
		)
		.execute(&state.db)
		.await?;
		if done.rows_affected() > 0 {
			let target = crate::notifications::hooks::database(&state.db, database.id.0).await;
			crate::notifications::hooks::crashed(state, target, &message).await;
		}
	}

	mark_crashed_buckets(state, &buckets, &by_id).await?;
	Ok(())
}

/// Marks `failed` the storage buckets whose running container is gone or dead.
async fn mark_crashed_buckets(
	state: &AppState,
	buckets: &[(i64, String)],
	by_id: &HashMap<&str, &ContainerInfo>,
) -> Result<(), ServerError> {
	for (id, container_id) in buckets {
		let Some(message) = crash_message(container_id, by_id, || format!("podkit-bucket-{id}"))
		else {
			continue;
		};
		tracing::warn!(bucket = id, "{message}");
		sqlx::query(
			"UPDATE buckets SET status = 'failed', status_message = $2
			WHERE id = $1 AND status = 'running'",
		)
		.bind(id)
		.bind(&message)
		.execute(&state.db)
		.await?;
	}
	Ok(())
}

/// Whether another replica of the deployment is running: then its first container being
/// gone is a replica's problem, not the deployment's.
fn sibling_alive(containers: &[ContainerInfo], deployment: &RunningDeployment) -> bool {
	containers.iter().any(|c| {
		c.id != deployment.container_id
			&& c.state == ContainerState::Running
			&& crate::replicas::status::number_of(
				&c.name,
				deployment.application_id.0,
				deployment.id.0,
			)
			.is_some()
	})
}

/// A running row is crashed when its container is gone, or exited/dead with
/// the agent's supervisor having stopped restarting it. `missing_name` names
/// the container when it no longer exists.
fn crash_message(
	container_id: &str,
	containers: &HashMap<&str, &ContainerInfo>,
	missing_name: impl FnOnce() -> String,
) -> Option<String> {
	let Some(container) = containers.get(container_id) else {
		return Some(format!("container {} no longer exists", missing_name()));
	};
	let state = match container.state {
		ContainerState::Exited => "exited",
		ContainerState::Dead => "dead",
		_ => return None,
	};
	if container.sleeping || !container.gave_up {
		return None;
	}
	let exit_code = container
		.exit_code
		.map_or_else(|| "unknown".to_string(), |code| code.to_string());
	Some(format!(
		"container {} is {state} (exit code {exit_code})",
		container.name
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn container(state: ContainerState, exit_code: Option<i64>, gave_up: bool) -> ContainerInfo {
		ContainerInfo {
			id: "abc".to_string(),
			name: "podkit-app-3-7".to_string(),
			state,
			exit_code,
			gave_up,
			sleeping: false,
		}
	}

	fn message(containers: &[ContainerInfo]) -> Option<String> {
		let by_id = containers.iter().map(|c| (c.id.as_str(), c)).collect();
		crash_message("abc", &by_id, || "podkit-app-3-7".to_string())
	}

	#[test]
	fn missing_container_is_crashed() {
		assert_eq!(
			message(&[]).as_deref(),
			Some("container podkit-app-3-7 no longer exists")
		);
	}

	#[test]
	fn exited_container_is_crashed_only_once_the_supervisor_gave_up() {
		assert_eq!(
			message(&[container(ContainerState::Exited, Some(137), true)]).as_deref(),
			Some("container podkit-app-3-7 is exited (exit code 137)")
		);
		assert_eq!(
			message(&[container(ContainerState::Dead, None, true)]).as_deref(),
			Some("container podkit-app-3-7 is dead (exit code unknown)")
		);
		assert_eq!(
			message(&[container(ContainerState::Exited, Some(1), false)]),
			None
		);
	}

	#[test]
	fn running_container_is_fine() {
		assert_eq!(
			message(&[container(ContainerState::Running, None, false)]),
			None
		);
	}

	#[test]
	fn replicas_one_gone_replica_is_not_a_crashed_deployment() {
		let deployment = RunningDeployment {
			id: DeploymentId(7),
			application_id: ApplicationId(3),
			container_id: "a".to_owned(),
		};
		let info = |name: &str, id: &str, state| ContainerInfo {
			id: id.to_owned(),
			name: name.to_owned(),
			state,
			exit_code: None,
			gave_up: false,
			sleeping: false,
		};
		let others = [
			info("podkit-app-3-7-r2", "b", ContainerState::Running),
			info("podkit-app-3-6", "z", ContainerState::Running),
		];
		assert!(sibling_alive(&others, &deployment));
		// Nothing of this deployment is running (an older deployment's container does not
		// count): that is a crash.
		let dead = [
			info("podkit-app-3-7-r2", "b", ContainerState::Exited),
			info("podkit-app-3-6", "z", ContainerState::Running),
		];
		assert!(!sibling_alive(&dead, &deployment));
		assert!(!sibling_alive(&[], &deployment));
	}
}
