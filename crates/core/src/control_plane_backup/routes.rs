//! `/api/v1/instance/control-plane-backup`. Every route is for instance administrators; the
//! use cases are in [`super`].

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;

use super::{BackupView, Overview, SaveInput, SettingsView};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{BackupTargetId, ServerId};
use crate::openapi::api;
use crate::quotas::service::is_instance_admin;
use crate::state::AppState;

const RECENT: i64 = 50;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(overview)).put(api!(save)))
		.route("/run", post(api!(run)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct SaveRequest {
	server_id: ServerId,
	container: String,
	pg_user: String,
	pg_database: String,
	target_id: BackupTargetId,
	schedule: String,
	#[serde(default = "default_keep")]
	keep: i32,
}

fn default_keep() -> i32 {
	7
}

async fn admin(s: &AppState, user: &AuthUser) -> AppResult<()> {
	if is_instance_admin(&s.db, user.id).await? {
		Ok(())
	} else {
		Err(ServerError::Forbidden)
	}
}

/// The settings and the latest backups.
async fn overview(State(s): State<AppState>, user: AuthUser) -> AppResult<Json<Overview>> {
	admin(&s, &user).await?;
	let settings = super::settings(&s.db).await?;
	let backups = super::list(&s.db, RECENT).await?;
	Ok(Json(Overview {
		settings: settings.as_ref().map(SettingsView::from),
		backups: backups.iter().map(BackupView::from).collect(),
	}))
}

async fn save(
	State(s): State<AppState>,
	user: AuthUser,
	Json(body): Json<SaveRequest>,
) -> AppResult<Json<SettingsView>> {
	let saved = super::save(
		&s,
		user.id,
		SaveInput {
			server_id: body.server_id,
			container: body.container,
			pg_user: body.pg_user,
			pg_database: body.pg_database,
			target_id: body.target_id,
			schedule: body.schedule,
			keep: body.keep,
		},
	)
	.await?;
	Ok(Json(SettingsView::from(&saved)))
}

/// Queues a backup now.
async fn run(State(s): State<AppState>, user: AuthUser) -> AppResult<Json<BackupView>> {
	let backup = super::run_now(&s, user.id).await?;
	Ok(Json(BackupView::from(&backup)))
}
