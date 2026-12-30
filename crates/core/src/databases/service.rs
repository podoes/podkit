//! Database use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database or the agent.

use axum::http::Method;
use futures_util::stream::BoxStream;
use serde::Serialize;
use sqlx::PgPool;
use time::OffsetDateTime;

use super::pooler::{self, Pooler};
use super::{
	Credentials, Database, DatabaseStatus, EngineKind, NAME_CONSTRAINT, NewDatabase,
	PORT_CONSTRAINT, SettingsUpdate, engines,
};
use crate::agents::FleetError;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{
	ApplicationId, BackupTargetId, DatabaseId, EnvironmentId, JobId, ProjectId, TeamId, UserId,
};
use crate::jobs::{self, JobKind, JobStatus, LockKey};
use crate::projects::graph::db_host_marker;
use crate::servers::{self, Server};
use crate::shared_env::resolve;
use crate::state::AppState;
use crate::{backups, databases, db, environments, scope};

const MAX_TAIL: u32 = 5000;
const DEFAULT_BACKUP_KEEP: i32 = 7;
/// Base backups of a database with point-in-time recovery, daily at 03:00 UTC.
pub const DEFAULT_PITR_BASE_SCHEDULE: &str = "0 3 * * *";

pub struct CreateInput {
	pub name: String,
	pub engine: EngineKind,
	pub version: Option<String>,
	/// A server, or the pool of the environment.
	pub server: crate::placement::Where,
	pub public_port: Option<i32>,
	pub memory_limit_mb: Option<i32>,
	pub cpu_limit: Option<f64>,
	/// The project's first environment when `None`.
	pub environment_id: Option<EnvironmentId>,
}

/// Replaces every editable setting; omitted fields become null (`backup_keep`
/// falls back to its default).
pub struct SettingsInput {
	pub public_port: Option<i32>,
	pub memory_limit_mb: Option<i32>,
	pub cpu_limit: Option<f64>,
	pub backup_target_id: Option<BackupTargetId>,
	pub backup_schedule: Option<String>,
	pub backup_keep: Option<i32>,
	/// Postgres only; needs a backup target. Changing it recreates the container. `None` leaves
	/// it as it is.
	pub pitr_enabled: Option<bool>,
	/// 5-field UTC cron of the base backups. `None` leaves it as it is.
	pub pitr_base_schedule: Option<String>,
}

/// How to reach a database, password included. Only for callers who may
/// update it.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Connection {
	pub internal_url: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub public_url: Option<String>,
	/// Through the connection pooler, while pooling is on.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pooled_url: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pooled_public_url: Option<String>,
	pub username: String,
	pub password: String,
	pub database: String,
}

/// The non-secret half of [`Connection`].
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
	pub internal_host: String,
	pub port: u16,
	pub username: String,
	pub database: String,
	/// Host and published port, when a public port is set.
	pub public: Option<(String, u16)>,
	/// The pooler's host and port inside podkit, while pooling is on.
	pub pooled: Option<(String, u16)>,
}

/// A database with what a page about it shows. Carries no credentials.
#[derive(Debug, Clone)]
pub struct DatabaseDetail {
	pub database: Database,
	pub server_name: String,
	/// The newest lifecycle job, if any ever ran.
	pub job: Option<(JobId, JobStatus)>,
}

/// What the create form offers for one engine.
#[derive(Debug, Clone)]
pub struct EngineOption {
	pub kind: EngineKind,
	pub label: &'static str,
	pub default_version: &'static str,
	pub versions: &'static [&'static str],
}

#[must_use]
pub fn engine_options() -> Vec<EngineOption> {
	[
		(EngineKind::Postgres, "PostgreSQL"),
		(EngineKind::Mysql, "MySQL"),
		(EngineKind::Mongodb, "MongoDB"),
		(EngineKind::Redis, "Redis"),
	]
	.into_iter()
	.map(|(kind, label)| {
		let spec = engines::spec(kind.into());
		EngineOption {
			kind,
			label,
			default_version: spec.default_version(),
			versions: spec.versions,
		}
	})
	.collect()
}

