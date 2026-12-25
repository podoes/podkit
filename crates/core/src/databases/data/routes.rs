use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use proto::data::DataResult;
use serde::{Deserialize, Serialize};

use super::{Browse, Change, Page, Settings, Start, TableInfo};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{DatabaseId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

/// Under a project's databases.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/{database_id}/data/tables", get(api!(tables)))
		.route(
			"/{database_id}/data/rows",
			get(api!(rows)).post(api!(change => .status(204))),
		)
		.route("/{database_id}/data/query", post(api!(query)))
}

/// Under `/teams/{team_id}/database-data`.
pub fn settings_router() -> Router<AppState> {
	Router::new().route("/", get(api!(get_settings)).put(api!(put_settings)))
}

type DbPath = Path<(TeamId, ProjectId, DatabaseId)>;

/// The tables of a Postgres or `MySQL` database. Needs `read database`; an API token needs
/// `read:sensitive` too.
async fn tables(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): DbPath,
) -> AppResult<Json<Vec<TableInfo>>> {
	Ok(Json(super::tables(&s, user.id, team, project, id).await?))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RowsParams {
	schema: String,
	table: String,
	/// A column to filter by, equal to `value`.
	column: Option<String>,
	value: Option<String>,
	/// A JSON array: the primary key the page starts after, or ends before.
	after: Option<String>,
	before: Option<String>,
	/// For a table with no primary key.
	offset: Option<u64>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RowsResponse {
	#[serde(flatten)]
	page: Page,
	/// The query parameters of the pages around this one.
	previous: Option<Position>,
	next: Option<Position>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Position {
	#[serde(skip_serializing_if = "Option::is_none")]
	after: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	before: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	offset: Option<u64>,
}

fn key(text: &str) -> AppResult<Vec<String>> {
	serde_json::from_str(text).map_err(|_| {
		ServerError::Validation("after and before are JSON arrays of strings".to_owned())
	})
}

impl Start {
	/// From the query parameters that name a page.
	pub fn parse(
		after: Option<&str>,
		before: Option<&str>,
		offset: Option<u64>,
	) -> AppResult<Self> {
		Ok(match (after, before, offset) {
			(Some(after), _, _) => Self::After(key(after)?),
			(None, Some(before), _) => Self::Before(key(before)?),
			(None, None, Some(offset)) => Self::Offset(offset),
			(None, None, None) => Self::First,
		})
	}

	/// The query parameter that names this page, and its value.
	#[must_use]
	pub fn parameter(&self) -> Option<(&'static str, String)> {
		let json = |key: &[String]| serde_json::Value::from(key).to_string();
		match self {
			Self::First => None,
			Self::After(key) => Some(("after", json(key))),
			Self::Before(key) => Some(("before", json(key))),
			Self::Offset(offset) => Some(("offset", offset.to_string())),
		}
	}
}

impl From<&Start> for Position {
	fn from(start: &Start) -> Self {
		let parameter = start.parameter();
		let text = |name: &str| {
			parameter
				.as_ref()
				.filter(|p| p.0 == name)
				.map(|p| p.1.clone())
		};
		Self {
			after: text("after"),
			before: text("before"),
			offset: match start {
				Start::Offset(offset) => Some(*offset),
				_ => None,
			},
		}
	}
}

/// One page of a table's rows. Needs what `tables` needs.
async fn rows(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): DbPath,
	Query(p): Query<RowsParams>,
) -> AppResult<Json<RowsResponse>> {
	let start = Start::parse(p.after.as_deref(), p.before.as_deref(), p.offset)?;
	let input = Browse {
		schema: p.schema,
		table: p.table,
		filter: p.column.zip(p.value),
		start,
	};
	let page = super::browse(&s, user.id, team, project, id, &input).await?;
	Ok(Json(RowsResponse {
		previous: page.previous.as_ref().map(Position::from),
		next: page.next.as_ref().map(Position::from),
		page,
	}))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct QueryBody {
	sql: String,
}

/// Runs one statement as the read-only role. Needs `update database`; an API token needs
/// `read:sensitive` too.
async fn query(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): DbPath,
	Json(body): Json<QueryBody>,
) -> AppResult<Json<DataResult>> {
	Ok(Json(
		super::query(&s, user.id, team, project, id, &body.sql).await?,
	))
}

/// Inserts, edits or deletes one row. Needs what `query` needs and the team's write mode.
async fn change(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): DbPath,
	Json(body): Json<Change>,
) -> AppResult<StatusCode> {
	super::change(&s, user.id, team, project, id, &body).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn get_settings(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Settings>> {
	Ok(Json(super::settings(&s.db, user.id, team).await?))
}

/// Needs `update team`.
async fn put_settings(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<Settings>,
) -> AppResult<Json<Settings>> {
	super::set_settings(&s, user.id, team, body).await?;
	Ok(Json(body))
}
