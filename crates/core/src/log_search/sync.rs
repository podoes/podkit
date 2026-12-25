//! Keeps the agents' log settings in step with the teams' and watches forwarding.
//!
//! One agent serves every server row of its host (every team has its own `local` one, two teams
//! may add the same remote server, and a server can be lent), and it holds one configuration. So
//! what it is told is always the whole host's: every team that uses it, with its retention, size
//! cap, forwarding and the services that are its own.
//!
//! [`tick`] runs on the metrics sampler's turn for every active server: it hands the agent that
//! configuration when it differs from what it was last given (so a changed setting, a new server
//! and a restarted control plane all end up the same), and tells a team once when the agent
//! starts dropping its forwarded lines. Nothing here runs a loop of its own.

use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, OnceLock, PoisonError};

use proto::{LogConfig, LogExport, LogTeam};
use sqlx::PgPool;

use super::{ExportKind, service};
use crate::agents::AgentClient;
use crate::error::AppResult;
use crate::ids::{ServerId, TeamId};
use crate::notifications::{self, Event, EventKind};
use crate::servers::{self, Server, ServerStatus};
use crate::state::AppState;

/// What the control plane remembers about each agent between ticks. `given` is written on every
/// server row of the host: rows come and go, and an entry one of them kept would otherwise still
/// say the agent holds what another has since replaced. The rest is kept under the host's first
/// row.
#[derive(Default)]
struct Memory {
	/// A hash of the last settings the agent accepted, and of what kind of agent it was.
	given: HashMap<ServerId, u64>,
	/// The agent's count of dropped lines by team at the last tick.
	dropped: HashMap<ServerId, BTreeMap<i64, u64>>,
	/// The teams whose lines an older agent is not asked to forward, because it could not keep
	/// them from another team's.
	withheld: HashMap<ServerId, Vec<Tenant>>,
}

fn memory() -> std::sync::MutexGuard<'static, Memory> {
	static MEMORY: OnceLock<Mutex<Memory>> = OnceLock::new();
	MEMORY
		.get_or_init(Mutex::default)
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
}

/// A team that uses a host: it has a server row for it, was lent one, or has something there.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Tenant {
	pub team: TeamId,
	slug: String,
	/// What the team knows the host as: its own row, or the lender's.
	server: ServerId,
	server_name: String,
}

/// Every resource whose containers' logs the agent follows, under its `podkit.service`.
const RESOURCES: &str = "(
	SELECT 'app' AS kind, id, project_id, server_id FROM applications
	UNION ALL SELECT 'db', id, project_id, server_id FROM databases
	UNION ALL SELECT 'model', id, project_id, server_id FROM models
	UNION ALL SELECT 'stack', id, project_id, server_id FROM stacks
)";

/// The teams that use the host of the server rows `host`.
pub(crate) async fn tenants(db: &PgPool, host: &[ServerId]) -> sqlx::Result<Vec<Tenant>> {
	sqlx::query_as::<_, Tenant>(sqlx::AssertSqlSafe(format!(
		"SELECT u.team_id AS team, t.slug, n.id AS server, n.name AS server_name
		FROM (
			SELECT team_id FROM servers WHERE id = ANY($1)
			UNION SELECT team_id FROM server_grants WHERE server_id = ANY($1)
			UNION SELECT p.team_id FROM {RESOURCES} r JOIN projects p ON p.id = r.project_id
				WHERE r.server_id = ANY($1)
		) u
		JOIN teams t ON t.id = u.team_id
		CROSS JOIN LATERAL (
			SELECT id, name FROM servers WHERE id = ANY($1)
			ORDER BY team_id <> u.team_id, id LIMIT 1
		) n
		ORDER BY u.team_id"
	)))
	.bind(host)
	.fetch_all(db)
	.await
}

/// Whether the agent keeps and forwards logs per team; `None` when it does not answer.
pub(crate) async fn routes_by_team(agent: &AgentClient) -> Option<bool> {
	let health = agent.health().await.ok()?;
	Some(
		health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_LOG_TEAMS),
	)
}

