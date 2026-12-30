//! Connection pooling: one `PgBouncer` container beside a Postgres database.
//!
//! The row in `database_poolers` is what should be; [`converge`] makes the server match it, and
//! the status sync calls it again for whatever a crash or a failed call left behind. The
//! container exists exactly while pooling is on and the database runs. `PgBouncer` holds one
//! password, that of the lookup role ([`agent`-side](proto::PoolerAuth)); a client's own SCRAM
//! exchange is passed through to Postgres, so a password change needs no restart.

use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt;
use proto::{
	ContainerInfo, ContainerOptions, ContainerState, DeploySpec, Event, FileMount, NetworkAttach,
	PoolerAuth, PoolerAuthResult, PublishedPort, Source, Strategy,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use super::{Credentials, Database, DatabaseStatus, engines};
use crate::agents::AgentClient;
use crate::agents::Launch;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{DatabaseId, ProjectId, ServerId, TeamId, UserId};
use crate::jobs::{JobFailure, JobKind, LockKey};
use crate::servers::{self, Server};
use crate::shared_env::resolve;
use crate::state::AppState;
use crate::{databases, scope};

/// `PgBouncer` 1.26.2 (ISC licence), from `CloudNativePG`'s image build (Apache-2.0), by the digest
/// of its multi-arch index.
pub const IMAGE: &str = "ghcr.io/cloudnative-pg/pgbouncer@sha256:8de393efefa500815547af9008474a8af5ae7b1d50ef2197a027443c345d7b28";
/// Where the pooler listens inside its container.
pub const PORT: u16 = 6432;
/// What a pooler reserves of the team's quota, and the limit its container runs under.
pub const MEMORY_MB: i32 = 64;
/// See [`MEMORY_MB`].
pub const CPU: f32 = 0.25;
pub const DEFAULT_POOL_SIZE: i32 = 20;
pub const DEFAULT_MAX_CLIENT_CONN: i32 = 200;
/// Server connections the pool never takes: for migrations, backups, statistics, the terminal
/// and Postgres' own reserved slots.
const RESERVED_CONNECTIONS: i32 = 10;
/// The image's default, used until the server has been asked.
const DEFAULT_MAX_CONNECTIONS: i32 = 100;
const CLIENTS_PER_CONNECTION: i32 = 50;
const MAX_CLIENTS: i32 = 10_000;
/// The agent waits up to a minute for a starting server before it runs the SQL.
const AUTH_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum PoolMode {
	#[default]
	Transaction,
	Session,
}

impl PoolMode {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Transaction => "transaction",
			Self::Session => "session",
		}
	}
}

/// Row of `database_poolers`.
#[derive(Clone, sqlx::FromRow)]
pub struct Pooler {
	pub database_id: DatabaseId,
	pub enabled: bool,
	pub mode: PoolMode,
	pub pool_size: i32,
	pub max_client_conn: i32,
	pub public_port: Option<i32>,
	/// age-encrypted password of the lookup role.
	pub password: Vec<u8>,
	pub max_connections: Option<i32>,
	pub container_id: Option<String>,
	pub status_message: Option<String>,
}

/// The settings the API and the pages show; no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct PoolerView {
	pub mode: PoolMode,
	pub pool_size: i32,
	pub max_client_conn: i32,
	pub public_port: Option<i32>,
	pub container_id: Option<String>,
	pub status_message: Option<String>,
	/// The largest `pool_size` and `max_client_conn` accepted.
	pub max_pool_size: i32,
	pub max_client_conn_ceiling: i32,
}

impl From<&Pooler> for PoolerView {
	fn from(p: &Pooler) -> Self {
		let (max_pool_size, max_client_conn_ceiling) = ceilings(p.max_connections);
		Self {
			mode: p.mode,
			pool_size: p.pool_size,
			max_client_conn: p.max_client_conn,
			public_port: p.public_port,
			container_id: p.container_id.clone(),
			status_message: p.status_message.clone(),
			max_pool_size,
			max_client_conn_ceiling,
		}
	}
}

