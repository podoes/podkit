use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;

use super::EdgeView;
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{ApplicationId, ProjectId, ServerId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/", get(api!(show)).put(api!(set)))
}

async fn show(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> AppResult<Json<EdgeView>> {
	Ok(Json(super::get(&s.db, user.id, team, project, app).await?))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct EdgeRequest {
	/// The server whose proxy answers the application's custom domains; `null` for its own.
	server_id: Option<ServerId>,
}

async fn set(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Json(body): Json<EdgeRequest>,
) -> AppResult<Json<EdgeView>> {
	Ok(Json(
		super::set(&s, user.id, team, project, app, body.server_id).await?,
	))
}
