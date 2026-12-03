use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;

use super::{Mode, View};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{ApplicationId, ProjectId, TeamId};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/", get(show).put(set))
}

async fn show(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> AppResult<Json<View>> {
	Ok(Json(super::get(&s, user.id, team, project, app).await?))
}

#[derive(Deserialize)]
struct Request {
	mode: Mode,
}

async fn set(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Json(body): Json<Request>,
) -> AppResult<Json<View>> {
	Ok(Json(
		super::set(&s, user.id, team, project, app, body.mode).await?,
	))
}