/// What a `PUT` sets; a field left out takes its default.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct PoolerInput {
	#[serde(default)]
	pub mode: PoolMode,
	pub pool_size: Option<i32>,
	pub max_client_conn: Option<i32>,
	pub public_port: Option<i32>,
}

/// The largest pool size and client count for a server with `max_connections`.
#[must_use]
pub fn ceilings(max_connections: Option<i32>) -> (i32, i32) {
	let max = max_connections.unwrap_or(DEFAULT_MAX_CONNECTIONS);
	(
		(max - RESERVED_CONNECTIONS).max(1),
		max.saturating_mul(CLIENTS_PER_CONNECTION)
			.clamp(1, MAX_CLIENTS),
	)
}

/// The name a pooler's container answers to on its environment's network.
#[must_use]
pub fn internal_host(id: DatabaseId) -> String {
	format!("podkit-pooler-{id}")
}

/// What a value holding a literal pooled URL of database `id` contains.
#[must_use]
pub fn host_marker(id: i64) -> String {
	format!("@podkit-pooler-{id}:")
}

/// The connection string through the pool.
#[must_use]
pub fn url(host: &str, port: u16, credentials: &Credentials) -> String {
	engines::spec(proto::Engine::Postgres).url(host, port, credentials)
}

fn service(id: DatabaseId) -> String {
	format!("pooler-{id}")
}

/// # Errors
/// The database fails.
pub async fn find(db: &PgPool, id: DatabaseId) -> Result<Option<Pooler>, sqlx::Error> {
	sqlx::query_as("SELECT * FROM database_poolers WHERE database_id = $1")
		.bind(id)
		.fetch_optional(db)
		.await
}

/// The pooler of a database that has pooling on.
///
/// # Errors
/// The database fails.
pub async fn enabled(db: &PgPool, id: DatabaseId) -> Result<Option<Pooler>, sqlx::Error> {
	Ok(find(db, id).await?.filter(|p| p.enabled))
}

/// Those of `ids` that have pooling on.
///
/// # Errors
/// The database fails.
pub async fn pooled(db: &PgPool, ids: &[i64]) -> Result<Vec<i64>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT database_id FROM database_poolers WHERE enabled AND database_id = ANY($1)",
	)
	.bind(ids)
	.fetch_all(db)
	.await
}

/// `PgBouncer`'s configuration. It holds no password.
#[must_use]
pub fn config(database: DatabaseId, pooler: &Pooler) -> String {
	let (max_pool_size, _) = ceilings(pooler.max_connections);
	let host = databases::internal_host(database);
	let port = engines::spec(proto::Engine::Postgres).port;
	format!(
		"[databases]
* = host={host} port={port} auth_user={role}

[pgbouncer]
listen_addr = *
listen_port = {PORT}
unix_socket_dir =
auth_type = scram-sha-256
auth_file = /etc/pgbouncer/userlist.txt
auth_query = SELECT username, password FROM {role}.lookup($1)
auth_dbname = postgres
pool_mode = {mode}
default_pool_size = {pool_size}
max_db_connections = {max_pool_size}
max_client_conn = {max_client_conn}
max_prepared_statements = 200
ignore_startup_parameters = extra_float_digits
",
		role = proto::POOLER_ROLE,
		mode = pooler.mode.as_str(),
		pool_size = pooler.pool_size.min(max_pool_size),
		max_client_conn = pooler.max_client_conn,
	)
}

