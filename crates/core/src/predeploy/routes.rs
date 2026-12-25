use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};

use super::{Settings, Update};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{ApplicationId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/", get(api!(show)).put(api!(set)))
}

async fn show(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> AppResult<Json<Settings>> {
	Ok(Json(super::get(&s, user.id, team, project, app).await?))
}

async fn set(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Json(body): Json<Update>,
) -> AppResult<Json<Settings>> {
	Ok(Json(
		super::set(&s, user.id, team, project, app, body).await?,
	))
}
