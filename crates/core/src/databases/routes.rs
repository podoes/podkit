use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::sse::{KeepAlive, Sse};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::pooler::{self, PoolerInput, PoolerView};
use super::service::{self, Connection, CreateInput, SettingsInput};
use super::upgrade::{self, Phase, Report, Upgrade};
use super::{Database, DatabaseStatus, EngineKind};
use crate::applications::routes::log_events;
use crate::auth::AuthUser;
use crate::auth::SessionToken;
use crate::auth::access::{Need, StreamAccess};
use crate::auth::permission::{Action, Resource};
use crate::environments::EnvironmentFilter;
use crate::error::{AppResult, ServerError};
use crate::ids::{BackupTargetId, DatabaseId, EnvironmentId, ProjectId, ServerId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create => .status(202))).get(api!(list)))
		.route("/{database_id}", get(api!(get_one)).delete(api!(opaque remove => .json::<DatabaseResponse>().status(202).also::<crate::applications::routes::LeftBehind>(200))))
		.route("/{database_id}/settings", put(api!(update_settings => .status(202).also::<DatabaseResponse>(200))))
		.route(
			"/{database_id}/pooler",
			put(api!(configure_pooler => .status(202))).delete(api!(disable_pooler => .status(202))),
		)
		.route(
			"/{database_id}/upgrade",
			get(api!(upgrade_status)).post(api!(start_upgrade => .status(202))),
		)
		.route("/{database_id}/upgrade/preflight", post(api!(preflight)))
		.route("/{database_id}/upgrade/rollback", post(api!(roll_back => .status(202))))
		.route("/{database_id}/upgrade/kept-copy", delete(api!(delete_kept => .status(202))))
		.route("/{database_id}/start", post(api!(start => .status(202))))
		.route("/{database_id}/stop", post(api!(stop => .status(202))))
		.route("/{database_id}/restart", post(api!(restart => .status(202))))
		.route("/{database_id}/logs", get(api!(opaque logs => .sse::<crate::applications::routes::ContainerLogLine>())))
		.merge(super::data::router())
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct CreateDatabaseRequest {
	name: String,
	engine: EngineKind,
	version: Option<String>,
	/// A server of the team (or lent to it), or leave out for `placement`.
	#[serde(default)]
	server_id: Option<ServerId>,
	/// `spread` or `binpack`: a server of the environment's pool.
	#[serde(default)]
	placement: Option<crate::placement::Policy>,
	public_port: Option<i32>,
	memory_limit_mb: Option<i32>,
	cpu_limit: Option<f64>,
	#[serde(default)]
	environment_id: Option<EnvironmentId>,
}