async fn spec(
	s: &AppState,
	instance_id: i64,
	database: &Database,
	pooler: &Pooler,
	password: &str,
) -> Result<DeploySpec, sqlx::Error> {
	let network =
		crate::networks::ensure_environment(&s.db, database.environment_id, database.server_id)
			.await?;
	let host = internal_host(database.id);
	let ingress = servers::ingress_of(s, database.server_id).await?;
	Ok(DeploySpec {
		service: service(database.id),
		instance_id,
		source: Source::Image {
			reference: IMAGE.to_owned(),
			pull: true,
			auth: None,
		},
		env: Vec::new(),
		command: None,
		container_port: None,
		routing: None,
		network_aliases: vec![host.clone()],
		volumes: Vec::new(),
		published_ports: pooler
			.public_port
			.and_then(|p| u16::try_from(p).ok())
			.map(|p| PublishedPort::tcp(p, PORT))
			.into_iter()
			.collect(),
		memory_bytes: Some(i64::from(MEMORY_MB) * 1024 * 1024),
		cpu_cores: Some(f64::from(CPU)),
		strategy: Strategy::Recreate,
		ingress,
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: None,
		networks: Vec::new(),
		options: ContainerOptions {
			files: vec![
				FileMount {
					path: "/etc/pgbouncer/pgbouncer.ini".to_owned(),
					content: config(database.id, pooler),
				},
				FileMount {
					path: "/etc/pgbouncer/userlist.txt".to_owned(),
					content: format!("\"{}\" \"{password}\"\n", proto::POOLER_ROLE),
				},
			],
			..ContainerOptions::default()
		},
		attach: vec![NetworkAttach {
			name: network.podman_name,
			aliases: vec![host],
			internal: network.internal,
		}],
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		predeploy: None,
		ready: None,
	})
}

/// Refuses a server whose agent cannot make the lookup role.
async fn check_agent(client: &AgentClient, server: &Server) -> AppResult<()> {
	let health = client.health().await?;
	if health.features.iter().any(|f| f == proto::FEATURE_POOLER) {
		return Ok(());
	}
	Err(ServerError::Conflict(format!(
		"the agent on server {} (version {}) is too old for connection pooling: update podkit-agent",
		server.name, health.version
	)))
}

/// Makes or drops the lookup role in the database's running container.
async fn auth(
	client: &AgentClient,
	container: &str,
	request: &PoolerAuth,
) -> AppResult<PoolerAuthResult> {
	Ok(client
		.json_within(
			AUTH_TIMEOUT,
			Method::PUT,
			&format!("/v1/containers/{container}/pooler-auth"),
			Some(request),
		)
		.await?)
}

/// The container of a database that can be asked to run SQL.
fn running(database: &Database) -> Option<&str> {
	database
		.container_id
		.as_deref()
		.filter(|_| database.status == DatabaseStatus::Running)
}

fn lookup_password(s: &AppState, pooler: &Pooler) -> AppResult<String> {
	s.secrets.decrypt(&pooler.password).map_err(|e| {
		tracing::error!(database = pooler.database_id.0, "pooler password: {e}");
		ServerError::Internal
	})
}

fn owner(s: &AppState, database: &Database) -> AppResult<String> {
	databases::decrypt_credentials(&s.secrets, database)
		.map(|c| c.username)
		.map_err(|e| {
			tracing::error!(database = database.id.0, "{e}");
			ServerError::Internal
		})
}

async fn set_container(
	db: &PgPool,
	id: DatabaseId,
	container: Option<&str>,
	max_connections: Option<i32>,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE database_poolers SET container_id = $2,
			max_connections = COALESCE($3, max_connections), status_message = NULL, updated_at = NOW()
		WHERE database_id = $1",
	)
	.bind(id)
	.bind(container)
	.bind(max_connections)
	.execute(db)
	.await
	.map(|_| ())
}

/// Records why the pooler is not what its settings say.
pub(crate) async fn set_message(
	db: &PgPool,
	id: DatabaseId,
	message: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
	sqlx::query(
		"UPDATE database_poolers SET status_message = $2, updated_at = NOW() WHERE database_id = $1",
	)
	.bind(id)
	.bind(message)
	.execute(db)
	.await
}

