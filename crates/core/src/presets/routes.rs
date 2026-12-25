//! `/api/v1/teams/{team_id}/presets`: what a preset asks, and applying it.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::service::{self, Applied, NewPreset, Request};
use super::store;
use crate::auth::AuthUser;
use crate::auth::tokens::Scope;
use crate::error::{AppResult, ServerError};
use crate::ids::{PresetId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

#[cfg(feature = "openapi")]
#[derive(serde::Serialize, schemars::JsonSchema)]
struct PresetRefused {
	error: String,
	plan: crate::iac::plan::Plan,
}

#[cfg(feature = "openapi")]
#[derive(serde::Serialize, schemars::JsonSchema)]
struct PresetFailed {
	error: String,
	project_id: crate::ids::ProjectId,
	applied: crate::iac::service::Applied,
}

#[cfg(feature = "openapi")]
#[derive(serde::Serialize, schemars::JsonSchema)]
struct PresetFile {
	preset: String,
}

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(list)).post(api!(import => .status(201))))
		.route("/catalog", get(api!(catalog)))
		.route("/catalog/{id}", get(api!(catalog_preset)))
		.route("/{preset_id}", get(api!(one)).delete(api!(remove => .status(204))))
		.route(
			"/from-project/{project_id}",
			get(api!(from_project => .json::<PresetFile>())).post(api!(save_project => .status(201))),
		)
		.route("/needs", post(api!(needs)))
		.route("/plan", post(api!(opaque plan => .json::<crate::iac::plan::Plan>())))
		.route("/apply", post(api!(opaque apply => .json::<super::service::Applied>().also::<PresetRefused>(422).also::<PresetFailed>(409))))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PresetFileBody"))]
struct Preset {
	preset: String,
}

/// What the preset asks, and the team's servers, keys and registries to answer with.
async fn needs(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<Preset>,
) -> AppResult<Json<service::Asked>> {
	Ok(Json(service::asked(&s, user.id, team, &body.preset).await?))
}

/// What applying it with these answers would do. Nothing changes.
async fn plan(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(request): Json<Request>,
) -> AppResult<Response> {
	let plan = service::plan(&s, user.id, team, &request).await?;
	Ok(Json(plan).into_response())
}

/// Applies it; 422 with the plan when the plan has issues, and nothing changed.
async fn apply(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(request): Json<Request>,
) -> AppResult<Response> {
	if request.deploy
		&& let Some(grant) = &user.grant
		&& !grant.allows(Scope::Deploy)
	{
		return Err(ServerError::MissingScope("deploy"));
	}
	Ok(match service::apply(&s, user.id, team, &request).await? {
		Applied::Refused(plan) => (
			StatusCode::UNPROCESSABLE_ENTITY,
			Json(json!({ "error": "the plan has issues; nothing was changed", "plan": plan })),
		)
			.into_response(),
		Applied::Failed {
			project_id,
			applied,
		} => (
			StatusCode::CONFLICT,
			Json(json!({
				"error": "a change failed; what was made before it remains in the project",
				"project_id": project_id,
				"applied": applied,
			})),
		)
			.into_response(),
		done @ Applied::Done { .. } => Json(done).into_response(),
	})
}

/// The team's kept presets, without their files.
async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<store::Preset>>> {
	Ok(Json(service::list(&s, user.id, team).await?))
}

async fn one(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, PresetId)>,
) -> AppResult<Json<store::Preset>> {
	Ok(Json(service::get(&s, user.id, team, id).await?))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Import {
	#[serde(flatten)]
	new: NewPreset,
	preset: String,
}

/// Keeps a preset handed in as a file; 201. It is marked `imported`.
async fn import(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<Import>,
) -> AppResult<(StatusCode, Json<store::Preset>)> {
	let kept = service::import(&s, user.id, team, &body.new, body.preset).await?;
	Ok((StatusCode::CREATED, Json(kept)))
}

/// What saving the project as a preset would keep, to be read first. Saves nothing.
async fn from_project(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
) -> AppResult<Json<serde_json::Value>> {
	let preset = service::from_project(&s, user.id, team, project).await?;
	Ok(Json(json!({ "preset": preset })))
}

/// Saves the project as a preset of the team; 201.
async fn save_project(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(new): Json<NewPreset>,
) -> AppResult<(StatusCode, Json<store::Preset>)> {
	let kept = service::save_project(&s, user.id, team, project, &new).await?;
	Ok((StatusCode::CREATED, Json(kept)))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, PresetId)>,
) -> AppResult<StatusCode> {
	service::remove(&s, user.id, team, id).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// The catalog's presets, without their files.
async fn catalog(
	_user: AuthUser,
	Path(_): Path<TeamId>,
) -> Json<Vec<crate::templates::CatalogPreset>> {
	Json(service::catalog())
}

async fn catalog_preset(
	_user: AuthUser,
	Path((_, id)): Path<(TeamId, String)>,
) -> AppResult<Json<crate::templates::CatalogPreset>> {
	Ok(Json(service::catalog_preset(&id)?))
}
