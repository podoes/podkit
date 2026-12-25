//! Keeps each agent's request log settings in step: which applications of its server log, for
//! how long, and what they keep. [`tick`] runs on the metrics sampler's turn, so a changed
//! setting, a removed or moved application and a restarted control plane all end up the same.
//! The agent answers with what each application's lines take, which counts as disk.

use proto::requests::{RequestLogApp, RequestLogConfig};

use super::DEFAULT_MAX_MB;
use super::service::parse_client_ip;
use crate::agents::AgentClient;
use crate::error::AppResult;
use crate::ids::{ServerId, TeamId};
use crate::log_search::sync::{routes_by_team, tenants};
use crate::servers::{self, Server};
use crate::state::AppState;

#[derive(sqlx::FromRow)]
struct Row {
	application_id: i64,
	enabled: bool,
	retention_hours: i32,
	keep_query: bool,
	client_ip: String,
	team_id: i64,
	max_mb: i32,
	exports: bool,
}

fn bytes(mb: i32) -> u64 {
	u64::try_from(mb).unwrap_or(0) << 20
}

/// What the agent behind the server rows `host` is told: every application with a request log
/// on any of them. Several rows are one agent (every team has its own `local` one), and it
/// deletes what it is not told about.
///
/// Each team's lines have that team's cap. The cap for all is the largest, for an agent that
/// knows only that one. `may_forward` is whether the agent can keep one team's lines out of
/// another's backend: it keeps log settings per team, or one team alone uses the host.
async fn config_for(
	s: &AppState,
	host: &[ServerId],
	teams: &[TeamId],
	may_forward: bool,
) -> AppResult<RequestLogConfig> {
	let max_mb: Option<i32> = sqlx::query_scalar(
		"SELECT MAX(COALESCE(l.request_max_mb, $2)) FROM UNNEST($1::BIGINT[]) AS t(id)
		LEFT JOIN log_settings l ON l.team_id = t.id",
	)
	.bind(teams)
	.bind(DEFAULT_MAX_MB)
	.fetch_one(&s.db)
	.await?;
	let rows = sqlx::query_as::<_, Row>(
		"SELECT r.application_id, r.enabled, r.retention_hours, r.keep_query, r.client_ip,
			p.team_id, COALESCE(l.request_max_mb, $2) AS max_mb, l.export_kind IS NOT NULL AS exports
		FROM request_logs r
		JOIN applications a ON a.id = r.application_id
		JOIN projects p ON p.id = a.project_id
		LEFT JOIN log_settings l ON l.team_id = p.team_id
		WHERE a.server_id = ANY($1)
		ORDER BY r.application_id",
	)
	.bind(host)
	.bind(DEFAULT_MAX_MB)
	.fetch_all(&s.db)
	.await?;
	Ok(RequestLogConfig {
		max_bytes: bytes(max_mb.unwrap_or(DEFAULT_MAX_MB)),
		apps: rows
			.into_iter()
			.map(|r| RequestLogApp {
				application_id: r.application_id,
				enabled: r.enabled,
				retention_hours: u32::try_from(r.retention_hours).unwrap_or(1),
				keep_query: r.keep_query,
				client_ip: parse_client_ip(&r.client_ip).unwrap_or_default(),
				forward: r.exports && may_forward,
				team: r.team_id,
				team_max_bytes: bytes(r.max_mb),
			})
			.collect(),
	})
}

async fn give(s: &AppState, server: &Server, agent: &AgentClient) -> AppResult<()> {
	let host = servers::host_ids(&s.db, server.id).await?;
	let teams: Vec<TeamId> = tenants(&s.db, &host)
		.await?
		.into_iter()
		.map(|t| t.team)
		.collect();
	let may_forward = teams.len() < 2 || routes_by_team(agent).await == Some(true);
	let status = agent
		.request_log_config(&config_for(s, &host, &teams, may_forward).await?)
		.await?;
	let (ids, sizes): (Vec<i64>, Vec<i64>) = status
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
	.bind(sizes)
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