/// Removes the pooler's containers from the database's server; harmless when there are none.
pub(crate) async fn remove_containers(client: &AgentClient, id: DatabaseId) -> AppResult<()> {
	Ok(client
		.send(Method::DELETE, &format!("/v1/services/{}", service(id)))
		.await?)
}

/// Makes the server match the pooler's row. Does nothing for a database without one. A failure
/// is also recorded on the row.
///
/// # Errors
/// What went wrong, in words the database's owner may see.
pub(crate) async fn converge(
	s: &AppState,
	instance_id: i64,
	id: DatabaseId,
	client: &AgentClient,
) -> AppResult<()> {
	let result = apply(s, instance_id, id, client).await;
	if let Err(e) = &result {
		set_message(&s.db, id, &e.to_string()).await?;
	}
	result
}

async fn apply(
	s: &AppState,
	instance_id: i64,
	id: DatabaseId,
	client: &AgentClient,
) -> AppResult<()> {
	let Some(pooler) = find(&s.db, id).await? else {
		return Ok(());
	};
	let Some(database) = databases::find_by_id(&s.db, id).await? else {
		return Ok(());
	};
	if !pooler.enabled {
		remove_containers(client, id).await?;
		if let Some(container) = running(&database) {
			let request = PoolerAuth {
				owner: owner(s, &database)?,
				password: None,
			};
			auth(client, container, &request).await?;
		}
		// Unless it was turned on again meanwhile.
		sqlx::query("DELETE FROM database_poolers WHERE database_id = $1 AND NOT enabled")
			.bind(id)
			.execute(&s.db)
			.await?;
		return Ok(());
	}
	match database.status {
		DatabaseStatus::Stopped => {
			remove_containers(client, id).await?;
			set_container(&s.db, id, None, None).await?;
		}
		DatabaseStatus::Running => {
			let Some(container) = running(&database) else {
				return Ok(());
			};
			let server = servers::find(&s.db, database.server_id)
				.await?
				.ok_or(ServerError::NotFound)?;
			check_agent(client, &server).await?;
			let password = lookup_password(s, &pooler)?;
			let request = PoolerAuth {
				owner: owner(s, &database)?,
				password: Some(password.clone()),
			};
			let answer = auth(client, container, &request).await?;
			let mut pooler = pooler;
			pooler.max_connections = i32::try_from(answer.max_connections).ok();
			deploy(s, instance_id, &database, &pooler, &password, client).await?;
		}
		DatabaseStatus::Pending
		| DatabaseStatus::Failed
		| DatabaseStatus::Deleting
		| DatabaseStatus::Upgrading => {}
	}
	Ok(())
}

async fn deploy(
	s: &AppState,
	instance_id: i64,
	database: &Database,
	pooler: &Pooler,
	password: &str,
	client: &AgentClient,
) -> AppResult<()> {
	let spec = spec(s, instance_id, database, pooler, password).await?;
	let team = crate::projects::team_of(&s.db, database.project_id)
		.await?
		.ok_or(ServerError::NotFound)?;
	// As the database's own container: what it last ran with is kept.
	let admitted = crate::quotas::guard::rerun(&s.db, team, &spec).await?;
	let mut events = client.deploy(admitted).await?;
	while let Some(event) = events.next().await {
		match event? {
			Event::Deployed { container_id, .. } => {
				crate::policies::ran(&s.db, &spec, None).await?;
				set_container(
					&s.db,
					database.id,
					Some(&container_id),
					pooler.max_connections,
				)
				.await?;
				return Ok(());
			}
			Event::Failed { message } => return Err(ServerError::Conflict(message)),
			_ => {}
		}
	}
	Err(ServerError::AgentUnavailable)
}

