use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{Team, list_for_user, service};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(create).get(list))
		.route("/{team_id}", delete(remove))
}

#[derive(Deserialize)]
struct CreateTeamRequest {
	name: String,
	slug: String,
	#[serde(default)]
	logo: String,
}

#[derive(Serialize)]
struct TeamResponse {
	id: TeamId,
	name: String,
	slug: String,
	logo: String,
	/// Where the team's picture is served, if it has one.
	avatar_url: Option<String>,
}

impl From<&Team> for TeamResponse {
	fn from(team: &Team) -> Self {
		Self {
			id: team.id,
			name: team.name.clone(),
			slug: team.slug.clone(),
			logo: team.logo.clone(),
			avatar_url: team
				.avatar
				.as_deref()
				.map(|h| crate::avatars::team_url(team.id, h)),
		}
	}
}

/// Creates a team; the caller is assigned the global `Owner` role. 403 unless the caller
/// may create teams (`TEAM_CREATION`).
async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Json(body): Json<CreateTeamRequest>,
) -> AppResult<Json<TeamResponse>> {
	let team = service::create(
		&s.db,
		s.config.team_creation,
		user.id,
		&body.name,
		&body.slug,
		&body.logo,
	)
	.await?;
	crate::billing::team_created(&s, &team).await;
	Ok(Json(TeamResponse::from(&team)))
}

/// Lists every team the caller is a member of.
async fn list(State(s): State<AppState>, user: AuthUser) -> AppResult<Json<Vec<TeamResponse>>> {
	let mut teams = list_for_user(&s.db, user.id).await?;
	// A token sees only the team it was made in.
	if let Some(grant) = &user.grant {
		teams.retain(|t| t.id == grant.team);
	}
	Ok(Json(teams.iter().map(TeamResponse::from).collect()))
}

#[derive(Deserialize)]
struct DeleteTeamRequest {
	/// The team's slug, typed as the dashboard asks for it.
	confirm: String,
}

#[derive(Deserialize)]
struct DeleteQuery {
	confirm: Option<String>,
}

/// Deletes the team. Caller must hold `delete team` (the Owner role) and send the team's
/// slug as `confirm`, in the query string or in a JSON body (the query wins); refused while
/// anything of the team would be destroyed or left behind (see
/// [`crate::admin::service::remove_team`]).
async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Query(query): Query<DeleteQuery>,
	body: Option<Json<DeleteTeamRequest>>,
) -> AppResult<StatusCode> {
	let confirm = query
		.confirm
		.or_else(|| body.map(|Json(b)| b.confirm))
		.ok_or_else(|| {
			ServerError::Validation(
				"Send the team's slug as confirm, in the query string or the JSON body.".to_owned(),
			)
		})?;
	service::delete(&s.db, user.id, team, &confirm).await?;
	Ok(StatusCode::NO_CONTENT)
}