/// Replaces every editable setting; omitted fields become null (`backup_keep`
/// falls back to its default).
#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesSettingsRequest"))]
struct SettingsRequest {
	public_port: Option<i32>,
	memory_limit_mb: Option<i32>,
	cpu_limit: Option<f64>,
	backup_target_id: Option<BackupTargetId>,
	backup_schedule: Option<String>,
	backup_keep: Option<i32>,
	/// Postgres only; needs `backup_target_id`. Recreates the container. Left as it is when
	/// omitted, unlike the fields above.
	pitr_enabled: Option<bool>,
	/// 5-field UTC cron of the base backups (daily at 03:00 until set). Left as it is when
	/// omitted.
	pitr_base_schedule: Option<String>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesRemoveParams"))]
struct RemoveParams {
	#[serde(default)]
	purge_data: bool,
	/// Delete although the server does not answer, leaving its containers where they are.
	#[serde(default)]
	force: bool,
	/// With `force`: the database's name.
	#[serde(default)]
	confirm: String,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesLogsParams"))]
struct LogsParams {
	#[serde(default = "default_tail")]
	tail: u32,
	#[serde(default = "default_follow")]
	follow: bool,
}

fn default_tail() -> u32 {
	200
}

fn default_follow() -> bool {
	true
}

/// Never carries the stored credentials; `connection` is added by `get_one`
/// for callers allowed to see them.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct DatabaseResponse {
	id: DatabaseId,
	project_id: ProjectId,
	environment_id: EnvironmentId,
	server_id: ServerId,
	name: String,
	engine: EngineKind,
	version: String,
	public_port: Option<i32>,
	memory_limit_mb: Option<i32>,
	cpu_limit: Option<f64>,
	status: DatabaseStatus,
	status_message: Option<String>,
	container_id: Option<String>,
	backup_target_id: Option<BackupTargetId>,
	backup_schedule: Option<String>,
	backup_keep: i32,
	/// Unix seconds.
	backup_next_run_at: Option<i64>,
	pitr_enabled: bool,
	pitr_base_schedule: String,
	/// Unix seconds: a restore to a time up to here has its WAL.
	pitr_archived_until: Option<i64>,
	/// The connection pooler's settings, on `GET` of one database while pooling is on.
	#[serde(skip_serializing_if = "Option::is_none")]
	pooler: Option<PoolerView>,
	#[serde(skip_serializing_if = "Option::is_none")]
	connection: Option<Connection>,
}

impl From<&Database> for DatabaseResponse {
	fn from(d: &Database) -> Self {
		Self {
			id: d.id,
			project_id: d.project_id,
			environment_id: d.environment_id,
			server_id: d.server_id,
			name: d.name.clone(),
			engine: d.engine,
			version: d.version.clone(),
			public_port: d.public_port,
			memory_limit_mb: d.memory_limit_mb,
			cpu_limit: d.cpu_limit.map(f64::from),
			status: d.status,
			status_message: d.status_message.clone(),
			container_id: d.container_id.clone(),
			backup_target_id: d.backup_target_id,
			backup_schedule: d.backup_schedule.clone(),
			backup_keep: d.backup_keep,
			backup_next_run_at: d.backup_next_run_at.map(OffsetDateTime::unix_timestamp),
			pitr_enabled: d.pitr_enabled,
			pitr_base_schedule: d.pitr_base_schedule.clone(),
			pitr_archived_until: d.pitr_archived_until.map(OffsetDateTime::unix_timestamp),
			pooler: None,
			connection: None,
		}
	}
}

fn accepted(database: &Database) -> (StatusCode, Json<DatabaseResponse>) {
	(StatusCode::ACCEPTED, Json(DatabaseResponse::from(database)))
}

/// Creates a database row and queues its first provision; poll `GET` until
/// `status` leaves `pending`, or follow the job log through `.../logs`.
/// Caller must hold `create database` on the team.
async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(body): Json<CreateDatabaseRequest>,
) -> AppResult<(StatusCode, Json<DatabaseResponse>)> {
	let input = CreateInput {
		name: body.name,
		engine: body.engine,
		version: body.version,
		server: crate::placement::Where::from_request(body.server_id, body.placement)
			.map_err(ServerError::Validation)?,
		public_port: body.public_port,
		memory_limit_mb: body.memory_limit_mb,
		cpu_limit: body.cpu_limit,
		environment_id: body.environment_id,
	};
	let database = service::create(&s, user.id, team, project, input).await?;
	Ok(accepted(&database))
}

/// Lists a project's databases without their credentials. Caller must hold
/// `read database`.
async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Query(filter): Query<EnvironmentFilter>,
) -> AppResult<Json<Vec<DatabaseResponse>>> {
	let rows = service::list(&s.db, user.id, team, project, filter.environment_id).await?;
	Ok(Json(rows.iter().map(DatabaseResponse::from).collect()))
}

