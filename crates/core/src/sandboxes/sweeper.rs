//! Writes down what the containers did on their own and removes what is left of them.
//!
//! The lifetime does not depend on this: the container monitor on the server enforces it. The
//! idle timeout does: while this process or the server's agent cannot be reached, an idle
//! sandbox runs on until its lifetime ends.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;

use super::service::{DELETE_LIMIT, delete_on_agent, end, remove_container};
use super::{Status, container_name};
use crate::agents::AgentClient;
use crate::ids::{SandboxId, ServerId, TeamId};
use crate::servers::Server;
use crate::state::AppState;

const EVERY: Duration = Duration::from_secs(10);
/// Every this many rounds, containers without a record are looked for.
const ORPHANS_EVERY: u32 = 30;
/// Servers and containers looked at at once.
const AT_ONCE: usize = 8;
const STATE_LIMIT: Duration = Duration::from_secs(10);

pub async fn run(state: AppState, shutdown: CancellationToken) {
	let mut interval = tokio::time::interval(EVERY);
	interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	let mut round = 0_u32;
	loop {
		tokio::select! {
			() = shutdown.cancelled() => return,
			_ = interval.tick() => {}
		}
		if let Err(e) = sweep(&state).await {
			tracing::warn!("sandbox sweep failed: {e}");
		}
		if round.is_multiple_of(ORPHANS_EVERY)
			&& let Err(e) = orphans(&state).await
		{
			tracing::warn!("looking for left over sandboxes failed: {e}");
		}
		round = round.wrapping_add(1);
	}
}

async fn client(s: &AppState, id: ServerId) -> Option<AgentClient> {
	let server = crate::servers::find(&s.db, id).await.ok()??;
	s.agents.client(s, &server).await.ok()
}

/// One round: expire, then ask after the running, then remove.
///
/// # Errors
/// The database fails.
pub async fn sweep(s: &AppState) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE sandboxes SET status = 'expired', ended_at = NOW()
		WHERE status = 'running' AND expires_at <= NOW()",
	)
	.execute(&s.db)
	.await?;
	// An open terminal keeps its sandbox from idling.
	sqlx::query(
		"UPDATE sandboxes s SET status = 'expired', ended_at = NOW(),
			status_message = 'Stopped after its idle timeout.'
		WHERE status = 'running' AND last_activity_at + make_interval(secs => idle_s) <= NOW()
			AND NOT EXISTS (SELECT 1 FROM terminal_sessions t
				WHERE t.target_kind = 'sandbox' AND t.target_id = s.id AND t.ended_at IS NULL)",
	)
	.execute(&s.db)
	.await?;
	// The control plane stopped in the middle of a create.
	sqlx::query(
		"UPDATE sandboxes SET status = 'failed', ended_at = NOW(),
			status_message = 'podkit stopped while it was starting.'
		WHERE status = 'creating' AND created_at < NOW() - INTERVAL '15 minutes'",
	)
	.execute(&s.db)
	.await?;

	let running: Vec<(SandboxId, ServerId)> = sqlx::query_as(
		"SELECT id, server_id FROM sandboxes
		WHERE status = 'running' AND created_at < NOW() - INTERVAL '30 seconds'",
	)
	.fetch_all(&s.db)
	.await?;
	futures_util::stream::iter(running)
		.for_each_concurrent(AT_ONCE, |(id, server)| async move {
			if stopped(s, id, server).await
				&& let Err(e) = end(s, id, Status::Failed, Some("Its container stopped.")).await
			{
				tracing::warn!(sandbox = %id, "noting a stopped sandbox: {e}");
			}
		})
		.await;

	let ended: Vec<(SandboxId, ServerId)> = sqlx::query_as(
		"SELECT id, server_id FROM sandboxes
		WHERE NOT removed AND status IN ('expired', 'killed', 'failed')",
	)
	.fetch_all(&s.db)
	.await?;
	let mut by_server: BTreeMap<i64, Vec<SandboxId>> = BTreeMap::new();
	for (id, server) in ended {
		by_server.entry(server.0).or_default().push(id);
	}
	futures_util::stream::iter(by_server)
		.for_each_concurrent(AT_ONCE, |(server, ids)| async move {
			let Some(client) = client(s, ServerId(server)).await else {
				return;
			};
			for id in ids {
				// A server that does not answer is left for the next round.
				if !remove_container(s, &client, id).await {
					break;
				}
			}
		})
		.await;
	Ok(())
}