/// Where `team`'s lines go, with the labels every forwarded line carries. A header that cannot
/// be opened leaves this one team without forwarding, not the whole host without settings.
async fn export_of(
	s: &AppState,
	tenant: &Tenant,
	export: super::Export,
) -> AppResult<Option<LogExport>> {
	let team = tenant.team;
	let authorization = match service::sealed_authorization(&s.db, team).await? {
		Some(sealed) => match s.secrets.decrypt(&sealed) {
			Ok(value) => Some(value),
			Err(e) => {
				tracing::error!(%team, "log export header decrypt failed: {e}");
				return Ok(None);
			}
		},
		None => None,
	};
	Ok(Some(LogExport {
		kind: match export.kind {
			ExportKind::Loki => proto::LogExportKind::Loki,
			ExportKind::Otlp => proto::LogExportKind::Otlp,
		},
		url: export.url,
		authorization,
		tenant: export.tenant,
		labels: vec![
			("team".to_owned(), tenant.slug.clone()),
			("server".to_owned(), tenant.server_name.clone()),
		],
		allow_private: s.outbound.allow_private(),
	}))
}

/// What the agent of the host is told, the same whichever of its rows asks.
async fn config_for(s: &AppState, tenants: &[Tenant]) -> AppResult<LogConfig> {
	let ids: Vec<TeamId> = tenants.iter().map(|t| t.team).collect();
	let services = sqlx::query_as::<_, (TeamId, String)>(sqlx::AssertSqlSafe(format!(
		"SELECT p.team_id, r.kind || '-' || r.id FROM {RESOURCES} r
		JOIN projects p ON p.id = r.project_id
		WHERE p.team_id = ANY($1) ORDER BY r.kind, r.id"
	)))
	.bind(&ids)
	.fetch_all(&s.db)
	.await?;
	let mut teams = Vec::with_capacity(tenants.len());
	for tenant in tenants {
		let settings = service::stored(&s.db, tenant.team).await?;
		let export = match settings.export {
			Some(export) => export_of(s, tenant, export).await?,
			None => None,
		};
		teams.push(LogTeam {
			id: tenant.team.0,
			retention_days: u32::try_from(settings.retention_days)
				.unwrap_or(super::DEFAULT_RETENTION_DAYS as u32),
			max_bytes: u64::try_from(settings.max_mb).unwrap_or(0) << 20,
			export,
			services: services
				.iter()
				.filter(|(team, _)| *team == tenant.team)
				.map(|(_, service)| service.clone())
				.collect(),
		});
	}
	Ok(LogConfig {
		// The longest and the largest of the host's teams: an older agent applies them to
		// every line, a newer one to the lines nobody claims, and neither deletes a team's
		// lines sooner than that team asked.
		retention_days: teams.iter().map(|t| t.retention_days).max().unwrap_or(1),
		max_bytes: teams.iter().map(|t| t.max_bytes).max().unwrap_or(0),
		// An older agent forwards every line of the host to this one target.
		export: match teams.as_slice() {
			[only] => only.export.clone(),
			_ => None,
		},
		teams,
	})
}

fn fingerprint(config: &LogConfig, per_team: bool) -> u64 {
	let mut hasher = DefaultHasher::new();
	serde_json::to_string(config)
		.unwrap_or_default()
		.hash(&mut hasher);
	// An updated agent is told again: the one before it did not keep the per-team part.
	per_team.hash(&mut hasher);
	hasher.finish()
}

/// What [`give`] found about the host.
struct Given {
	host: ServerId,
	tenants: Vec<Tenant>,
	per_team: bool,
}

/// Gives the agent its settings if it has not got these yet. `None` when it has not got them.
async fn give(s: &AppState, server: &Server, agent: &AgentClient) -> Option<Given> {
	let per_team = routes_by_team(agent).await?;
	let read = async {
		let rows = servers::host_ids(&s.db, server.id).await?;
		let tenants = tenants(&s.db, &rows).await?;
		let config = config_for(s, &tenants).await?;
		AppResult::Ok((rows, tenants, config))
	};
	let (rows, tenants, config) = read
		.await
		.map_err(
			|e| tracing::warn!(server = %server.id, error = %e, "log settings could not be read"),
		)
		.ok()?;
	let host = rows.first().copied().unwrap_or(server.id);
	let withheld: Vec<Tenant> = if per_team || tenants.len() < 2 {
		Vec::new()
	} else {
		tenants
			.iter()
			.filter(|t| {
				config
					.teams
					.iter()
					.any(|c| c.id == t.team.0 && c.export.is_some())
			})
			.cloned()
			.collect()
	};
	{
		let mut memory = memory();
		for row in &rows {
			memory.withheld.remove(row);
		}
		memory.withheld.insert(host, withheld);
	}
	let print = fingerprint(&config, per_team);
	if memory().given.get(&host) != Some(&print) {
		if let Err(e) = agent.log_config(&config).await {
			// An agent from before the log store has no such route: nothing to be done but
			// wait for the upgrade.
			tracing::debug!(server = %server.id, error = %e, "the agent did not take the log settings");
			return None;
		}
		memory().given.extend(rows.iter().map(|row| (*row, print)));
	}
	Some(Given {
		host,
		tenants,
		per_team,
	})
}

