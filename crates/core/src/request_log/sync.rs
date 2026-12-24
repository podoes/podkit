//! Keeps each agent's request log settings in step: which applications of its server log, for
//! how long, and what they keep. [`tick`] runs on the metrics sampler's turn, so a changed
//! setting, a removed or moved application and a restarted control plane all end up the same.
//! The agent answers with what each application's lines take, which counts as disk.

use proto::requests::{RequestLogApp, RequestLogConfig};

use super::DEFAULT_MAX_MB;
use super::service::parse_client_ip;
use crate::agents::AgentClient;
use crate::error::AppResult;
use crate::ids::ServerId;
use crate::servers::{self, Server};
use crate::state::AppState;

#[derive(sqlx::FromRow)]
struct Row {
	application_id: i64,
	enabled: bool,
	retention_hours: i32,
	keep_query: bool,
	client_ip: String,
	forward: bool,
}

/// What the agent behind the server rows `host` is told: every application with a request log
/// on any of them. Several rows are one agent (every team has its own `local` one), and it
/// deletes what it is not told about.
///
/// The cap is the largest among the rows' teams. The agent holds one forwarding target, the
/// last one any of these teams pushed, so lines are forwarded only for the one team that is
/// alone in having forwarding set up.
async fn config_for(s: &AppState, host: &[ServerId]) -> AppResult<RequestLogConfig> {
	let max_mb: Option<i32> = sqlx::query_scalar(
		"SELECT MAX(COALESCE(l.request_max_mb, $2)) FROM servers s
		LEFT JOIN log_settings l ON l.team_id = s.team_id
		WHERE s.id = ANY($1)",
	)
	.bind(host)
	.bind(DEFAULT_MAX_MB)
	.fetch_one(&s.db)
	.await?;
	let rows = sqlx::query_as::<_, Row>(
		"WITH forwarding AS (
			SELECT l.team_id FROM servers s JOIN log_settings l ON l.team_id = s.team_id
			WHERE s.id = ANY($1) AND l.export_kind IS NOT NULL
		)
		SELECT r.application_id, r.enabled, r.retention_hours, r.keep_query, r.client_ip,
			EXISTS (SELECT 1 FROM forwarding f WHERE f.team_id = p.team_id)
				AND NOT EXISTS (SELECT 1 FROM forwarding f WHERE f.team_id <> p.team_id) AS forward
		FROM request_logs r
		JOIN applications a ON a.id = r.application_id
		JOIN projects p ON p.id = a.project_id
		WHERE a.server_id = ANY($1)
		ORDER BY r.application_id",
	)
	.bind(host)
	.fetch_all(&s.db)
	.await?;
	Ok(RequestLogConfig {
		max_bytes: u64::try_from(max_mb.unwrap_or(DEFAULT_MAX_MB)).unwrap_or(0) << 20,
		apps: rows
			.into_iter()
			.map(|r| RequestLogApp {
				application_id: r.application_id,
				enabled: r.enabled,
				retention_hours: u32::try_from(r.retention_hours).unwrap_or(1),
				keep_query: r.keep_query,
				client_ip: parse_client_ip(&r.client_ip).unwrap_or_default(),
				forward: r.forward,
			})
			.collect(),
	})
}

async fn give(s: &AppState, server: &Server, agent: &AgentClient) -> AppResult<()> {
	let host = servers::host_ids(&s.db, server.id).await?;
	let status = agent
		.request_log_config(&config_for(s, &host).await?)
		.await?;
	let (ids, bytes): (Vec<i64>, Vec<i64>) = status
		.bytes
		.into_iter()
		.map(|(id, b)| (id, i64::try_from(b).unwrap_or(i64::MAX)))
		.unzip();
	sqlx::query(
		"UPDATE request_logs r SET bytes = COALESCE(
			(SELECT x.bytes FROM UNNEST($2::BIGINT[], $3::BIGINT[]) AS x(id, bytes)
				WHERE x.id = r.application_id), 0)
		FROM applications a WHERE a.id = r.application_id AND a.server_id = ANY($1)",
	)
	.bind(&host)
	.bind(ids)
	.bind(bytes)
	.execute(&s.db)
	.await?;
	Ok(())
}

/// The sampler's turn for one server.
pub async fn tick(s: &AppState, server: &Server, agent: &AgentClient) {
	if let Err(e) = give(s, server, agent).await {
		// An agent from before the request log has no such route.
		tracing::debug!(server = %server.id, error = %e, "the agent did not take the request log settings");
	}
}

/// Hands one server its settings now. Never fails the caller: a server that does not answer
/// gets them on a later tick.
pub async fn push_server(s: &AppState, server: &Server) {
	match s.agents.client(s, server).await {
		Ok(agent) => tick(s, server, &agent).await,
		Err(e) => {
			tracing::debug!(server = %server.id, error = %e, "request log settings not pushed");
		}
	}
}