#[allow(clippy::cast_possible_truncation)]
fn cpu_to_f32(cpu: Option<f64>) -> Option<f32> {
	cpu.map(|c| c as f32)
}

pub(crate) fn unique_conflict(e: sqlx::Error) -> ServerError {
	if db::is_unique_violation(&e, PORT_CONSTRAINT) {
		ServerError::Conflict("public port is already used on this server".to_string())
	} else if db::is_unique_violation(&e, NAME_CONSTRAINT) {
		ServerError::Conflict(
			"a database with this name already exists in this project".to_string(),
		)
	} else {
		e.into()
	}
}

/// The ingress ports belong to Traefik, so a database cannot publish them.
pub(super) fn validate_public_port(state: &AppState, port: Option<i32>) -> AppResult<()> {
	let Some(port) = port else {
		return Ok(());
	};
	let config = &state.config;
	if !(1024..=65535).contains(&port)
		|| port == i32::from(config.ingress_port)
		|| port == i32::from(config.https_port)
	{
		return Err(ServerError::Validation(format!(
			"public_port must be between 1024 and 65535 and not {} or {}, which the ingress uses",
			config.ingress_port, config.https_port
		)));
	}
	Ok(())
}

/// How many upcoming runs the schedule preview lists.
pub const PREVIEW_RUNS: usize = 3;

/// The first `count` occurrences of a backup schedule, for the preview under the field.
///
/// # Errors
/// The parser's message when `schedule` is not a valid 5-field cron expression.
pub fn upcoming_runs(schedule: &str, count: usize) -> Result<Vec<OffsetDateTime>, String> {
	backups::parse_schedule(schedule)?;
	let mut runs = Vec::with_capacity(count);
	let mut after = OffsetDateTime::now_utc();
	for _ in 0..count {
		let next = backups::next_run(schedule, after)?;
		runs.push(next);
		after = next;
	}
	Ok(runs)
}

fn credentials_of(s: &AppState, database: &Database) -> AppResult<Credentials> {
	databases::decrypt_credentials(&s.secrets, database).map_err(|e| {
		tracing::error!(database = database.id.0, "{e}");
		ServerError::Internal
	})
}

/// An application that holds a database's address in one of its variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consumer {
	pub app: ApplicationId,
	pub name: String,
	/// The names of the variables that point at the database.
	pub keys: Vec<String>,
	/// One of them goes through the connection pooler.
	pub pooled: bool,
}

