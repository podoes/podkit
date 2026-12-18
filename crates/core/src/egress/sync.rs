//! What each agent says about the outbound limits, kept per server, and the rules it is told when
//! it holds stale ones. Runs in the 30 s status sweep ([`crate::servers::sync`]), so a change of
//! the policy reaches every server within a sweep.

use proto::EgressStatus;
use sqlx::PgPool;

use crate::agents::AgentClient;
use crate::ids::ServerId;
use crate::servers::Server;
use crate::state::AppState;

/// A status older than this reads as unknown.
pub const STALE_AFTER_S: i64 = 300;
/// A row that did not change is rewritten this often, so its age stays true.
const REFRESH_S: i64 = 90;

/// Stores what `health` says about egress (nothing, for an older agent) and brings the agent's
/// rules to the policy in force.
pub async fn reconcile(
	state: &AppState,
	server: &Server,
	client: &AgentClient,
	health: &proto::Health,
) {
	let Some(status) = &health.egress else {
		forget(&state.db, server.id).await;
		return;
	};
	if let Err(e) = record(&state.db, server.id, status).await {
		if crate::db::is_vanished_parent(&e) {
			tracing::debug!(server = %server.id, "status sync: the server was deleted while its egress status was stored");
			return;
		}
		tracing::warn!(server = %server.id, error = %e, "status sync could not store the egress status");
	}
	let settings = match super::load(&state.db).await {
		Ok(s) => s,
		Err(e) => {
			tracing::warn!(error = %e, "status sync could not read the egress policy");
			return;
		}
	};
	let wanted = settings.enabled.then(|| proto::Egress {
		required: settings.enforcement == super::Enforcement::Required,
		rules: settings.rules.normalized().unwrap_or_default(),
	});
	if status.containers.is_empty() && status.rules.is_none() {
		return;
	}
	let result = match &wanted {
		Some(w) if status.rules.as_ref() != Some(&w.rules) || status.required != w.required => {
			client.put_egress(w).await
		}
		None if status.rules.is_some() => client.clear_egress().await,
		_ => return,
	};
	if let Err(e) = result {
		tracing::warn!(server = %server.id, error = %e, "the agent did not take the egress rules");
	}
}

async fn record(db: &PgPool, server: ServerId, status: &EgressStatus) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO server_egress (server_id, status) VALUES ($1, $2)
		ON CONFLICT (server_id) DO UPDATE SET status = EXCLUDED.status, seen_at = NOW()
		WHERE server_egress.status IS DISTINCT FROM EXCLUDED.status
			OR server_egress.seen_at < NOW() - make_interval(secs => $3)",
	)
	.bind(server.0)
	.bind(sqlx::types::Json(status))
	.bind(REFRESH_S as f64)
	.execute(db)
	.await?;
	Ok(())
}

async fn forget(db: &PgPool, server: ServerId) {
	if let Err(e) = sqlx::query("DELETE FROM server_egress WHERE server_id = $1")
		.bind(server.0)
		.execute(db)
		.await
	{
		tracing::warn!(server = %server, error = %e, "status sync could not clear the egress status");
	}
}
