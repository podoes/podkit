//! `/teams/{team_id}/projects/{project_id}/external-resources`.

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;

use super::service::{self, Change, Detail, NewExternal, Summary};
use crate::auth::AuthUser;
use crate::environments::EnvironmentFilter;
use crate::error::AppResult;
use crate::ids::{ExternalResourceId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route(
			"/{external_id}",
			get(api!(one)).patch(api!(update)).delete(api!(remove)),
		)
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DeleteExternalResponse {
	pub id: ExternalResourceId,
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(body): Json<NewExternal>,
) -> AppResult<Json<Summary>> {
	Ok(Json(
		service::create(&s, user.id, team, project, body).await?,
	))
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Query(filter): Query<EnvironmentFilter>,
) -> AppResult<Json<Vec<Summary>>> {
	Ok(Json(
		service::list_in_project(&s, user.id, team, project, filter.environment_id).await?,
	))
}

async fn one(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, ExternalResourceId)>,
) -> AppResult<Json<Detail>> {
	Ok(Json(service::get(&s, user.id, team, project, id).await?))
}

async fn update(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, ExternalResourceId)>,
	Json(body): Json<Change>,
) -> AppResult<Json<Detail>> {
	Ok(Json(
		service::update(&s, user.id, team, project, id, body).await?,
	))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, ExternalResourceId)>,
) -> AppResult<Json<DeleteExternalResponse>> {
	let id = service::remove(&s, user.id, team, project, id).await?;
	Ok(Json(DeleteExternalResponse { id }))
}
