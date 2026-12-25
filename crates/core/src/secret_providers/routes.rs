//! `/api/v1/teams/{team}/secret-providers`. The use cases are in [`super::service`].

use axum::extract::{Path, Query, State};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::drift::{self, Status};
use super::service::{self, Input, Saved};
use super::{Assignment, Config, Kind};
use crate::auth::AuthUser;
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::AppResult;
use crate::ids::{ApplicationId, ProjectId, SecretProviderId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route("/{id}", put(api!(update)).delete(api!(remove)))
		.route("/{id}/test", post(api!(test)))
		.route("/names/{name}", get(api!(names)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SecretProvidersBody"))]
struct Body {
	name: String,
	kind: Kind,
	#[serde(flatten)]
	config: Config,
	#[serde(default)]
	assignments: Vec<Assignment>,
}

impl From<Body> for Input {
	fn from(b: Body) -> Self {
		Self {
			name: b.name,
			kind: b.kind,
			config: b.config,
			assignments: b.assignments,
		}
	}
}

/// Members get names; where it points and how it signs in are for who may change it. The
/// credential goes in once and does not come back out.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SecretProvidersView"))]
struct View {
	id: SecretProviderId,
	name: String,
	kind: Kind,
	assignments: Vec<Assignment>,
	check_failure: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	config: Option<Config>,
	has_credential: bool,
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<View>>> {
	let found = service::list(&s, user.id, team).await?;
	let manages = authorize(
		&s.db,
		user.id,
		team,
		Action::Update,
		Resource::SecretProvider,
	)
	.await
	.is_ok();
	Ok(Json(
		found
			.into_iter()
			.map(|v| View {
				id: v.provider.id,
				name: v.provider.name,
				kind: v.provider.kind,
				assignments: v.assignments,
				check_failure: v.provider.check_failure,
				config: manages.then_some(v.config),
				has_credential: v.has_credential,
			})
			.collect(),
	))
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SecretProvidersOutcome"))]
struct Outcome {
	id: SecretProviderId,
	ok: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	error: Option<String>,
}

impl Outcome {
	fn new(id: SecretProviderId, found: Result<(), super::Failure>) -> Self {
		Self {
			id,
			ok: found.is_ok(),
			error: found.err().map(|f| f.to_string()),
		}
	}
}

impl From<Saved> for Outcome {
	fn from(s: Saved) -> Self {
		Self::new(s.id, s.test)
	}
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<Body>,
) -> AppResult<Json<Outcome>> {
	let saved = service::create(&s, user.id, team, body.into()).await?;
	Ok(Json(saved.into()))
}

async fn update(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SecretProviderId)>,
	Json(body): Json<Body>,
) -> AppResult<Json<Outcome>> {
	let saved = service::update(&s, user.id, team, id, body.into()).await?;
	Ok(Json(saved.into()))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SecretProviderId)>,
) -> AppResult<Json<()>> {
	service::remove(&s, user.id, team, id).await?;
	Ok(Json(()))
}

#[derive(Deserialize, Default)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(default)]
#[cfg_attr(feature = "openapi", schemars(rename = "SecretProvidersTestBody"))]
struct TestBody {
	/// A reference to look for; without it the connection is tested.
	reference: Option<String>,
}

async fn test(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SecretProviderId)>,
	body: Option<Json<TestBody>>,
) -> AppResult<Json<Outcome>> {
	let body = body.map(|Json(b)| b).unwrap_or_default();
	let found = service::test(&s, user.id, team, id, body.reference.as_deref()).await?;
	Ok(Json(Outcome::new(id, found)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Dir {
	#[serde(default)]
	dir: String,
}

async fn names(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, name)): Path<(TeamId, String)>,
	Query(q): Query<Dir>,
) -> AppResult<Json<Vec<String>>> {
	Ok(Json(
		service::names(&s, user.id, team, &name, &q.dir).await?,
	))
}

/// `/api/v1/teams/{team}/projects/{project}/applications/{app}/secrets`: whether what the
/// application runs with is still what the providers hold.
pub fn application_router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(status)).put(api!(set_redeploy)))
		.route("/check", post(api!(check)))
}

type App = Path<(TeamId, ProjectId, ApplicationId)>;

async fn status(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): App,
) -> AppResult<Json<Status>> {
	Ok(Json(drift::status(&s, user.id, team, project, app).await?))
}

async fn check(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): App,
) -> AppResult<Json<Status>> {
	Ok(Json(drift::check(&s, user.id, team, project, app).await?))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Redeploy {
	redeploy: bool,
}

async fn set_redeploy(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): App,
	Json(body): Json<Redeploy>,
) -> AppResult<Json<Status>> {
	drift::set_redeploy(&s, user.id, team, project, app, body.redeploy).await?;
	Ok(Json(drift::status(&s, user.id, team, project, app).await?))
}
