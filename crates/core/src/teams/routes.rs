use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{Team, list_for_user, service};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route("/{team_id}", delete(api!(remove => .status(204))))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct CreateTeamRequest {
	name: String,
	slug: String,
	#[serde(default)]
	logo: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "TeamsTeamResponse"))]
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
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct DeleteTeamRequest {
	/// The team's slug, typed as the dashboard asks for it.
	confirm: String,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "TeamsDeleteQuery"))]
struct DeleteQuery {
	confirm: Option<String>,
}

/// The most a delete's JSON body may hold: it carries one slug.
const MAX_BODY: usize = 16 * 1024;

/// The optional JSON body of a delete. An empty body is no body, whatever its `Content-Type`
/// says: a client that always sends the header still has the query string form. A body
/// that is there is read as [`Json`] reads it, so a malformed one is refused and a
/// body with another content type is 415.
struct OptionalBody(Option<DeleteTeamRequest>);

#[cfg(feature = "openapi")]
impl crate::openapi::describe::Input for OptionalBody {
	fn describe(
		op: &mut crate::openapi::describe::Operation,
		g: &mut crate::openapi::describe::Gens,
	) {
		<Option<Json<DeleteTeamRequest>> as crate::openapi::describe::Input>::describe(op, g);
	}
}

impl<S: Send + Sync> FromRequest<S> for OptionalBody {
	type Rejection = Response;

	async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
		let (parts, body) = req.into_parts();
		let bytes: Bytes = axum::body::to_bytes(body, MAX_BODY)
			.await
			.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE.into_response())?;
		if bytes.is_empty() {
			return Ok(Self(None));
		}
		let req = Request::from_parts(parts, Body::from(bytes));
		Option::<Json<DeleteTeamRequest>>::from_request(req, state)
			.await
			.map(|body| Self(body.map(|Json(b)| b)))
			.map_err(IntoResponse::into_response)
	}
}

/// Deletes the team. Caller must hold `delete team` (the Owner role) and send the team's
/// slug as `confirm`, in the query string or in a JSON body (the query wins; an empty body
/// counts as none); refused while
/// anything of the team would be destroyed or left behind (see
/// [`crate::admin::service::remove_team`]).
async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Query(query): Query<DeleteQuery>,
	OptionalBody(body): OptionalBody,
) -> AppResult<StatusCode> {
	let confirm = query
		.confirm
		.or_else(|| body.map(|b| b.confirm))
		.ok_or_else(|| {
			ServerError::Validation(
				"Send the team's slug as confirm, in the query string or the JSON body.".to_owned(),
			)
		})?;
	service::delete(&s, user.id, team, &confirm).await?;
	Ok(StatusCode::NO_CONTENT)
}
