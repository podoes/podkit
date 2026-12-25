//! `/api/v1/teams/{team_id}/sandboxes`.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use proto::sandbox::{SANDBOX_MAX_FILE, SandboxAllow, SandboxExecResult, SandboxFiles};
use serde::{Deserialize, Serialize};

use super::service::{self, Caller, Command, NewSandbox};
use super::{Sandbox, templates::TEMPLATES, templates::Template};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{SandboxId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(list)).post(api!(create => .status(201))))
		.route("/templates", get(api!(templates)))
		.route("/runtimes", get(api!(runtimes)).put(api!(put_runtimes)))
		.route(
			"/{sandbox_id}",
			get(api!(one)).delete(api!(remove => .status(204))),
		)
		.route("/{sandbox_id}/kill", post(api!(kill)))
		.route("/{sandbox_id}/extend", post(api!(extend)))
		.route("/{sandbox_id}/exec", post(api!(exec)))
		.route(
			"/{sandbox_id}/exec/stream",
			get(api!(opaque super::stream::open => .authenticated())),
		)
		.route(
			"/{sandbox_id}/file",
			put(api!(write => .status(204)))
				.get(api!(opaque read => .download("application/octet-stream")))
				.layer(DefaultBodyLimit::max(SANDBOX_MAX_FILE)),
		)
		.route("/{sandbox_id}/files", get(api!(files)))
		.route(
			"/{sandbox_id}/network",
			get(api!(network)).put(api!(put_network)),
		)
}

fn caller(user: AuthUser) -> Caller {
	Caller {
		user: user.id,
		grant: user.grant,
	}
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<Sandbox>>> {
	Ok(Json(service::list(&s, &caller(user), team).await?))
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(new): Json<NewSandbox>,
) -> AppResult<(StatusCode, Json<Sandbox>)> {
	let made = service::create(&s, &caller(user), team, new).await?;
	Ok((StatusCode::CREATED, Json(made)))
}

async fn templates(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<&'static [Template]>> {
	service::list(&s, &caller(user), team).await?;
	Ok(Json(&TEMPLATES))
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct Runtimes {
	/// The classes the team is limited to; empty for any.
	runtimes: Vec<String>,
}

async fn runtimes(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Runtimes>> {
	service::list(&s, &caller(user), team).await?;
	let runtimes = super::allowed_runtimes(&s.db, team)
		.await?
		.unwrap_or_default();
	Ok(Json(Runtimes { runtimes }))
}

/// The instance administrator's, with a signed-in session.
async fn put_runtimes(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<Runtimes>,
) -> AppResult<Json<Runtimes>> {
	if user.grant.is_some() {
		return Err(ServerError::Forbidden);
	}
	service::set_allowed_runtimes(&s, user.id, team, &body.runtimes).await?;
	Ok(Json(body))
}

async fn one(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
) -> AppResult<Json<Sandbox>> {
	Ok(Json(service::get(&s, &caller(user), team, id).await?))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
) -> AppResult<StatusCode> {
	service::delete(&s, &caller(user), team, id).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn kill(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
) -> AppResult<Json<Sandbox>> {
	Ok(Json(service::kill(&s, &caller(user), team, id).await?))
}

async fn network(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
) -> AppResult<Json<service::Network>> {
	Ok(Json(service::network(&s, &caller(user), team, id).await?))
}

async fn put_network(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	Json(body): Json<SandboxAllow>,
) -> AppResult<Json<Sandbox>> {
	let change = service::AllowChange::Set(&body.allow);
	Ok(Json(
		service::set_allow(&s, &caller(user), team, id, change).await?,
	))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct Extend {
	idle_timeout_s: i32,
}

async fn extend(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	Json(body): Json<Extend>,
) -> AppResult<Json<Sandbox>> {
	let sandbox = service::extend(&s, &caller(user), team, id, body.idle_timeout_s).await?;
	Ok(Json(sandbox))
}

async fn exec(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	Json(command): Json<Command>,
) -> AppResult<Json<SandboxExecResult>> {
	let result = service::exec(&s, &caller(user), team, id, command).await?;
	Ok(Json(result))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SandboxesAt"))]
struct At {
	path: String,
}

/// The file as bytes, always a download: it is whatever the sandbox made it.
pub fn download(path: &str, content: Bytes) -> Response {
	let name: String = path
		.rsplit('/')
		.next()
		.unwrap_or_default()
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || "-_.".contains(c) {
				c
			} else {
				'_'
			}
		})
		.collect();
	(
		[
			(header::CONTENT_TYPE, "application/octet-stream".to_owned()),
			(header::CACHE_CONTROL, "no-store".to_owned()),
			(header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
			(
				header::CONTENT_DISPOSITION,
				format!("attachment; filename=\"{name}\""),
			),
		],
		content,
	)
		.into_response()
}

async fn read(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	Query(at): Query<At>,
) -> AppResult<Response> {
	let content = service::read_file(&s, &caller(user), team, id, &at.path).await?;
	Ok(download(&at.path, content))
}

async fn write(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	Query(at): Query<At>,
	content: Bytes,
) -> AppResult<StatusCode> {
	service::write_file(&s, &caller(user), team, id, &at.path, content).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn files(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	Query(at): Query<At>,
) -> AppResult<Json<SandboxFiles>> {
	let files = service::list_files(&s, &caller(user), team, id, &at.path).await?;
	Ok(Json(files))
}
