use super::{Deserialize, Engine, Serialize};

/// `PUT /v1/containers/{id}/pooler-auth` body, for a Postgres database container.
#[derive(Clone, Serialize, Deserialize)]
pub struct PoolerAuth {
	/// The database's own user: the one superuser the lookup answers for.
	pub owner: String,
	/// The password of the lookup role; `None` drops the role and its function.
	pub password: Option<String>,
}

impl std::fmt::Debug for PoolerAuth {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PoolerAuth")
			.field("owner", &self.owner)
			.field("password", &self.password.as_ref().map(|_| "<redacted>"))
			.finish()
	}
}

/// The answer to [`PoolerAuth`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolerAuthResult {
	/// The server's `max_connections`.
	pub max_connections: u32,
}

/// The login role a connection pooler looks passwords up with, and the schema of its function.
///
/// The role can do nothing beyond what every role can but call one `SECURITY DEFINER` function,
/// which answers with SCRAM verifiers only: an md5 hash logs in as it is, so it is never handed
/// out. It answers for no superuser except the database's own user, whose password the
/// applications already hold. Everything lives in the `postgres` database, which podkit's dumps
/// and restores leave alone.
pub const POOLER_ROLE: &str = "podkit_pooler";

fn literal(text: &str) -> String {
	format!("'{}'", text.replace('\'', "''"))
}

/// Makes or refreshes the role and its function; running it again changes nothing but the
/// password. Its last statement prints `max_connections|owner has an md5 password`.
#[must_use]
pub fn pooler_setup_sql(owner: &str, password: &str) -> String {
	let owner = literal(owner);
	let password = literal(password);
	format!(
		"SET search_path = pg_catalog, pg_temp;
SET log_statement = 'none';
SET log_min_duration_statement = -1;
SET log_min_error_statement = 'panic';
SET password_encryption = 'scram-sha-256';
DO $do$ BEGIN
	IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = '{POOLER_ROLE}') THEN
		CREATE ROLE {POOLER_ROLE};
	END IF;
END $do$;
ALTER ROLE {POOLER_ROLE} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD {password};
CREATE SCHEMA IF NOT EXISTS {POOLER_ROLE};
REVOKE ALL ON SCHEMA {POOLER_ROLE} FROM PUBLIC;
GRANT USAGE ON SCHEMA {POOLER_ROLE} TO {POOLER_ROLE};
CREATE OR REPLACE FUNCTION {POOLER_ROLE}.lookup(wanted text)
RETURNS TABLE (username text, password text)
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, pg_temp
AS $f$
	SELECT rolname::text, rolpassword::text FROM pg_catalog.pg_authid
	WHERE rolname = wanted AND rolcanlogin
		AND (NOT rolsuper OR rolname = {owner})
		AND rolpassword LIKE 'SCRAM-SHA-256$%'
		AND (rolvaliduntil IS NULL OR rolvaliduntil > pg_catalog.now())
$f$;
REVOKE ALL ON FUNCTION {POOLER_ROLE}.lookup(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION {POOLER_ROLE}.lookup(text) TO {POOLER_ROLE};
SELECT current_setting('max_connections'), EXISTS (
	SELECT 1 FROM pg_catalog.pg_authid WHERE rolname = {owner} AND rolpassword LIKE 'md5%');
"
	)
}

/// Drops the function and the role, if they exist.
#[must_use]
pub fn pooler_drop_sql() -> String {
	format!(
		"SET search_path = pg_catalog, pg_temp;
DROP SCHEMA IF EXISTS {POOLER_ROLE} CASCADE;
DROP ROLE IF EXISTS {POOLER_ROLE};
SELECT current_setting('max_connections'), false;
"
	)
}

/// `POST /v1/database-upgrades/probe` body: what to find out before an upgrade. Read-only.
#[derive(Clone, Serialize, Deserialize)]
pub struct UpgradeProbeRequest {
	/// The running database container.
	pub container: String,
	/// Its superuser.
	pub user: String,
	/// The superuser's password.
	pub password: String,
	/// The image the upgrade would move to.
	pub target_image: String,
}

impl std::fmt::Debug for UpgradeProbeRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("UpgradeProbeRequest")
			.field("container", &self.container)
			.field("user", &self.user)
			.field("target_image", &self.target_image)
			.finish_non_exhaustive()
	}
}

/// One database of the probed server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeDatabase {
	/// Its name.
	pub name: String,
	/// Its size on disk; 0 when it takes no connections.
	pub bytes: u64,
	/// Its character set.
	pub encoding: String,
	/// Its collation.
	pub collate: String,
	/// Whether `ALLOW_CONNECTIONS` is on.
	pub allow_connections: bool,
	/// The extensions created in it.
	#[serde(default)]
	pub extensions: Vec<String>,
}

