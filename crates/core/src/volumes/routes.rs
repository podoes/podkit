use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::service::{self, Change, Detail, NewStandalone, Summary};
use super::{AppVolume, Volume, VolumeKind};
use crate::auth::AuthUser;
use crate::environments::EnvironmentFilter;
use crate::error::AppResult;
use crate::ids::{
	ApplicationId, EnvironmentId, ProjectId, ServerId, TeamId, VolumeId, VolumeSourceId,
};
use crate::openapi::api;
use crate::state::AppState;

/// `/teams/{team_id}/projects/{project_id}/volumes`.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create_volume)).get(api!(list_volumes)))
		.route(
			"/{volume_id}",
			get(api!(get_volume))
				.patch(api!(update_volume))
				.delete(api!(remove_volume)),
		)
}

/// `.../applications/{application_id}/volumes`.
pub fn app_router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route(
			"/{volume_id}",
			put(api!(attach)).merge(delete(api!(detach))),
		)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateVolumeRequest {
	pub mount_path: String,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumesAttachRequest"))]
pub struct AttachRequest {
	pub mount_path: String,
	#[serde(default)]
	pub read_only: bool,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NewVolumeRequest {
	#[serde(default)]
	pub environment_id: Option<EnvironmentId>,
	pub name: String,
	pub kind: VolumeKind,
	#[serde(default)]
	pub server_id: Option<ServerId>,
	#[serde(default)]
	pub content: Option<String>,
	#[serde(default)]
	pub source_id: Option<VolumeSourceId>,
	#[serde(default)]
	pub subpath: Option<String>,
	#[serde(default)]
	pub size_mb: Option<i32>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DeleteVolumeResponse {
	pub id: VolumeId,
}

/// Adds a volume to an application. It is only mounted from the next
/// deploy on; the running container is untouched. Caller must hold
/// `create volume` on the team.
async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Json(body): Json<CreateVolumeRequest>,
) -> AppResult<Json<AppVolume>> {
	let volume = service::create(&s.db, user.id, team, project, app, &body.mount_path).await?;
	Ok(Json(volume))
}

/// Lists an application's volumes; caller must hold `read volume` on the
/// team.
async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> AppResult<Json<Vec<AppVolume>>> {
	Ok(Json(
		service::list(&s.db, user.id, team, project, app).await?,
	))
}

async fn attach(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, VolumeId)>,
	Json(body): Json<AttachRequest>,
) -> AppResult<Json<AppVolume>> {
	Ok(Json(
		service::attach(
			&s.db,
			user.id,
			team,
			project,
			app,
			id,
			&body.mount_path,
			body.read_only,
		)
		.await?,
	))
}

/// Detaches; a volume made from this application that nothing else mounts goes with its data.
async fn detach(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, VolumeId)>,
) -> AppResult<Json<DeleteVolumeResponse>> {
	service::detach(&s, user.id, team, project, app, id).await?;
	Ok(Json(DeleteVolumeResponse { id }))
}

async fn create_volume(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(body): Json<NewVolumeRequest>,
) -> AppResult<Json<Volume>> {
	let new = NewStandalone {
		environment_id: body.environment_id,
		name: body.name,
		kind: body.kind,
		server_id: body.server_id,
		content: body.content,
		source_id: body.source_id,
		subpath: body.subpath,
		size_mb: body.size_mb,
	};
	Ok(Json(
		service::create_volume(&s, user.id, team, project, new).await?,
	))
}

async fn list_volumes(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Query(filter): Query<EnvironmentFilter>,
) -> AppResult<Json<Vec<Summary>>> {
	Ok(Json(
		service::list_in_project(&s.db, user.id, team, project, filter.environment_id).await?,
	))
}

async fn get_volume(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, VolumeId)>,
) -> AppResult<Json<Detail>> {
	Ok(Json(service::get(&s, user.id, team, project, id).await?))
}

async fn update_volume(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, VolumeId)>,
	Json(body): Json<Change>,
) -> AppResult<Json<Detail>> {
	Ok(Json(
		service::update(&s, user.id, team, project, id, body).await?,
	))
}

async fn remove_volume(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, VolumeId)>,
) -> AppResult<Json<DeleteVolumeResponse>> {
	let id = service::remove(&s, user.id, team, project, id).await?;
	Ok(Json(DeleteVolumeResponse { id }))
}
