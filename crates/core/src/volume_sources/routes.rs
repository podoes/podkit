use axum::extract::{Path, State};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};

use super::{Change, NewSource, Offer, Source, View};
use crate::auth::AuthUser;
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{TeamId, UserId, VolumeSourceId};
use crate::openapi::api;
use crate::state::AppState;

/// Mounted at `/api/v1/instance/volume-sources`. Instance administrator only, and only with a
/// signed-in session: a source names a folder of a host.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(list)).post(api!(create)))
		.route("/{source_id}", patch(api!(update)).delete(api!(remove)))
		.route("/{source_id}/test", post(api!(test)))
		.route(
			"/{source_id}/grants/{team_id}",
			put(api!(grant)).delete(api!(revoke)),
		)
}

/// Mounted at `/api/v1/teams/{team_id}/volume-sources`.
pub fn team_router() -> Router<AppState> {
	Router::new().route("/", get(api!(offers)))
}

fn session(user: &AuthUser) -> AppResult<UserId> {
	if user.grant.is_some() {
		return Err(ServerError::Forbidden);
	}
	Ok(user.id)
}

async fn list(State(s): State<AppState>, user: AuthUser) -> AppResult<Json<Vec<View>>> {
	Ok(Json(super::list(&s.db, session(&user)?).await?))
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Json(body): Json<NewSource>,
) -> AppResult<Json<Source>> {
	Ok(Json(super::create(&s.db, session(&user)?, body).await?))
}

async fn update(
	State(s): State<AppState>,
	user: AuthUser,
	Path(id): Path<VolumeSourceId>,
	Json(body): Json<Change>,
) -> AppResult<Json<Source>> {
	Ok(Json(super::update(&s.db, session(&user)?, id, body).await?))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path(id): Path<VolumeSourceId>,
) -> AppResult<()> {
	super::delete(&s.db, session(&user)?, id).await
}

async fn test(
	State(s): State<AppState>,
	user: AuthUser,
	Path(id): Path<VolumeSourceId>,
) -> AppResult<()> {
	super::test(&s, session(&user)?, id).await
}

async fn grant(
	State(s): State<AppState>,
	user: AuthUser,
	Path((id, team)): Path<(VolumeSourceId, TeamId)>,
) -> AppResult<()> {
	super::grant(&s.db, session(&user)?, id, team).await
}

async fn revoke(
	State(s): State<AppState>,
	user: AuthUser,
	Path((id, team)): Path<(VolumeSourceId, TeamId)>,
) -> AppResult<()> {
	super::revoke(&s.db, session(&user)?, id, team).await
}

async fn offers(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<Offer>>> {
	authorize(&s.db, user.id, team, Action::Read, Resource::Volume).await?;
	Ok(Json(super::offers(&s.db, team).await?))
}
