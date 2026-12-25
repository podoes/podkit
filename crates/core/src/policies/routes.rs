//! `/api/v1/teams/{team_id}/policies` and the instance's rules.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use super::service::{self, Setting, View};
use super::{Kind, Resource, Rule};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;
use crate::openapi::api;
use crate::state::AppState;

/// Mounted at `/api/v1/teams/{team_id}/policies`.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(view)))
		.route("/rules/{rule}", put(api!(set_team => .status(204))))
		.route(
			"/exceptions",
			post(api!(grant => .status(204))).delete(api!(revoke => .status(204))),
		)
}

/// Mounted at `/api/v1/instance/policies`.
pub fn instance_router() -> Router<AppState> {
	Router::new().route("/{rule}", put(api!(set_instance => .status(204))))
}

fn rule_of(key: &str) -> AppResult<Rule> {
	Rule::parse(key).ok_or_else(|| ServerError::Validation(format!("{key:?} is not a rule.")))
}

async fn view(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<View>> {
	Ok(Json(service::view(&s, user.id, team).await?))
}

async fn set_team(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, rule)): Path<(TeamId, String)>,
	Json(setting): Json<Setting>,
) -> AppResult<StatusCode> {
	service::set_team(&s, user.id, team, rule_of(&rule)?, setting).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn set_instance(
	State(s): State<AppState>,
	user: AuthUser,
	Path(rule): Path<String>,
	Json(setting): Json<Setting>,
) -> AppResult<StatusCode> {
	service::set_instance(&s, user.id, rule_of(&rule)?, setting).await?;
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PoliciesExceptionInput"))]
struct ExceptionInput {
	resource_kind: Kind,
	resource_id: i64,
	rule: Rule,
	#[serde(default)]
	reason: String,
}

async fn grant(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(input): Json<ExceptionInput>,
) -> AppResult<StatusCode> {
	let resource = Resource::new(input.resource_kind, input.resource_id);
	service::grant(&s, user.id, team, resource, input.rule, &input.reason).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn revoke(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(input): Json<ExceptionInput>,
) -> AppResult<StatusCode> {
	let resource = Resource::new(input.resource_kind, input.resource_id);
	service::revoke(&s, user.id, team, resource, input.rule).await?;
	Ok(StatusCode::NO_CONTENT)
}