/// The answer to [`UpgradeProbeRequest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeProbe {
	/// Every database but `template0`.
	pub databases: Vec<UpgradeDatabase>,
	/// The extensions the target image ships.
	pub target_extensions: Vec<String>,
	/// Free space where Podman keeps volumes, when it could be read.
	pub free_bytes: Option<u64>,
	/// The size of the write-ahead log.
	pub wal_bytes: u64,
	/// Client sessions, without the probe's own.
	pub connections: u64,
	/// Transactions prepared and not yet committed.
	pub prepared_transactions: u64,
	/// Replication slots.
	pub replication_slots: u64,
	/// Logical replication subscriptions.
	pub subscriptions: u64,
	/// Tablespaces other than the built-in ones.
	pub tablespaces: u64,
	/// Names of the settings changed with `ALTER SYSTEM`.
	pub system_settings: Vec<String>,
	/// `ALTER DATABASE .. SET` or `ALTER ROLE .. IN DATABASE .. SET` on `postgres` or
	/// `template1`, which a dump of all databases does not carry.
	pub maintenance_database_settings: u64,
}

/// The agent's answer when `new_volume` of an [`UpgradeRunRequest`] is already there. It
/// touched nothing.
pub const UPGRADE_TARGET_EXISTS: &str =
	"the volume of the new version exists already and may hold newer data: it was left as it is";

/// The agent's answer to `DELETE /v1/volumes/{name}?unless=..` when the database has served
/// from the volume in the way `unless` names. It deleted nothing.
pub const VOLUME_KEPT: &str = "the database has served from this volume: it was left on the server";

/// `GET /v1/database-upgrades/{database}?volume=..` response: what the server itself knows of a
/// database's data volumes, which a restored control plane cannot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DatabaseVolumes {
	/// The data volumes a server of the database was started on for clients, the latest last.
	pub served: Vec<String>,
	/// Whether the volume asked about is there.
	pub exists: bool,
}

/// `POST /v1/database-upgrades` body: copy `old_volume` into the new, empty `new_volume` of the
/// new major. The database's containers are stopped and removed first; the old volume is left
/// as it is. The answer is a stream ending in [`Event::Done`] once every row count and sequence
/// of the copy matches, or [`Event::Failed`].
#[derive(Clone, Serialize, Deserialize)]
pub struct UpgradeRunRequest {
	/// The database; its service is `db-{id}` and its volumes `podkit-db-{id}-…`.
	pub database_id: i64,
	/// The major the old data directory must be.
	pub from_major: u32,
	/// The image that runs the old data directory.
	pub old_image: String,
	/// The volume holding the old data directory.
	pub old_volume: String,
	/// Where the old image expects it.
	pub old_data_path: String,
	/// The image of the new major.
	pub new_image: String,
	/// The volume for the copy, which must not exist yet.
	pub new_volume: String,
	/// Where the new image expects it.
	pub new_data_path: String,
	/// The superuser.
	pub user: String,
	/// The superuser's password.
	pub password: String,
	/// The limit of each of the two temporary servers.
	pub memory_bytes: Option<i64>,
}

impl std::fmt::Debug for UpgradeRunRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("UpgradeRunRequest")
			.field("database_id", &self.database_id)
			.field("old_volume", &self.old_volume)
			.field("new_volume", &self.new_volume)
			.field("new_image", &self.new_image)
			.finish_non_exhaustive()
	}
}

/// `POST /v1/containers/{id}/exec` body. The agent runs the command only in a container of a
/// tailnet sidecar service (`podkit.service` starting with [`TAILSCALE_SERVICE_PREFIX`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
	/// The command and its arguments; no shell is involved.
	pub cmd: Vec<String>,
	/// Seconds the command may take; the agent's default when absent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_s: Option<u32>,
}

/// `POST /v1/containers/{id}/exec` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
	/// The command's exit status; `-1` when Podman could not tell.
	pub exit_code: i64,
	/// What the command wrote to stdout.
	pub output: String,
}

/// `POST /v1/db-stats` body: which database containers to read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbStatsRequest {
	/// One entry per database.
	pub targets: Vec<DbStatsTarget>,
}

/// One database to read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbStatsTarget {
	/// The database's id, echoed in the answer.
	pub id: i64,
	/// Container to exec in.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
}

/// One database's figures. A figure the engine cannot give cheaply is `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbStat {
	/// The id of the [`DbStatsTarget`].
	pub id: i64,
	/// Open client connections.
	pub connections: Option<i64>,
	/// Size of the data in bytes.
	pub size: Option<i64>,
	/// Cumulative transactions (`PostgreSQL`) or commands (the others) since the server started.
	pub operations: Option<i64>,
	/// Memory the engine reports using, in bytes.
	pub memory: Option<i64>,
}