/// Fetches one database. The connection details, password included, are only
/// returned to callers who also hold `update database`.
async fn get_one(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<Json<DatabaseResponse>> {
	let (database, connection) =
		service::get_with_connection(&s, user.id, team, project, id).await?;
	let mut response = DatabaseResponse::from(&database);
	response.pooler = pooler::enabled(&s.db, id)
		.await?
		.map(|p| PoolerView::from(&p));
	// Passwords come out only for a session or a token with `read:sensitive`.
	response.connection = connection.filter(|_| user.can_reveal());
	if response.connection.is_some() {
		// The password is in this response: say so, without saying what it is.
		crate::audit::log(
			&s.db,
			user.id,
			team,
			"database.reveal",
			crate::audit::Target::new("database", database.id)
				.named(&database.name)
				.in_project(project),
			crate::audit::Diff::new().secret("password"),
		)
		.await;
	}
	Ok(Json(response))
}

/// Replaces the database's settings. A changed public port or resource limit
/// reprovisions the container. Caller must hold `update database`.
async fn update_settings(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Json(body): Json<SettingsRequest>,
) -> AppResult<(StatusCode, Json<DatabaseResponse>)> {
	let input = SettingsInput {
		public_port: body.public_port,
		memory_limit_mb: body.memory_limit_mb,
		cpu_limit: body.cpu_limit,
		backup_target_id: body.backup_target_id,
		backup_schedule: body.backup_schedule,
		backup_keep: body.backup_keep,
		pitr_enabled: body.pitr_enabled,
		pitr_base_schedule: body.pitr_base_schedule,
	};
	let (database, reprovisioned) =
		service::update_settings(&s, user.id, team, project, id, input).await?;
	let status = if reprovisioned {
		StatusCode::ACCEPTED
	} else {
		StatusCode::OK
	};
	Ok((status, Json(DatabaseResponse::from(&database))))
}

/// Turns connection pooling on, or replaces its settings; omitted fields take their defaults.
/// Caller must hold `update database`.
async fn configure_pooler(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Json(body): Json<PoolerInput>,
) -> AppResult<(StatusCode, Json<PoolerView>)> {
	let view = pooler::configure(&s, user.id, team, project, id, body).await?;
	Ok((StatusCode::ACCEPTED, Json(view)))
}

/// Turns connection pooling off. Refused while applications use the pooled URL. Caller must
/// hold `update database`.
async fn disable_pooler(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<StatusCode> {
	pooler::disable(&s, user.id, team, project, id).await?;
	Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct VersionRequest {
	version: String,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct UpgradeRequest {
	version: String,
	/// Needed when the preflight has warnings.
	#[serde(default)]
	acknowledge_warnings: bool,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RollBackRequest {
	/// The database's name: everything written since the upgrade is lost.
	confirm: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct UpgradeView {
	phase: Phase,
	from_version: String,
	to_version: String,
	error: Option<String>,
	/// Unix seconds.
	started_at: i64,
	/// Unix seconds.
	finished_at: Option<i64>,
	/// The version of the second copy still on the server, and until when.
	kept_version: Option<String>,
	/// Unix seconds.
	kept_until: Option<i64>,
	/// Whether rolling back is possible; it loses what was written since the upgrade.
	can_roll_back: bool,
}

impl From<Upgrade> for UpgradeView {
	fn from(u: Upgrade) -> Self {
		Self {
			phase: u.phase,
			kept_version: u.kept_version().map(str::to_owned),
			can_roll_back: u.can_roll_back(),
			kept_until: u.kept_until.map(OffsetDateTime::unix_timestamp),
			started_at: u.created_at.unix_timestamp(),
			finished_at: u.finished_at.map(OffsetDateTime::unix_timestamp),
			from_version: u.from_version,
			to_version: u.to_version,
			error: u.error,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct UpgradeStatus {
	/// The majors the database can be upgraded to.
	versions: Vec<&'static str>,
	/// The newest upgrade, if there was one.
	upgrade: Option<UpgradeView>,
}

/// Where the database's upgrade stands. Caller must hold `read database_upgrade`.
async fn upgrade_status(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<Json<UpgradeStatus>> {
	let (database, latest) = upgrade::status(&s, user.id, team, project, id).await?;
	Ok(Json(UpgradeStatus {
		versions: upgrade::targets(&database),
		upgrade: latest.map(UpgradeView::from),
	}))
}

/// Checks what an upgrade would meet, changing nothing. Caller must hold
/// `create database_upgrade`.
async fn preflight(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Json(body): Json<VersionRequest>,
) -> AppResult<Json<Report>> {
	let report = upgrade::run_preflight(&s, user.id, team, project, id, &body.version).await?;
	Ok(Json(report))
}

/// Upgrades a Postgres database to a newer major. It is offline until the upgrade ends.
/// Caller must hold `create database_upgrade`.
async fn start_upgrade(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Json(body): Json<UpgradeRequest>,
) -> AppResult<(StatusCode, Json<UpgradeView>)> {
	let started = upgrade::start(
		&s,
		user.id,
		team,
		project,
		id,
		&body.version,
		body.acknowledge_warnings,
	)
	.await?;
	Ok((StatusCode::ACCEPTED, Json(started.into())))
}

/// Goes back to the old version, losing what was written since. Caller must hold
/// `update database_upgrade`.
async fn roll_back(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Json(body): Json<RollBackRequest>,
) -> AppResult<StatusCode> {
	upgrade::roll_back(&s, user.id, team, project, id, &body.confirm).await?;
	Ok(StatusCode::ACCEPTED)
}

/// Deletes the second copy before its retention ends. Caller must hold
/// `delete database_upgrade`.
async fn delete_kept(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<StatusCode> {
	upgrade::delete_kept(&s, user.id, team, project, id).await?;
	Ok(StatusCode::ACCEPTED)
}

/// Starts the stopped container. Caller must hold `update database`.
async fn start(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<(StatusCode, Json<DatabaseResponse>)> {
	let database = service::start(&s, user.id, team, project, id).await?;
	Ok(accepted(&database))
}

/// Stops the container; the agent will not restart it. Caller must hold
/// `update database`.
async fn stop(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<(StatusCode, Json<DatabaseResponse>)> {
	let database = service::stop(&s, user.id, team, project, id).await?;
	Ok(accepted(&database))
}

/// Recreates the container from the stored settings, keeping its data.
/// Caller must hold `update database`.
async fn restart(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> AppResult<(StatusCode, Json<DatabaseResponse>)> {
	let database = service::restart(&s, user.id, team, project, id).await?;
	Ok(accepted(&database))
}

/// Marks the database `deleting` and queues the removal of its containers;
/// `?purge_data=true` also deletes the data volume. The row disappears when
/// the job finishes. For a server that does not answer, `?force=true&confirm=<the
/// database's name>` deletes the row at once (`200` with a `note`) and leaves the containers
/// and volumes where they are. Caller must hold `delete database`.
async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Query(params): Query<RemoveParams>,
) -> AppResult<axum::response::Response> {
	let force = params.force.then_some(params.confirm.as_str());
	let removed = service::remove(&s, user.id, team, project, id, params.purge_data, force).await?;
	Ok(match removed.left_on {
		Some(server) => Json(serde_json::json!({
			"id": removed.database.id,
			"note": crate::applications::service::left_behind(&server),
		}))
		.into_response(),
		None => accepted(&removed.database).into_response(),
	})
}

/// Streams the container's stdout/stderr as server-sent events
/// (`event: log`, data `{"stream","line"}`, then `event: end`), exactly like
/// application runtime logs. `?tail=` is capped at 5000 lines. Caller must
/// hold `read database`.
async fn logs(
	State(s): State<AppState>,
	user: AuthUser,
	token: SessionToken,
	Path((team, project, id)): Path<(TeamId, ProjectId, DatabaseId)>,
	Query(params): Query<LogsParams>,
) -> AppResult<impl IntoResponse> {
	let events =
		service::container_logs(&s, user.id, team, project, id, params.tail, params.follow).await?;
	let access = StreamAccess::watch(
		&s,
		token,
		user.id,
		team,
		Need::Role(Action::Read, Resource::Database),
	);
	Ok(Sse::new(log_events(events, access)).keep_alive(KeepAlive::default()))
}
