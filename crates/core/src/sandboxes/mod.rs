//! Sandboxes (`sandboxes`): short-lived containers for code nobody trusts. A team's, in no
//! project.
//!
//! The control plane keeps the record; the agent makes the container (`agent/src/sandbox.rs`).
//! The container's lifetime is enforced on its host, so it ends on time with the agent and this
//! process stopped; [`sweeper`] only writes that down, ends idle ones and removes what is left.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::ids::{SandboxId, ServerId, TeamId, UserId};

pub mod routes;
pub mod service;
mod stream;
pub mod sweeper;
pub mod templates;

#[cfg(test)]
mod tests;

pub use proto::sandbox::SandboxNetwork;

/// The classes a sandbox may run in. `krun` has no `exec`, so nothing could be run in one.
pub const RUNTIMES: [&str; 3] = ["crun", "runc", "runsc"];

/// What a class isolates, in one line.
#[must_use]
pub fn isolation(runtime: &str) -> &'static str {
	match runtime {
		"runsc" => {
			"gVisor: the sandbox's system calls go to a kernel in user space. podkit has not proved this class, so treat the host's kernel as shared."
		}
		_ => {
			"Namespaces and limits only: the sandbox shares the server's kernel, so a kernel flaw lets code out of it."
		}
	}
}

pub const DEFAULT_CPU: f64 = 0.5;
pub const DEFAULT_MEMORY_MB: i32 = 512;
pub const DEFAULT_PIDS: i32 = 256;
pub const DEFAULT_IDLE_S: i32 = 5 * 60;
pub const DEFAULT_LIFETIME_S: i32 = 60 * 60;
pub const MAX_LIFETIME_S: i32 = 24 * 60 * 60;
pub const DEFAULT_EXEC_TIMEOUT_S: u32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", schemars(rename = "SandboxesStatus"))]
pub enum Status {
	Creating,
	Running,
	Expired,
	Killed,
	Failed,
}

impl Status {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Creating => "creating",
			Self::Running => "running",
			Self::Expired => "expired",
			Self::Killed => "killed",
			Self::Failed => "failed",
		}
	}

	/// Whether there is, or is about to be, a container that runs.
	#[must_use]
	pub const fn live(self) -> bool {
		matches!(self, Self::Creating | Self::Running)
	}
}

/// Where files go beside the image's own filesystem.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Workspace {
	/// Nothing: files go to the container and are gone with it.
	#[default]
	None,
	/// Memory of this size, counted in the sandbox's memory limit.
	Tmpfs {
		size_mb: u32,
		#[serde(default = "workspace_path")]
		path: String,
	},
	/// A volume of the team: a data volume is mounted read-write, a file volume's content is
	/// copied to the path.
	Volume {
		volume_id: crate::ids::VolumeId,
		#[serde(default = "workspace_path")]
		path: String,
	},
	/// A folder of a volume source the administrator granted the team.
	Source {
		source_id: crate::ids::VolumeSourceId,
		#[serde(default)]
		subpath: String,
		#[serde(default = "workspace_path")]
		path: String,
		/// Read-only unless asked for and the source allows writing.
		#[serde(default)]
		writable: bool,
	},
}

fn workspace_path() -> String {
	"/workspace".to_owned()
}

/// The id of this control plane, made on first use. An agent may serve several, and each sweeps
/// only the containers labelled with its own.
pub(crate) async fn instance_id(db: &PgPool) -> Result<String, sqlx::Error> {
	sqlx::query(
		"INSERT INTO instance_settings (key, value) VALUES ('instance_id', gen_random_uuid()::TEXT)
		ON CONFLICT (key) DO NOTHING",
	)
	.execute(db)
	.await?;
	sqlx::query_scalar("SELECT value FROM instance_settings WHERE key = 'instance_id'")
		.fetch_one(db)
		.await
}

/// A credential a sandbox uses without reading it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Injected {
	/// The variable that holds the placeholder in the sandbox.
	pub variable: String,
	/// `host` or `host:port`.
	pub host: String,
	pub header: String,
}

/// Row of `sandboxes`, without its secrets.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Sandbox {
	pub id: SandboxId,
	pub team_id: TeamId,
	pub server_id: ServerId,
	/// The server's name.
	pub server: Option<String>,
	/// The name of who created it, or whose token did.
	pub started_by: Option<String>,
	pub created_by: Option<UserId>,
	pub via_token: bool,
	pub name: String,
	pub image: String,
	pub runtime: String,
	#[sqlx(try_from = "String")]
	pub network: Network,
	/// The allow list of an allowlist sandbox.
	pub allow: Vec<String>,
	/// Which variable the proxy puts into which header of which host.
	#[cfg_attr(feature = "openapi", schemars(with = "Vec<Injected>"))]
	pub injections: sqlx::types::Json<Vec<Injected>>,
	pub memory_mb: i32,
	pub cpu_millis: i32,
	pub pids_limit: i32,
	pub idle_s: i32,
	pub lifetime_s: i32,
	#[cfg_attr(feature = "openapi", schemars(with = "Workspace"))]
	pub workspace: sqlx::types::Json<Workspace>,
	pub variables: Vec<String>,
	pub status: Status,
	pub status_message: Option<String>,
	pub removed: bool,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub created_at: OffsetDateTime,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub expires_at: OffsetDateTime,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub last_activity_at: OffsetDateTime,
}