/// Whether the server says the sandbox's container runs no more. No answer is no news.
async fn stopped(s: &AppState, id: SandboxId, server: ServerId) -> bool {
	let Some(client) = client(s, server).await else {
		return false;
	};
	let answer = client
		.sandbox(
			Method::GET,
			&format!("/v1/sandboxes/{}", container_name(id)),
			None,
			STATE_LIMIT,
		)
		.await;
	answer
		.ok()
		.and_then(|b| serde_json::from_slice::<proto::sandbox::SandboxState>(&b).ok())
		.is_some_and(|state| !state.running)
}

/// Removes sandbox containers no live record accounts for: a deleted team's on a server that did
/// not answer then, or one that appeared after its record ended. Every team's local server is one
/// agent, asked once.
///
/// # Errors
/// The database fails.
pub async fn orphans(s: &AppState) -> Result<(), sqlx::Error> {
	let servers: Vec<i64> = sqlx::query_scalar(
		"(SELECT id FROM servers WHERE is_local ORDER BY id LIMIT 1)
		UNION
		SELECT id FROM servers WHERE NOT is_local AND agent_socket_path IS NOT NULL",
	)
	.fetch_all(&s.db)
	.await?;
	futures_util::stream::iter(servers)
		.for_each_concurrent(AT_ONCE, |server| async move {
			let Some(client) = client(s, ServerId(server)).await else {
				return;
			};
			let containers: Vec<proto::ContainerInfo> = match client
				.json(
					Method::GET,
					&format!("/v1/containers?prefix={}", proto::sandbox::SANDBOX_PREFIX),
					None::<&()>,
				)
				.await
			{
				Ok(containers) => containers,
				Err(_) => return,
			};
			for container in containers {
				let Some(id) = container
					.name
					.strip_prefix(proto::sandbox::SANDBOX_PREFIX)
					.and_then(|id| id.parse::<i64>().ok())
				else {
					continue;
				};
				// Asked after the listing: a record is made before its container. An ended
				// record's container may still appear, when the agent finished a create late.
				let live: Result<bool, _> = sqlx::query_scalar(
					"SELECT EXISTS (SELECT 1 FROM sandboxes
					WHERE id = $1 AND status IN ('creating', 'running'))",
				)
				.bind(id)
				.fetch_one(&s.db)
				.await;
				if matches!(live, Ok(false))
					&& let Err(e) = delete_on_agent(&client, &container.name).await
				{
					tracing::debug!(container = container.name, "removing it failed: {e}");
				}
			}
		})
		.await;
	Ok(())
}

/// A deleted team's sandboxes, on the servers as they were.
#[derive(Debug, Default)]
pub struct Left(Vec<(Server, SandboxId)>);

/// What a delete of `team` leaves on servers, read before its rows go.
///
/// # Errors
/// The database fails.
pub async fn of_team(tx: &mut sqlx::PgConnection, team: TeamId) -> Result<Left, sqlx::Error> {
	let rows: Vec<(SandboxId, ServerId)> =
		sqlx::query_as("SELECT id, server_id FROM sandboxes WHERE team_id = $1 AND NOT removed")
			.bind(team)
			.fetch_all(&mut *tx)
			.await?;
	let mut left = Vec::with_capacity(rows.len());
	for (id, server) in rows {
		if let Some(server) = crate::servers::find(&mut *tx, server).await? {
			left.push((server, id));
		}
	}
	Ok(Left(left))
}

/// Removes them in the background. One that fails is found later by [`orphans`], and ends with
/// its lifetime whatever happens.
pub fn kick(s: &AppState, left: Left) {
	if left.0.is_empty() {
		return;
	}
	let s = s.clone();
	tokio::spawn(async move {
		for (server, id) in left.0 {
			let removed = async {
				let client = s.agents.client(&s, &server).await?;
				tokio::time::timeout(DELETE_LIMIT, delete_on_agent(&client, &container_name(id)))
					.await
					.map_err(|_| crate::error::ServerError::AgentUnavailable)?
			}
			.await;
			if let Err(e) = removed {
				tracing::warn!(sandbox = %id, "removing a deleted team's sandbox: {e}");
			}
		}
	});
}
