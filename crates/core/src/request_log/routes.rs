use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use proto::requests::{RequestEntry, RequestSummary};
use serde::Serialize;

use super::service::{self, Filter, SettingsInput, client_ip_word};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{ApplicationId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

/// Nested at an application.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(search)))
		.route("/settings", get(api!(get_settings)).put(api!(put_settings)))
}

type AppPath = Path<(TeamId, ProjectId, ApplicationId)>;

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "RequestLogSettingsResponse"))]
struct SettingsResponse {
	enabled: bool,
	retention_hours: i32,
	keep_query: bool,
	client_ip: &'static str,
	/// Switched on and not deployed since.
	awaiting_deploy: bool,
	/// Why this application's server cannot record requests.
	unavailable: Option<String>,
}

async fn response(
	s: &AppState,
	user: &AuthUser,
	(team, project, app): (TeamId, ProjectId, ApplicationId),
) -> AppResult<Json<SettingsResponse>> {
	let view = service::view(s, user.id, team, project, app).await?;
	Ok(Json(SettingsResponse {
		enabled: view.settings.enabled,
		retention_hours: view.settings.retention_hours,
		keep_query: view.settings.keep_query,
		client_ip: client_ip_word(view.settings.client_ip),
		awaiting_deploy: view.awaiting_deploy,
		unavailable: view.unavailable,
	}))
}

async fn get_settings(
	State(s): State<AppState>,
	user: AuthUser,
	Path(at): AppPath,
) -> AppResult<Json<SettingsResponse>> {
	response(&s, &user, at).await
}

async fn put_settings(
	State(s): State<AppState>,
	user: AuthUser,
	Path(at): AppPath,
	Json(input): Json<SettingsInput>,
) -> AppResult<Json<SettingsResponse>> {
	service::update(&s, user.id, at.0, at.1, at.2, &input).await?;
	response(&s, &user, at).await
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "RequestLogSearchResponse"))]
struct SearchResponse {
	/// Oldest first.
	requests: Vec<RequestEntry>,
	summary: RequestSummary,
	truncated: bool,
	partial: bool,
}

async fn search(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): AppPath,
	Query(filter): Query<Filter>,
) -> AppResult<Json<SearchResponse>> {
	let found = service::search(&s, user.id, team, project, app, &filter).await?;
	Ok(Json(SearchResponse {
		requests: found.entries,
		summary: found.summary,
		truncated: found.truncated,
		partial: found.partial,
	}))
}