/// The applications of the database's environment whose own variables refer to it or hold a
/// URL of it, by name. It is the same test as the canvas's variable link. The values are read
/// here and never leave the function. Needs `read database`, `read application` and
/// `read env_var`.
///
/// # Errors
/// `Forbidden`, `DatabaseNotFound` for another team's, or the database failing.
pub async fn consumers(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Vec<Consumer>> {
	let (_, holders) = holders(s, user, team, project, id).await?;
	Ok(holders.into_iter().map(|(consumer, _)| consumer).collect())
}

/// The consumers that refer to the database and whose last successful deploy did not get what
/// the reference resolves to now: a redeploy is what brings them up to date. One that was never
/// deployed is not among them. Needs what [`consumers`] needs.
///
/// # Errors
/// As [`consumers`].
pub async fn outdated_consumers(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Vec<Consumer>> {
	let (database, holders) = holders(s, user, team, project, id).await?;
	let mut outdated = Vec::new();
	for (consumer, references) in holders {
		if references.is_empty() {
			continue;
		}
		let stale = resolve::outdated(
			s,
			database.project_id,
			database.environment_id,
			consumer.app,
			references,
		)
		.await?;
		if stale {
			outdated.push(consumer);
		}
	}
	Ok(outdated)
}

/// A consumer with those of its variables that refer to the database, decrypted.
type Holder = (Consumer, Vec<(String, String)>);

async fn holders(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<(Database, Vec<Holder>)> {
	for resource in [Resource::Database, Resource::Application, Resource::EnvVar] {
		authorize(&s.db, user, team, Action::Read, resource).await?;
	}
	let database = scope::database(&s.db, team, project, id).await?;
	let rows: Vec<(ApplicationId, String, String, Vec<u8>)> = sqlx::query_as(
		"SELECT a.id, a.name::TEXT, e.key::TEXT, e.value FROM applications a
		JOIN env_vars e ON e.application_id = a.id
		WHERE a.project_id = $1 AND a.environment_id = $2
		ORDER BY a.name, a.id, e.key",
	)
	.bind(database.project_id)
	.bind(database.environment_id)
	.fetch_all(&s.db)
	.await?;
	let marker = db_host_marker(database.id.0);
	let mut found: Vec<Holder> = Vec::new();
	for (app, name, key, value) in rows {
		let Ok(value) = s.secrets.decrypt(&value) else {
			continue;
		};
		let refers = resolve::refers_to_database(&value, &database.name);
		if !refers
			&& !value.contains(&marker)
			&& !value.contains(&super::pooler::host_marker(database.id.0))
		{
			continue;
		}
		if found.last().is_none_or(|(c, _)| c.app != app) {
			let consumer = Consumer {
				app,
				name,
				keys: Vec::new(),
				pooled: false,
			};
			found.push((consumer, Vec::new()));
		}
		if let Some((consumer, references)) = found.last_mut() {
			consumer.pooled |= super::pooler::uses_pooled_url(&value, &database);
			consumer.keys.push(key.clone());
			if refers {
				references.push((key, value));
			}
		}
	}
	Ok((database, found))
}

/// Queues `kind` for `database`.
async fn queue(s: &AppState, kind: JobKind, database: &Database) -> AppResult<()> {
	databases::enqueue(s, kind, database).await?;
	Ok(())
}

/// Queues `kind`; if that fails the row is marked failed, so it doesn't sit
/// in a state no job will ever move it out of.
async fn queue_or_fail(
	s: &AppState,
	kind: JobKind,
	database: &Database,
	message: &str,
) -> AppResult<()> {
	if let Err(e) = databases::enqueue(s, kind, database).await {
		if let Err(mark) =
			databases::set_status(&s.db, database.id, DatabaseStatus::Failed, Some(message)).await
		{
			tracing::warn!(
				database = database.id.0,
				"failed to mark unqueued database failed: {mark}"
			);
		}
		return Err(e);
	}
	Ok(())
}

/// The servers the team may place on (its own and lent ones, not draining), for the create form's
/// server select; needs `create database`.
pub async fn servers_for_create(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<Server>> {
	authorize(db, user, team, Action::Create, Resource::Database).await?;
	crate::moves::open_servers(db, servers::list_placeable(db, team).await?).await
}

/// The team's backup targets as (id, name), for the settings form; needs
/// `update database`. Nothing else about a target leaves here.
pub async fn backup_targets(
	db: &PgPool,
	user: UserId,
	team: TeamId,
) -> AppResult<Vec<(BackupTargetId, String)>> {
	authorize(db, user, team, Action::Update, Resource::Database).await?;
	Ok(backups::targets::list_for_team(db, team)
		.await?
		.into_iter()
		.map(|t| (t.id, t.name))
		.collect())
}

/// Creates a database row and queues its first provision. Caller must hold
/// `create database` on the team.
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	mut body: CreateInput,
) -> AppResult<Database> {
	authorize(&s.db, user, team, Action::Create, Resource::Database).await?;
	scope::project(&s.db, team, project).await?;
	crate::applications::service::validate_limits(body.memory_limit_mb, body.cpu_limit)?;
	crate::quotas::required::required(&s.db, team)
		.await?
		.fill(&mut body.memory_limit_mb, &mut body.cpu_limit);
	let environment =
		environments::service::resolve(&s.db, team, project, body.environment_id).await?;
	let placed = crate::placement::service::resolve(
		&s.db,
		team,
		environment,
		body.server,
		crate::placement::service::need(body.memory_limit_mb, body.cpu_limit),
	)
	.await?;
	let server = placed.server.clone();

	crate::validate::text("name", body.name.trim(), 60)?;
	// A `${{db.<name>.url}}` reference ends at the braces.
	if body.name.contains(['{', '}']) {
		return Err(ServerError::Validation(
			"name must not contain { or }.".to_owned(),
		));
	}
	let version = engines::spec(body.engine.into()).resolve_version(body.version.as_deref())?;
	validate_public_port(s, body.public_port)?;
	let quota_needs = crate::quotas::service::reserved(
		crate::quotas::QuotaKind::Databases,
		body.memory_limit_mb,
		body.cpu_limit,
		false,
	);
	crate::quotas::service::check_create(s, team, "database", &quota_needs).await?;

	let credentials = serde_json::to_string(&Credentials::generate()).map_err(|e| {
		tracing::error!("failed to encode database credentials: {e}");
		ServerError::Internal
	})?;
	let credentials = s
		.secrets
		.encrypt(&credentials)
		.map_err(|e| ServerError::Validation(format!("failed to encrypt credentials: {e}")))?;

	let cleared = check_port(s, team, None, (None, body.public_port)).await?;
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	crate::quotas::service::lock_and_check(s, &mut tx, team, &quota_needs).await?;
	let database = databases::insert(
		&mut *tx,
		NewDatabase {
			cleared,
			id: DatabaseId::generate(),
			project_id: project,
			environment_id: environment,
			server_id: server.id,
			name: body.name,
			engine: body.engine,
			version: version.to_owned(),
			credentials,
			public_port: body.public_port,
			memory_limit_mb: body.memory_limit_mb,
			cpu_limit: cpu_to_f32(body.cpu_limit),
		},
	)
	.await
	.map_err(unique_conflict)?;
	tx.commit().await?;
	crate::placement::service::remember(
		&s.db,
		crate::placement::service::Kind::Database,
		database.id.0,
		&placed,
	)
	.await?;

	queue_or_fail(
		s,
		JobKind::DatabaseProvision,
		&database,
		"failed to queue provision job",
	)
	.await?;
	audit::log(
		&s.db,
		user,
		team,
		"database.create",
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new()
			.set("name", database.name.clone())
			.set("engine", format!("{:?}", database.engine).to_lowercase())
			.set("version", database.version.clone())
			.set("server_id", server.id.0)
			.set("public_port", database.public_port)
			.secret("password"),
	)
	.await;
	Ok(database)
}

/// Lists the databases of one environment of a project, the first when
/// `environment` is `None`; needs `read database`.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<Vec<Database>> {
	authorize(db, user, team, Action::Read, Resource::Database).await?;
	scope::project(db, team, project).await?;
	let environment = environments::service::resolve(db, team, project, environment).await?;
	Ok(databases::list_by_environment(db, environment).await?)
}

/// One database without its credentials; needs `read database`.
pub async fn find(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Database> {
	authorize(db, user, team, Action::Read, Resource::Database).await?;
	scope::database(db, team, project, id).await
}

/// One database with its server and newest lifecycle job; needs
/// `read database`.
pub async fn detail(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<DatabaseDetail> {
	let database = find(db, user, team, project, id).await?;
	let server = scope::resource_server(db, team, database.server_id).await?;
	let job = jobs::latest_for_database(db, database.id.0).await?;
	Ok(DatabaseDetail {
		database,
		server_name: server.name,
		job: job.map(|j| (j.id, j.status)),
	})
}

/// The newest lifecycle job of a database, whose log the page streams;
/// needs `read database`.
pub async fn latest_job(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Option<JobId>> {
	let database = find(db, user, team, project, id).await?;
	Ok(jobs::latest_for_database(db, database.id.0)
		.await?
		.map(|j| j.id))
}

fn connection_of(
	database: &Database,
	server: &Server,
	credentials: Credentials,
	pooler: Option<&Pooler>,
) -> (Connection, ConnectionInfo) {
	let engine = engines::spec(database.engine());
	let host = databases::internal_host(database.id);
	let public_port = database
		.public_port
		.and_then(|port| u16::try_from(port).ok());
	let pooled_at = pooler.map(|_| (pooler::internal_host(database.id), pooler::PORT));
	let pooled_public = pooler
		.and_then(|p| p.public_port)
		.and_then(|port| u16::try_from(port).ok());
	let connection = Connection {
		pooled_url: pooled_at
			.as_ref()
			.map(|(host, port)| pooler::url(host, *port, &credentials)),
		pooled_public_url: pooled_public
			.map(|port| pooler::url(&server.hostname, port, &credentials)),
		internal_url: engine.url(&host, engine.port, &credentials),
		public_url: public_port.map(|port| engine.url(&server.hostname, port, &credentials)),
		username: credentials.username.clone(),
		password: credentials.password,
		database: credentials.database.clone(),
	};
	let info = ConnectionInfo {
		internal_host: host,
		port: engine.port,
		username: credentials.username,
		database: credentials.database,
		public: public_port.map(|port| (server.hostname.clone(), port)),
		pooled: pooled_at,
	};
	(connection, info)
}

/// One database; the connection details, password included, only for
/// callers who also hold `update database`.
pub async fn get_with_connection(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<(Database, Option<Connection>)> {
	let database = find(&s.db, user, team, project, id).await?;
	match authorize(&s.db, user, team, Action::Update, Resource::Database).await {
		Ok(()) => {
			let server = scope::resource_server(&s.db, team, database.server_id).await?;
			let credentials = credentials_of(s, &database)?;
			let pooler = pooler::enabled(&s.db, database.id).await?;
			let (connection, _) = connection_of(&database, &server, credentials, pooler.as_ref());
			Ok((database, Some(connection)))
		}
		Err(ServerError::Forbidden | ServerError::TeamSuspended) => Ok((database, None)),
		Err(e) => Err(e),
	}
}

/// What the connection panel shows without a click: host, port, user and
/// database, never the password. `None` for callers without
/// `update database`, who see no connection details at all.
pub async fn connection_info(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Option<ConnectionInfo>> {
	match get_with_connection(s, user, team, project, id).await? {
		(_, None) => Ok(None),
		(database, Some(_)) => {
			let server = scope::resource_server(&s.db, team, database.server_id).await?;
			let credentials = credentials_of(s, &database)?;
			let pooler = pooler::enabled(&s.db, database.id).await?;
			Ok(Some(
				connection_of(&database, &server, credentials, pooler.as_ref()).1,
			))
		}
	}
}

/// The password and URLs of one database. Needs `read database` and
/// `update database`, exactly like the JSON API's `connection`.
pub async fn reveal(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Connection> {
	match get_with_connection(s, user, team, project, id).await? {
		(database, Some(connection)) => {
			// The password is not written down, only that it was shown.
			audit::log(
				&s.db,
				user,
				team,
				"database.reveal",
				Target::new("database", database.id)
					.named(&database.name)
					.in_project(project),
				Diff::new().secret("password"),
			)
			.await;
			Ok(connection)
		}
		(_, None) => Err(ServerError::Forbidden),
	}
}

/// Checks `schedule` for the settings form's inline message and returns its next
/// three runs; needs `update database` on a database of the team.
pub async fn preview_schedule(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	schedule: &str,
) -> AppResult<Result<Vec<OffsetDateTime>, String>> {
	authorize(db, user, team, Action::Update, Resource::Database).await?;
	scope::database(db, team, project, id).await?;
	Ok(upcoming_runs(schedule, PREVIEW_RUNS))
}

/// The base backup schedule to store, after checking that point-in-time recovery, when it is
/// to be on, can work: Postgres, with a backup target. `enabled` is what the database will have.
fn validate_pitr(database: &Database, body: &SettingsInput, enabled: bool) -> AppResult<String> {
	let schedule = body
		.pitr_base_schedule
		.clone()
		.unwrap_or_else(|| database.pitr_base_schedule.clone());
	backups::parse_schedule(&schedule)
		.map_err(|e| ServerError::Validation(format!("invalid pitr_base_schedule: {e}")))?;
	if enabled && database.pitr_enabled && database.backup_target_id != body.backup_target_id {
		return Err(ServerError::Validation(
			"turn point-in-time recovery off before changing the backup target: its archive is in the old one"
				.to_owned(),
		));
	}
	if enabled {
		if !engines::supports_pitr(database.engine()) {
			return Err(ServerError::Validation(
				"point-in-time recovery is for Postgres only".to_owned(),
			));
		}
		if body.backup_target_id.is_none() {
			return Err(ServerError::Validation(
				"point-in-time recovery needs a backup target".to_owned(),
			));
		}
	}
	Ok(schedule)
}

/// The policy rules on publishing a database, or its pooler, on a port of the server: a port
/// that is new, not one it already has.
pub(super) async fn check_port(
	s: &AppState,
	team: TeamId,
	database: Option<DatabaseId>,
	(was, port): (Option<i32>, Option<i32>),
) -> AppResult<crate::policies::Cleared> {
	let fact = port
		.filter(|_| port != was)
		.map(|p| crate::policies::Fact::DatabasePort(p.into()));
	let resource =
		database.map(|id| crate::policies::Resource::new(crate::policies::Kind::Database, id.0));
	crate::policies::check(&s.db, team, resource, fact.as_slice()).await
}

/// Replaces the database's settings. A changed public port or resource limit
/// reprovisions the container; the flag says whether it was queued. Caller
/// must hold `update database`.
#[allow(
	clippy::too_many_lines,
	reason = "the audit diff lists each field that can change"
)]
pub async fn update_settings(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	mut body: SettingsInput,
) -> AppResult<(Database, bool)> {
	authorize(&s.db, user, team, Action::Update, Resource::Database).await?;
	let database = scope::database(&s.db, team, project, id).await?;
	databases::upgrade::refuse_during(&s.db, database.id).await?;
	crate::applications::service::validate_limits(body.memory_limit_mb, body.cpu_limit)?;
	crate::quotas::required::required(&s.db, team).await?.keep(
		"database",
		(database.memory_limit_mb, database.cpu_limit),
		&mut body.memory_limit_mb,
		&mut body.cpu_limit,
	)?;

	let quota_needs = crate::quotas::service::growth(
		(database.memory_limit_mb, database.cpu_limit.map(f64::from)),
		(body.memory_limit_mb, body.cpu_limit),
		1,
	);
	crate::quotas::service::check_reserved(s, team, &quota_needs).await?;
	validate_public_port(s, body.public_port)?;
	let backup_keep = body.backup_keep.unwrap_or(DEFAULT_BACKUP_KEEP);
	if !(1..=365).contains(&backup_keep) {
		return Err(ServerError::Validation(
			"backup_keep must be between 1 and 365".to_string(),
		));
	}
	if let Some(target) = body.backup_target_id {
		scope::backup_target(&s.db, team, target).await?;
	}
	let pitr_enabled = body.pitr_enabled.unwrap_or(database.pitr_enabled);
	let pitr_base_schedule = validate_pitr(&database, &body, pitr_enabled)?;
	let backup_next_run_at = match body.backup_schedule.as_deref() {
		Some(schedule) => {
			backups::parse_schedule(schedule)
				.map_err(|e| ServerError::Validation(format!("invalid backup_schedule: {e}")))?;
			Some(
				backups::next_run(schedule, OffsetDateTime::now_utc()).map_err(|e| {
					ServerError::Validation(format!("invalid backup_schedule: {e}"))
				})?,
			)
		}
		None => None,
	};

	let cpu_limit = cpu_to_f32(body.cpu_limit);
	let reprovision = database.public_port != body.public_port
		|| database.memory_limit_mb != body.memory_limit_mb
		|| database.cpu_limit != cpu_limit
		|| database.pitr_enabled != pitr_enabled;

	let cleared = check_port(
		s,
		team,
		Some(database.id),
		(database.public_port, body.public_port),
	)
	.await?;
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	crate::quotas::service::lock_and_check(s, &mut tx, team, &quota_needs).await?;
	let updated = databases::update_settings(
		&mut *tx,
		database.id,
		SettingsUpdate {
			cleared,
			public_port: body.public_port,
			memory_limit_mb: body.memory_limit_mb,
			cpu_limit,
			backup_target_id: body.backup_target_id,
			backup_schedule: body.backup_schedule,
			backup_keep,
			backup_next_run_at,
			pitr_enabled,
			pitr_base_schedule,
		},
	)
	.await
	.map_err(unique_conflict)?;
	tx.commit().await?;

	if database.pitr_enabled != updated.pitr_enabled {
		// A base backup from before it was off does not reach the WAL since it came on again.
		sqlx::query(
			"UPDATE databases SET pitr_enabled_at = CASE WHEN $2 THEN NOW() END WHERE id = $1",
		)
		.bind(updated.id)
		.bind(updated.pitr_enabled)
		.execute(&s.db)
		.await?;
	}
	if reprovision {
		queue(s, JobKind::DatabaseProvision, &updated).await?;
	}
	audit::log(
		&s.db,
		user,
		team,
		"database.update",
		Target::new("database", updated.id)
			.named(&updated.name)
			.in_project(project),
		Diff::new()
			.changed("public_port", database.public_port, updated.public_port)
			.changed(
				"memory_limit_mb",
				database.memory_limit_mb,
				updated.memory_limit_mb,
			)
			.changed("cpu_limit", database.cpu_limit, updated.cpu_limit)
			.changed(
				"backup_target_id",
				database.backup_target_id.map(|t| t.0),
				updated.backup_target_id.map(|t| t.0),
			)
			.changed(
				"backup_schedule",
				database.backup_schedule.clone(),
				updated.backup_schedule.clone(),
			)
			.changed("backup_keep", database.backup_keep, updated.backup_keep)
			.changed("pitr_enabled", database.pitr_enabled, updated.pitr_enabled)
			.changed(
				"pitr_base_schedule",
				database.pitr_base_schedule.clone(),
				updated.pitr_base_schedule.clone(),
			)
			.set("reprovisioned", reprovision),
	)
	.await;
	Ok((updated, reprovision))
}

async fn lifecycle(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	kind: JobKind,
	action: &str,
) -> AppResult<Database> {
	authorize(&s.db, user, team, Action::Update, Resource::Database).await?;
	let database = scope::database(&s.db, team, project, id).await?;
	databases::upgrade::refuse_during(&s.db, database.id).await?;
	if matches!(kind, JobKind::DatabaseStart) {
		crate::quotas::service::check_deploy(s, team, "database").await?;
	}
	queue(s, kind, &database).await?;
	audit::log(
		&s.db,
		user,
		team,
		action,
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new(),
	)
	.await;
	Ok(database)
}

/// Starts the stopped container. Caller must hold `update database`.
pub async fn start(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Database> {
	lifecycle(
		s,
		user,
		team,
		project,
		id,
		JobKind::DatabaseStart,
		"database.start",
	)
	.await
}

/// Stops the container; the agent will not restart it. Caller must hold
/// `update database`.
pub async fn stop(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Database> {
	lifecycle(
		s,
		user,
		team,
		project,
		id,
		JobKind::DatabaseStop,
		"database.stop",
	)
	.await
}

/// Recreates the container from the stored settings, keeping its data.
/// Caller must hold `update database`.
pub async fn restart(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Database> {
	lifecycle(
		s,
		user,
		team,
		project,
		id,
		JobKind::DatabaseProvision,
		"database.restart",
	)
	.await
}

/// What a delete did to the database.
pub struct Removed {
	/// The row as the delete left it: `deleting`, and gone when `left_on` is set.
	pub database: Database,
	/// The server whose containers and volumes were not removed, for a forced delete.
	pub left_on: Option<String>,
}

/// Marks the database `deleting` and queues the removal of its containers;
/// `purge_data` also deletes the data volume. The row disappears when the job
/// finishes. With `force` (the database's name, typed exactly) and a server that does not
/// answer at this moment, the row goes at once and the containers and volumes stay where they
/// are: the removal job could only fail. A server that answers is treated as usual. Caller must
/// hold `delete database`.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	purge_data: bool,
	force: Option<&str>,
) -> AppResult<Removed> {
	authorize(&s.db, user, team, Action::Delete, Resource::Database).await?;
	let mut database = scope::database(&s.db, team, project, id).await?;
	let left_on = crate::applications::service::forced_on_dead_server(
		s,
		team,
		database.server_id,
		force,
		&database.name,
		"database's name",
	)
	.await?;
	if left_on.is_none() {
		databases::upgrade::refuse_during(&s.db, database.id).await?;
	}

	databases::set_status(&s.db, database.id, DatabaseStatus::Deleting, None).await?;
	database.status = DatabaseStatus::Deleting;
	database.status_message = None;

	let mut diff = Diff::new()
		.set("name", database.name.clone())
		.set("purge_data", purge_data);
	if let Some(server) = &left_on {
		jobs::worker::cancel_active(s, LockKey::Database(database.id)).await?;
		databases::delete(&s.db, database.id).await?;
		diff = diff
			.set("containers_removed", false)
			.set("server", server.clone());
	} else {
		let kind = if purge_data {
			JobKind::DatabasePurge
		} else {
			JobKind::DatabaseRemove
		};
		queue_or_fail(s, kind, &database, "failed to queue remove job").await?;
	}
	audit::log(
		&s.db,
		user,
		team,
		"database.delete",
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		diff,
	)
	.await;
	Ok(Removed { database, left_on })
}

/// The container's log from its agent. `tail` is capped at 5000 lines.
/// Needs `read database`; the database must be running.
pub async fn container_logs(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	tail: u32,
	follow: bool,
) -> AppResult<BoxStream<'static, Result<proto::Event, FleetError>>> {
	let database = find(&s.db, user, team, project, id).await?;
	let Some(container_id) = database.container_id.as_deref() else {
		return Err(ServerError::Validation(
			"database is not running".to_string(),
		));
	};

	let server = scope::resource_server(&s.db, team, database.server_id).await?;
	let client = s.agents.client(s, &server).await?;
	let path = format!(
		"/v1/containers/{container_id}/logs?tail={}&follow={follow}",
		tail.min(MAX_TAIL)
	);
	Ok(client.stream(Method::GET, &path, None::<&()>).await?)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::tests::{call, db_test, state, user_with_team};

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn consumers_are_the_applications_of_the_environment_that_hold_its_address(db: PgPool) {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let base = format!("/api/v1/teams/{team}/projects");
		let (_, project) = call(
			&app,
			"POST",
			&base,
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		let project = project["id"].as_i64().unwrap();
		let server: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1")
			.bind(team)
			.fetch_one(&db)
			.await
			.unwrap();
		let mut databases = Vec::new();
		for name in ["pg", "other"] {
			let (s, body) = call(
				&app,
				"POST",
				&format!("{base}/{project}/databases"),
				Some(&token),
				Some(json!({ "name": name, "engine": "postgres", "server_id": server })),
			)
			.await;
			assert!(s.is_success(), "{body}");
			databases.push(body["id"].as_i64().unwrap());
		}
		let url = |database: i64| format!("postgres://u:p@podkit-db-{database}:5432/app");
		for (name, vars) in [
			(
				"api",
				vec![("URL", url(databases[0])), ("REPLICA", url(databases[0]))],
			),
			("worker", vec![("URL", url(databases[1]))]),
			("jobs", vec![("URL", "${{db.pg.url}}".to_owned())]),
			("web", vec![("URL", "https://example.com".to_owned())]),
		] {
			let (s, created) = call(
				&app,
				"POST",
				&format!("{base}/{project}/applications"),
				Some(&token),
				Some(json!({ "name": name, "slug": name, "server_id": server, "image": "nginx:1.27", "container_port": 80 })),
			)
			.await;
			assert!(s.is_success(), "{created}");
			let id = created["id"].as_i64().unwrap();
			for (key, value) in vars {
				let (s, body) = call(
					&app,
					"POST",
					&format!("{base}/{project}/applications/{id}/env-vars"),
					Some(&token),
					Some(json!({ "key": key, "value": value })),
				)
				.await;
				assert!(s.is_success(), "{body}");
			}
		}
		let user: i64 = sqlx::query_scalar("SELECT user_id FROM team_members WHERE team_id = $1")
			.bind(team)
			.fetch_one(&db)
			.await
			.unwrap();

		let found = consumers(
			&state,
			UserId(user),
			TeamId(team),
			ProjectId(project),
			DatabaseId(databases[0]),
		)
		.await
		.unwrap();
		assert_eq!(
			found
				.iter()
				.map(|c| (c.name.as_str(), c.keys.clone()))
				.collect::<Vec<_>>(),
			[
				("api", vec!["REPLICA".to_owned(), "URL".to_owned()]),
				("jobs", vec!["URL".to_owned()]),
			]
		);
	}
}
