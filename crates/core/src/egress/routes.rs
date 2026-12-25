//! `/api/v1/instance/egress`: the outbound policy for limited teams and what each server says
//! about it. Administrator only, and only with a signed-in session: an API token never reads or
//! changes it, whatever its scopes.

use axum::extract::{Path, State};
use axum::routing::{get, put};
use axum::{Json, Router};
use proto::{EgressState, EgressStatus};
use serde::{Deserialize, Serialize};

use super::{Change, Settings, sync::STALE_AFTER_S};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;
use crate::openapi::api;
use crate::quotas::service::is_instance_admin;
use crate::state::AppState;

/// Mounted at `/api/v1/instance/egress`.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(overview)).put(api!(change)))
		.route("/teams/{team_id}", put(api!(exempt)))
}

/// One server: whether it enforces the policy, and why not.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ServerView {
	pub id: i64,
	pub name: String,
	/// `enforced`, `not_enforced`, `idle` (no limited team uses the server, so there is nothing to enforce) or
	/// `unknown` (the agent is old, unreachable, or has not said).
	pub state: &'static str,
	/// Why it is not enforced.
	pub reason: Option<String>,
	/// `rootless nft`, `nft` or `none`.
	pub backend: Option<String>,
	/// The limited containers that run on it.
	pub containers: Vec<String>,
	/// Whether builds of limited teams run limited. They do not yet.
	pub builds: bool,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct TeamView {
	id: i64,
	name: String,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "EgressOverview"))]
struct Overview {
	#[serde(flatten)]
	settings: Settings,
	servers: Vec<ServerView>,
	exempt_teams: Vec<TeamView>,
}

async fn admin(s: &AppState, user: &AuthUser) -> AppResult<()> {
	if user.grant.is_none() && is_instance_admin(&s.db, user.id).await? {
		Ok(())
	} else {
		Err(ServerError::Forbidden)
	}
}

type Row = (
	i64,
	String,
	Option<sqlx::types::Json<EgressStatus>>,
	Option<bool>,
);

/// The servers with what each said about egress, oldest news marked unknown.
pub async fn servers(db: &sqlx::PgPool) -> Result<Vec<ServerView>, sqlx::Error> {
	let rows: Vec<Row> = sqlx::query_as(
		"SELECT s.id, s.name, e.status, e.seen_at > NOW() - make_interval(secs => $1)
			FROM servers s LEFT JOIN server_egress e ON e.server_id = s.id
			ORDER BY s.name, s.id",
	)
	.bind(STALE_AFTER_S as f64)
	.fetch_all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|(id, name, status, fresh)| match (status, fresh) {
			(Some(sqlx::types::Json(status)), Some(true)) => ServerView {
				id,
				name,
				state: match status.state {
					EgressState::Enforced => "enforced",
					EgressState::NotEnforced => "not_enforced",
					EgressState::Idle => "idle",
					EgressState::Unknown => "unknown",
				},
				reason: status.reason,
				backend: Some(status.backend),
				containers: status.containers,
				builds: status.builds,
			},
			_ => ServerView {
				id,
				name,
				state: "unknown",
				reason: Some("the agent has not reported, or is too old to".to_owned()),
				backend: None,
				containers: Vec::new(),
				builds: false,
			},
		})
		.collect())
}

async fn view(s: &AppState, settings: Settings) -> AppResult<Json<Overview>> {
	Ok(Json(Overview {
		settings,
		servers: servers(&s.db).await?,
		exempt_teams: super::exempt_teams(&s.db)
			.await?
			.into_iter()
			.map(|(id, name)| TeamView { id, name })
			.collect(),
	}))
}

/// The policy, every server's state and the exempt teams.
async fn overview(State(s): State<AppState>, user: AuthUser) -> AppResult<Json<Overview>> {
	admin(&s, &user).await?;
	let settings = super::load(&s.db).await?;
	view(&s, settings).await
}

/// Changes the policy. Servers take it within a status sweep (30 s) and say so in `servers`.
async fn change(
	State(s): State<AppState>,
	user: AuthUser,
	Json(body): Json<Change>,
) -> AppResult<Json<Overview>> {
	admin(&s, &user).await?;
	let saved = super::save(&s, user.id, body).await?;
	view(&s, saved).await
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct ExemptBody {
	exempt: bool,
}

/// Exempts a team, or ends the exemption.
async fn exempt(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<ExemptBody>,
) -> AppResult<Json<Overview>> {
	admin(&s, &user).await?;
	super::set_exempt(&s, user.id, team, body.exempt).await?;
	let settings = super::load(&s.db).await?;
	view(&s, settings).await
}