/// Queues [`converge`] for every pooler of `server` that does not match its row: one still to
/// be removed, one left running beside a stopped database, or one whose container is missing
/// or has been given up on. A failure is retried after ten minutes.
pub(crate) async fn reconcile(
	s: &AppState,
	server: ServerId,
	client: &AgentClient,
) -> AppResult<()> {
	let rows: Vec<(DatabaseId, bool, DatabaseStatus, Option<String>)> = sqlx::query_as(
		"SELECT d.id, p.enabled, d.status, p.container_id
		FROM database_poolers p JOIN databases d ON d.id = p.database_id
		WHERE d.server_id = $1 AND d.status <> 'deleting'
			AND (p.status_message IS NULL OR p.updated_at < NOW() - INTERVAL '10 minutes')
			AND NOT EXISTS (SELECT 1 FROM jobs j
				WHERE j.lock_key = 'db:' || d.id AND j.status IN ('queued', 'running'))",
	)
	.bind(server)
	.fetch_all(&s.db)
	.await?;
	if rows.is_empty() {
		return Ok(());
	}
	let containers: Vec<ContainerInfo> = client
		.json(
			Method::GET,
			"/v1/containers?prefix=podkit-pooler-",
			None::<&()>,
		)
		.await?;
	for (id, enabled, status, container) in rows {
		let alive = container.as_deref().is_some_and(|c| {
			containers.iter().any(|i| {
				i.id == c
					&& !(i.gave_up
						&& matches!(i.state, ContainerState::Exited | ContainerState::Dead))
			})
		});
		let wanted = !enabled
			|| match status {
				DatabaseStatus::Running => !alive,
				DatabaseStatus::Stopped => container.is_some(),
				_ => false,
			};
		if wanted {
			crate::jobs::enqueue(
				s,
				JobKind::DatabasePooler,
				server,
				id.0,
				LockKey::Database(id),
			)
			.await?;
		}
	}
	Ok(())
}

/// Turns pooling on for a copy of `source`, with its settings, its own password and no public
/// port. Does nothing when the source has pooling off.
///
/// # Errors
/// The database or the encryption fails.
pub(crate) async fn copy(
	conn: &mut PgConnection,
	s: &AppState,
	source: DatabaseId,
	copy: DatabaseId,
) -> AppResult<()> {
	let password = seal_password(s)?;
	sqlx::query(
		"INSERT INTO database_poolers (database_id, mode, pool_size, max_client_conn, password)
		SELECT $2, mode, pool_size, max_client_conn, $3 FROM database_poolers
		WHERE database_id = $1 AND enabled",
	)
	.bind(source)
	.bind(copy)
	.bind(password)
	.execute(conn)
	.await?;
	Ok(())
}

fn seal_password(s: &AppState) -> AppResult<Vec<u8>> {
	s.secrets.encrypt(&crypto::generate_token(24)).map_err(|e| {
		tracing::error!("failed to encrypt the pooler password: {e}");
		ServerError::Internal
	})
}

/// Whether `value` reaches `database` through its pooler: by reference or by address.
pub(super) fn uses_pooled_url(value: &str, database: &Database) -> bool {
	value.contains(&host_marker(database.id.0))
		|| resolve::refs(value).iter().any(|r| {
			r.scope == resolve::RefScope::Db
				&& r.name == database.name
				&& r.field == Some("pooled_url")
		})
}