fn rfc3339<S: serde::Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(
		&t.format(&time::format_description::well_known::Rfc3339)
			.map_err(serde::ser::Error::custom)?,
	)
}

/// [`SandboxNetwork`] as a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(transparent)]
#[cfg_attr(feature = "openapi", schemars(rename = "SandboxNetworkColumn"))]
pub struct Network(pub SandboxNetwork);

impl TryFrom<String> for Network {
	type Error = String;

	fn try_from(raw: String) -> Result<Self, Self::Error> {
		SandboxNetwork::parse(&raw)
			.map(Self)
			.ok_or_else(|| format!("unknown network {raw}"))
	}
}

impl Sandbox {
	/// The container's and, for an open one, the network's name.
	#[must_use]
	pub fn container(&self) -> String {
		container_name(self.id)
	}
}

#[must_use]
pub fn container_name(id: SandboxId) -> String {
	format!("{}{id}", proto::sandbox::SANDBOX_PREFIX)
}

const COLUMNS: &str = "id, team_id, server_id, \
	(SELECT name::TEXT FROM servers v WHERE v.id = sandboxes.server_id) AS server, \
	(SELECT name::TEXT FROM users u WHERE u.id = sandboxes.created_by) AS started_by, created_by, via_token, name::TEXT AS name, \
	image::TEXT AS image, runtime::TEXT AS runtime, network::TEXT AS network, allow, injections, \
	memory_mb, \
	cpu_millis, pids_limit, idle_s, lifetime_s, workspace, variables, status, status_message, \
	removed, created_at, expires_at, last_activity_at";

/// One sandbox of `team`.
///
/// # Errors
/// The database fails.
pub async fn find(
	db: &PgPool,
	team: TeamId,
	id: SandboxId,
) -> Result<Option<Sandbox>, sqlx::Error> {
	sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM sandboxes WHERE id = $1 AND team_id = $2"
	)))
	.bind(id)
	.bind(team)
	.fetch_optional(db)
	.await
}

/// The team's sandboxes, newest first.
///
/// # Errors
/// The database fails.
pub async fn list(db: &PgPool, team: TeamId) -> Result<Vec<Sandbox>, sqlx::Error> {
	sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM sandboxes WHERE team_id = $1 ORDER BY created_at DESC, id DESC
		LIMIT 200"
	)))
	.bind(team)
	.fetch_all(db)
	.await
}

/// The classes `team` is limited to; `None` for any.
///
/// # Errors
/// The database fails.
pub async fn allowed_runtimes(
	db: &PgPool,
	team: TeamId,
) -> Result<Option<Vec<String>>, sqlx::Error> {
	sqlx::query_scalar("SELECT runtimes FROM sandbox_team_runtimes WHERE team_id = $1")
		.bind(team)
		.fetch_optional(db)
		.await
}

/// The class a sandbox runs in: the one asked for, else the server's default, else the first
/// class it has that a sandbox may use and the team is allowed.
///
/// # Errors
/// A sentence naming the server.
pub fn choose_runtime(
	server: &str,
	asked: Option<&str>,
	health: &proto::Health,
	allowed: Option<&[String]>,
) -> Result<String, String> {
	let has = |class: &str| health.runtimes.iter().any(|c| c == class);
	let permitted = |class: &str| allowed.is_none_or(|a| a.iter().any(|c| c == class));
	if let Some(class) = asked {
		if !RUNTIMES.contains(&class) {
			return Err(if class == "krun" {
				"a sandbox cannot use krun: it has no exec".to_owned()
			} else {
				format!(
					"a sandbox's runtime class is one of {}",
					RUNTIMES.join(", ")
				)
			});
		}
		if !permitted(class) {
			return Err(format!("this team may not use the {class} runtime class"));
		}
		if !has(class) {
			return Err(format!(
				"server {server} does not have the {class} runtime class"
			));
		}
		return Ok(class.to_owned());
	}
	health
		.default_runtime
		.as_deref()
		.into_iter()
		.chain(RUNTIMES)
		.find(|c| RUNTIMES.contains(c) && has(c) && permitted(c))
		.map(str::to_owned)
		.ok_or_else(|| {
			format!("server {server} has no runtime class this team's sandboxes can use")
		})
}
