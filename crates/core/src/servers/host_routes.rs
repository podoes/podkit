//! `/api/v1/teams/{team}/servers/{server}/host`: the JSON face of [`super::host`].

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::sse::{KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use proto::host::{HostAction, HostInspect, Pruned, Reclaimable};
use serde::Deserialize;

use super::host::{self, Listing};
use crate::applications::routes::log_events;
use crate::auth::access::{Need, StreamAccess};
use crate::auth::permission::Action;
use crate::auth::{AuthUser, SessionToken};
use crate::error::AppResult;
use crate::ids::{ServerId, TeamId};
use crate::openapi::api;
use crate::state::AppState;
use crate::terminal::service::Caller;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/containers", get(api!(list)))
		.route(
			"/containers/{container}",
			get(api!(inspect)).delete(api!(remove => .status(204))),
		)
		.route(
			"/containers/{container}/logs",
			get(api!(opaque logs => .sse::<crate::applications::routes::ContainerLogLine>())),
		)
		.route(
			"/containers/{container}/start",
			post(api!(start => .status(204))),
		)
		.route(
			"/containers/{container}/stop",
			post(api!(stop => .status(204))),
		)
		.route(
			"/containers/{container}/restart",
			post(api!(restart => .status(204))),
		)
		.route("/reclaimable", get(api!(reclaimable)))
		.route("/prune", post(api!(prune)))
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
	Path((team, server)): Path<(TeamId, ServerId)>,
) -> AppResult<Json<Listing>> {
	Ok(Json(host::list(&s, &caller(user), team, server).await?))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RevealParams {
	#[serde(default)]
	reveal: bool,
}

async fn inspect(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server, container)): Path<(TeamId, ServerId, String)>,
	Query(params): Query<RevealParams>,
) -> AppResult<Json<HostInspect>> {
	Ok(Json(
		host::inspect(&s, &caller(user), team, server, &container, params.reveal).await?,
	))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "ServersHostRoutesLogsParams"))]
struct LogsParams {
	#[serde(default = "default_tail")]
	tail: u32,
	#[serde(default)]
	follow: bool,
}

const fn default_tail() -> u32 {
	200
}

/// Server-sent events, as application runtime logs.
async fn logs(
	State(s): State<AppState>,
	user: AuthUser,
	token: SessionToken,
	Path((team, server, container)): Path<(TeamId, ServerId, String)>,
	Query(params): Query<LogsParams>,
) -> AppResult<impl IntoResponse> {
	let id = user.id;
	let events = host::logs(
		&s,
		&caller(user),
		team,
		server,
		&container,
		params.tail,
		params.follow,
	)
	.await?;
	let access = StreamAccess::watch(&s, token, id, team, Need::Host(Action::Read, server));
	Ok(Sse::new(log_events(events, access)).keep_alive(KeepAlive::default()))
}

async fn act(
	s: AppState,
	user: AuthUser,
	team: TeamId,
	server: ServerId,
	container: String,
	action: HostAction,
) -> AppResult<StatusCode> {
	host::act(&s, &caller(user), team, server, &container, action).await?;
	Ok(StatusCode::NO_CONTENT)
}

macro_rules! action {
	($name:ident, $action:expr) => {
		async fn $name(
			State(s): State<AppState>,
			user: AuthUser,
			Path((team, server, container)): Path<(TeamId, ServerId, String)>,
		) -> AppResult<StatusCode> {
			act(s, user, team, server, container, $action).await
		}
	};
}

action!(start, HostAction::Start);
action!(stop, HostAction::Stop);
action!(restart, HostAction::Restart);
action!(remove, HostAction::Remove);

async fn reclaimable(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
) -> AppResult<Json<Reclaimable>> {
	Ok(Json(
		host::reclaimable(&s, &caller(user), team, server).await?,
	))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct PruneBody {
	/// Image ids as the preview listed them.
	#[serde(default)]
	images: Vec<String>,
	/// Volume names as the preview listed them.
	#[serde(default)]
	volumes: Vec<String>,
}

async fn prune(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
	Json(body): Json<PruneBody>,
) -> AppResult<Json<Pruned>> {
	Ok(Json(
		host::prune(&s, &caller(user), team, server, body.images, body.volumes).await?,
	))
}