/// The pooler's settings while pooling is on; needs `read database`.
///
/// # Errors
/// `Forbidden`, `DatabaseNotFound`, or the database failing.
pub async fn view(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Option<PoolerView>> {
	super::service::find(&s.db, user, team, project, id).await?;
	Ok(enabled(&s.db, id).await?.map(|p| PoolerView::from(&p)))
}

/// The applications of the database's environment whose own variables use its pooled URL, as
/// `name (KEY, ...)`.
async fn users_of_pooled_url(s: &AppState, database: &Database) -> AppResult<Vec<String>> {
	let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
		"SELECT a.name::TEXT, e.key::TEXT, e.value FROM applications a
		JOIN env_vars e ON e.application_id = a.id
		WHERE a.project_id = $1 AND a.environment_id = $2
		ORDER BY a.name, a.id, e.key",
	)
	.bind(database.project_id)
	.bind(database.environment_id)
	.fetch_all(&s.db)
	.await?;
	let mut found: Vec<(String, Vec<String>)> = Vec::new();
	for (app, key, value) in rows {
		let Ok(value) = s.secrets.decrypt(&value) else {
			continue;
		};
		if !uses_pooled_url(&value, database) {
			continue;
		}
		if found.last().is_none_or(|(name, _)| *name != app) {
			found.push((app, Vec::new()));
		}
		if let Some((_, keys)) = found.last_mut() {
			keys.push(key);
		}
	}
	Ok(found
		.into_iter()
		.map(|(app, keys)| format!("{app} ({})", keys.join(", ")))
		.collect())
}

/// The database a pooler setting is for, after `update database`.
async fn writable(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Database> {
	authorize(&s.db, user, team, Action::Update, Resource::Database).await?;
	let database = scope::database(&s.db, team, project, id).await?;
	if database.engine != databases::EngineKind::Postgres {
		return Err(ServerError::Validation(
			"connection pooling is for Postgres only".to_owned(),
		));
	}
	if database.status == DatabaseStatus::Deleting {
		return Err(ServerError::Conflict(
			"the database is being deleted".to_owned(),
		));
	}
	databases::upgrade::refuse_during(&s.db, database.id).await?;
	Ok(database)
}

/// Turns pooling on, or replaces its settings, and queues the container. A running database
/// gets its lookup role here, so that what Postgres refuses is answered to the caller.
/// Needs `update database`.
///
/// # Errors
/// `Validation` for another engine or a setting out of range; `Conflict` for an old agent, an
/// md5 password or a taken port; `QuotaExceeded`.
#[allow(
	clippy::too_many_lines,
	reason = "validation, the write and the audit of one setting, in order"
)]
pub async fn configure(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	input: PoolerInput,
) -> AppResult<PoolerView> {
	let database = writable(s, user, team, project, id).await?;
	super::service::validate_public_port(s, input.public_port)?;
	let existing = find(&s.db, id).await?;
	let was_enabled = existing.as_ref().is_some_and(|p| p.enabled);
	let published = existing
		.as_ref()
		.filter(|p| p.enabled)
		.and_then(|p| p.public_port);
	let _cleared =
		super::service::check_port(s, team, Some(id), (published, input.public_port)).await?;
	let needs = if was_enabled {
		Vec::new()
	} else {
		crate::quotas::service::growth((None, None), (Some(MEMORY_MB), Some(f64::from(CPU))), 1)
	};
	crate::quotas::service::check_reserved(s, team, &needs).await?;

	let server = scope::resource_server(&s.db, team, database.server_id).await?;
	let client = s.agents.client(s, &server).await?;
	check_agent(&client, &server).await?;
	let password = match &existing {
		Some(p) => p.password.clone(),
		None => seal_password(s)?,
	};
	let mut max_connections = existing.as_ref().and_then(|p| p.max_connections);
	if let Some(container) = running(&database) {
		let request = PoolerAuth {
			owner: owner(s, &database)?,
			password: Some(s.secrets.decrypt(&password).map_err(|e| {
				tracing::error!(database = id.0, "pooler password: {e}");
				ServerError::Internal
			})?),
		};
		max_connections =
			i32::try_from(auth(&client, container, &request).await?.max_connections).ok();
	}

	let (max_pool_size, max_clients) = ceilings(max_connections);
	let pool_size = input
		.pool_size
		.unwrap_or_else(|| DEFAULT_POOL_SIZE.min(max_pool_size));
	if !(1..=max_pool_size).contains(&pool_size) {
		return Err(ServerError::Validation(format!(
			"pool_size must be between 1 and {max_pool_size}: {RESERVED_CONNECTIONS} of the database's max_connections are kept for direct connections"
		)));
	}
	let max_client_conn = input
		.max_client_conn
		.unwrap_or_else(|| DEFAULT_MAX_CLIENT_CONN.min(max_clients));
	if !(1..=max_clients).contains(&max_client_conn) {
		return Err(ServerError::Validation(format!(
			"max_client_conn must be between 1 and {max_clients}"
		)));
	}

	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	crate::quotas::service::lock_and_check(s, &mut tx, team, &needs).await?;
	let pooler: Pooler = sqlx::query_as(
		"INSERT INTO database_poolers
			(database_id, mode, pool_size, max_client_conn, public_port, password, max_connections)
		VALUES ($1, $2, $3, $4, $5, $6, $7)
		ON CONFLICT (database_id) DO UPDATE SET enabled = TRUE, mode = $2, pool_size = $3,
			max_client_conn = $4, public_port = $5,
			max_connections = $7, status_message = NULL, updated_at = NOW()
		RETURNING *",
	)
	.bind(id)
	.bind(input.mode)
	.bind(pool_size)
	.bind(max_client_conn)
	.bind(input.public_port)
	.bind(password)
	.bind(max_connections)
	.fetch_one(&mut *tx)
	.await
	.map_err(super::service::unique_conflict)?;
	tx.commit().await?;

	databases::enqueue(s, JobKind::DatabasePooler, &database).await?;
	let old = existing.filter(|p| p.enabled);
	audit::log(
		&s.db,
		user,
		team,
		if was_enabled {
			"database.pooler.update"
		} else {
			"database.pooler.enable"
		},
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new()
			.changed(
				"mode",
				old.as_ref().map(|p| p.mode.as_str()),
				Some(pooler.mode.as_str()),
			)
			.changed(
				"pool_size",
				old.as_ref().map(|p| p.pool_size),
				Some(pooler.pool_size),
			)
			.changed(
				"max_client_conn",
				old.as_ref().map(|p| p.max_client_conn),
				Some(pooler.max_client_conn),
			)
			.changed(
				"public_port",
				old.as_ref().and_then(|p| p.public_port),
				pooler.public_port,
			),
	)
	.await;
	Ok(PoolerView::from(&pooler))
}