/// Hands the agent behind `server` its host's settings now. Never fails the caller: a server
/// that does not answer gets them on a later tick.
pub async fn push_server(s: &AppState, server: &Server) {
	if (server.status == ServerStatus::Active || server.is_local)
		&& let Ok(agent) = s.agents.client(s, server).await
	{
		give(s, server, &agent).await;
	}
}

/// [`push_server`] for every server the team uses, its own and those lent to it.
pub async fn push_team(s: &AppState, team: TeamId) {
	let read = async {
		let ids: Vec<ServerId> = sqlx::query_scalar(
			"SELECT id FROM servers WHERE team_id = $1
				OR id IN (SELECT server_id FROM server_grants WHERE team_id = $1) ORDER BY id",
		)
		.bind(team)
		.fetch_all(&s.db)
		.await?;
		let mut out = Vec::with_capacity(ids.len());
		for id in ids {
			out.extend(servers::find(&s.db, id).await?);
		}
		Ok::<_, sqlx::Error>(out)
	};
	match read.await {
		Ok(servers) => {
			futures_util::future::join_all(servers.iter().map(|server| push_server(s, server)))
				.await;
		}
		Err(e) => tracing::warn!(%team, error = %e, "log settings could not be pushed"),
	}
}

/// The names of the servers that do not forward `team`'s logs because their agent is older and
/// another team uses the host, as of the last hand-over.
pub async fn withheld(db: &PgPool, team: TeamId) -> AppResult<Vec<String>> {
	let found: Vec<(ServerId, String)> = memory()
		.withheld
		.values()
		.flatten()
		.filter(|t| t.team == team)
		.map(|t| (t.server, t.server_name.clone()))
		.collect();
	if found.is_empty() {
		return Ok(Vec::new());
	}
	let ids: Vec<ServerId> = found.iter().map(|(id, _)| *id).collect();
	let existing: Vec<ServerId> = sqlx::query_scalar("SELECT id FROM servers WHERE id = ANY($1)")
		.bind(&ids)
		.fetch_all(db)
		.await?;
	let mut names: Vec<String> = found
		.into_iter()
		.filter(|(id, _)| existing.contains(id))
		.map(|(_, name)| name)
		.collect();
	names.sort();
	names.dedup();
	Ok(names)
}

/// The sampler's turn for one server: settings, then the forwarding check.
pub async fn tick(s: &AppState, server: &Server, agent: &AgentClient) {
	let Some(given) = give(s, server, agent).await else {
		return;
	};
	let Ok(status) = agent.log_status().await else {
		return;
	};
	let counts = match given.tenants.as_slice() {
		_ if given.per_team => status.dropped_by_team,
		// An older agent counts for the host, and forwards only for a team that is alone.
		[only] => BTreeMap::from([(only.team.0, status.export_dropped)]),
		_ => return,
	};
	let Some(before) = memory().dropped.insert(given.host, counts.clone()) else {
		return;
	};
	for tenant in &given.tenants {
		let team = tenant.team;
		let lost = counts.get(&team.0).map_or(0, |now| {
			now.saturating_sub(before.get(&team.0).copied().unwrap_or(0))
		});
		if lost == 0 {
			continue;
		}
		let title = format!("Log forwarding on {} is dropping lines", tenant.server_name);
		let event = Event::new(
			team,
			EventKind::LogExportFailing,
			format!("server:{}", tenant.server),
			title,
		)
		.body(format!(
			"{lost} line{} could not be sent to the log backend since the last check. They are still stored and searchable in podkit.",
			if lost == 1 { "" } else { "s" }
		))
		.link(format!("/teams/{team}/logs"));
		notifications::emit(s, event).await;
	}
}
