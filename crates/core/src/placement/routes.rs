use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;

use super::grants::{self, Grant, Lent, Revoked};
use super::pool::{self, PoolServer};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{EnvironmentId, ProjectId, ServerId, TeamId};
use crate::state::AppState;

/// Mounted in the environments router: `/{environment_id}/servers`.
pub fn pool_router() -> Router<AppState> {
	Router::new().route("/{environment_id}/servers", get(show_pool).put(set_pool))
}

/// Mounted in the servers router.
pub fn grants_router() -> Router<AppState> {
	Router::new()
		.route("/lent", get(lent))
		.route("/{server_id}/grants", get(list_grants).post(grant))
		.route("/{server_id}/grants/{team_id}", delete(revoke))
}

async fn show_pool(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, environment)): Path<(TeamId, ProjectId, EnvironmentId)>,
) -> AppResult<Json<Vec<PoolServer>>> {
	Ok(Json(
		pool::list(&s.db, user.id, team, project, environment).await?,
	))
}

#[derive(Deserialize)]
struct PoolRequest {
	server_ids: Vec<ServerId>,
}

async fn set_pool(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, environment)): Path<(TeamId, ProjectId, EnvironmentId)>,
	Json(body): Json<PoolRequest>,
) -> AppResult<Json<Vec<PoolServer>>> {
	Ok(Json(
		pool::set(&s, user.id, team, project, environment, &body.server_ids).await?,
	))
}

async fn lent(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<Lent>>> {
	Ok(Json(grants::lent_to(&s.db, user.id, team).await?))
}

async fn list_grants(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
) -> AppResult<Json<Vec<Grant>>> {
	Ok(Json(grants::list(&s.db, user.id, team, server).await?))
}

#[derive(Deserialize)]
struct GrantRequest {
	/// The slug of the team to lend the server to.
	team_slug: String,
}

async fn grant(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
	Json(body): Json<GrantRequest>,
) -> AppResult<(StatusCode, Json<Vec<Grant>>)> {
	let all = grants::grant(&s, user.id, team, server, &body.team_slug).await?;
	Ok((StatusCode::CREATED, Json(all)))
}

async fn revoke(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server, grantee)): Path<(TeamId, ServerId, TeamId)>,
) -> AppResult<Json<Option<Revoked>>> {
	Ok(Json(
		grants::revoke(&s, user.id, team, server, grantee).await?,
	))
}
