//! `POST .../applications/{application_id}/uploads`: the body is the `tar.gz`.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};

use super::service;
use crate::auth::AuthUser;
use crate::deployments::DeploymentResponse;
use crate::error::AppResult;
use crate::ids::{ApplicationId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/", post(api!(create => .status(202))))
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	headers: HeaderMap,
	body: Body,
) -> AppResult<(StatusCode, Json<DeploymentResponse>)> {
	let declared = headers
		.get(header::CONTENT_LENGTH)
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.parse().ok());
	let d = service::upload(&s, user.id, team, project, app, (body, declared)).await?;
	Ok((StatusCode::ACCEPTED, Json(DeploymentResponse::from(&d))))
}
