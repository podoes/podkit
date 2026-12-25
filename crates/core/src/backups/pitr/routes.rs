//! Point-in-time recovery of one database, under
//! `/api/v1/teams/{team}/projects/{project}/databases/{database}/pitr`.
//! The use cases are in [`super::service`].

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::service::{self, RestoreInput};
use super::{BaseBackup, BaseStatus};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{DatabaseId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(overview)))
		.route("/restore", post(api!(restore => .status(202))))
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct BaseBackupResponse {
	id: i64,
	status: BaseStatus,
	key: Option<String>,
	size: Option<i64>,
	sha256: Option<String>,
	start_segment: Option<String>,
	error: Option<String>,
	started_at: String,
	finished_at: Option<String>,
}

fn rfc3339(t: OffsetDateTime) -> String {
	t.format(&Rfc3339).unwrap_or_default()
}

impl From<&BaseBackup> for BaseBackupResponse {
	fn from(b: &BaseBackup) -> Self {
		Self {
			id: b.id,
			status: b.status,
			key: b.key.clone(),
			size: b.size,
			sha256: b.sha256.clone(),
			start_segment: b.start_segment.clone(),
			error: b.error.clone(),
			started_at: rfc3339(b.started_at),
			finished_at: b.finished_at.map(rfc3339),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct OverviewResponse {
	enabled: bool,
	base_schedule: String,
	/// The times a restore can pick, RFC 3339; both `null` until the first base backup and
	/// WAL are stored.
	restorable_from: Option<String>,
	restorable_until: Option<String>,
	base_backups: Vec<BaseBackupResponse>,
}

/// The archive of a database: how far back and forward a restore to a time can reach, and its
/// base backups, newest first. Caller must hold `read backup` on the team.
async fn overview(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<Json<OverviewResponse>> {
	let o = service::overview(&s.db, user.id, team, project, database).await?;
	Ok(Json(OverviewResponse {
		enabled: o.enabled,
		base_schedule: o.base_schedule,
		restorable_from: o.window.map(|(from, _)| rfc3339(from)),
		restorable_until: o.window.map(|(_, until)| rfc3339(until)),
		base_backups: o.bases.iter().map(BaseBackupResponse::from).collect(),
	}))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RestoreRequest {
	/// RFC 3339, such as `2026-12-06T10:15:00Z`.
	target_time: String,
	/// Name of the new database.
	name: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "BackupsPitrRestoreResponse"))]
struct RestoreResponse {
	/// The new database; poll it until `status` leaves `pending`.
	database_id: DatabaseId,
	status: crate::databases::DatabaseStatus,
}

/// Queues a new database on the same server, built from the newest base backup before
/// `target_time` and the WAL after it, with the source's credentials. The source is not
/// touched. Caller must hold `create database` and `update database`.
async fn restore(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
	Json(body): Json<RestoreRequest>,
) -> AppResult<(StatusCode, Json<RestoreResponse>)> {
	let target_time = OffsetDateTime::parse(&body.target_time, &Rfc3339)
		.map_err(|_| ServerError::Validation("target_time must be an RFC 3339 time".to_owned()))?;
	let copy = service::restore(
		&s,
		user.id,
		team,
		project,
		database,
		RestoreInput {
			target_time,
			name: body.name,
		},
	)
	.await?;
	Ok((
		StatusCode::ACCEPTED,
		Json(RestoreResponse {
			database_id: copy.id,
			status: copy.status,
		}),
	))
}