/// Turns pooling off and queues the removal of the container and the lookup role. Refused,
/// naming them, while applications use the pooled URL. Needs `update database`.
///
/// # Errors
/// `Conflict` while the pooled URL is in use.
pub async fn disable(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<()> {
	let database = writable(s, user, team, project, id).await?;
	if enabled(&s.db, id).await?.is_none() {
		return Ok(());
	}
	let users = users_of_pooled_url(s, &database).await?;
	if !users.is_empty() {
		// The names are for who may read applications and their variables.
		let mut names = true;
		for resource in [Resource::Application, Resource::EnvVar] {
			names &= authorize(&s.db, user, team, Action::Read, resource)
				.await
				.is_ok();
		}
		let who = if names {
			users.join("; ")
		} else {
			format!("{} application(s)", users.len())
		};
		return Err(ServerError::Conflict(format!(
			"the pooled URL is in use by {who}: point those variables at ${{{{db.{}.url}}}} first",
			database.name
		)));
	}
	sqlx::query(
		"UPDATE database_poolers SET enabled = FALSE, status_message = NULL, updated_at = NOW()
		WHERE database_id = $1",
	)
	.bind(id)
	.execute(&s.db)
	.await?;
	databases::enqueue(s, JobKind::DatabasePooler, &database).await?;
	audit::log(
		&s.db,
		user,
		team,
		"database.pooler.disable",
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new(),
	)
	.await;
	Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod live_tests;

/// Records on the pooler why its job did not succeed.
pub(crate) async fn job_failed(
	state: &AppState,
	id: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	set_message(&state.db, DatabaseId(id), failure.message("cancelled")).await?;
	Ok(())
}
