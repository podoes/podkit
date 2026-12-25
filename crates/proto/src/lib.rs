//! Wire types shared by the control plane and `podkit-agent`.
//!
//! Streams are `application/x-ndjson` of [`Event`], one per line, ending with
//! exactly one terminal event ([`Event::Deployed`], [`Event::DumpWritten`],
//! [`Event::Done`] or [`Event::Failed`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub mod access;
pub mod bucket;
pub mod bundle;
pub mod cidr;
pub mod data;
pub mod egress;
pub mod host;
pub mod quadlet;
pub mod requests;
pub mod sandbox;
pub mod upload;

pub use egress::{Egress, EgressRules, EgressState, EgressStatus};

/// `GET /v1/health` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
	/// The agent's `CARGO_PKG_VERSION`.
	pub version: String,
	/// The version Podman reports.
	pub podman_version: String,
	/// What this agent can do beyond the first version, for the server to check before it
	/// relies on it (see [`FEATURE_COMMIT_PIN`]). Absent from an older agent.
	#[serde(default)]
	pub features: Vec<String>,
	/// Whether Podman runs rootless. Absent from an older agent, and when Podman does not
	/// say.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rootless: Option<bool>,
	/// Whether the agent enforces the egress limits of limited teams. Absent from an older
	/// agent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress: Option<EgressStatus>,
	/// OCI runtime classes this agent has started a probe container with, sorted
	/// (`crun`, `runc`, `runsc`). Empty from an older agent.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub runtimes: Vec<String>,
	/// Podman's own default class. Absent from an older agent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub default_runtime: Option<String>,
	/// Containers podkit did not make that the server's Traefik routes because it is not yet
	/// limited to podkit's own. Absent from an older agent, and once it is limited.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub unfiltered_routes: Vec<String>,
}

/// A [`Health::features`] entry: the agent checks out the exact `commit` of a [`Source::Git`]
/// or a [`BuildRequest`], and fails when it cannot. An older agent ignores the field and
/// builds the branch tip.
pub const FEATURE_COMMIT_PIN: &str = "commit-pin";

/// A [`Health::features`] entry: the agent age-encrypts a dump to [`DumpRequest::age_recipient`].
/// An older agent ignores the field and writes a plain dump, so a caller that needs encryption
/// checks this before asking for one.
pub const FEATURE_DUMP_AGE: &str = "dump-age";

/// A [`Health::features`] entry: the agent keeps DNS provider credentials (`/v1/dns-providers`)
/// and checks them against [`Ingress::dns`] before it sets an ingress up.
pub const FEATURE_DNS_PROVIDERS: &str = "dns-providers";

/// A [`Health::features`] entry: the agent answers `POST /v1/dns-providers/{id}/test`, which
/// publishes and removes a TXT record through a provider it holds.
pub const FEATURE_DNS_TEST: &str = "dns-test";

/// A [`Health::features`] entry: the agent builds [`Build::Railpack`] and [`Build::Static`]. An
/// older agent cannot read those strategies and fails the request, so the control plane checks
/// this first.
pub const FEATURE_BUILD_MODES: &str = "build-modes";

/// A [`Health::features`] entry: the agent keeps a lease (`PUT /v1/lease`) and stops the services
/// it names when the lease lapses. Failover only reschedules an application off a server that
/// has proven it fences, so the control plane reads this before it extends a lease.
pub const FEATURE_LEASE: &str = "lease";

/// A [`Health::features`] entry: the agent keeps a Cloudflare Tunnel (`PUT /v1/tunnel`) and
/// routes [`Routing::tunnel_hosts`] to it.
pub const FEATURE_TUNNEL: &str = "tunnel";

/// A [`Health::features`] entry: the agent consumes podgate's event feed (wake on request, sleep
/// when idle) and serves it on `GET /v1/podgate/events`, and reports [`ContainerInfo::sleeping`].
pub const FEATURE_PODGATE_EVENTS: &str = "podgate-events";

/// A [`Health::features`] entry: the agent runs [`DeploySpec::canary`] rollouts. One that lacks it
/// ignores the field and promotes the new release at once.
pub const FEATURE_CANARY: &str = "canary";

/// A [`Health::features`] entry: the agent finishes a `POST /v1/ingress/ensure` (a proxy switch)
/// even when its caller goes away, and pulls the wanted proxy's image before it removes the running
/// one. One that lacks it stops the switch with the connection, which can leave the host without a
/// proxy until the status sync repeats the call.
pub const FEATURE_DETACHED_PROXY_SWITCH: &str = "detached-proxy-switch";

/// What `POST /v1/ingress/ensure?if_idle=true` answers with `409` while the agent is still
/// running a proxy setup, so the status sync asks again at its next check instead of queueing.
pub const INGRESS_SETUP_BUSY: &str = "A proxy setup is already running on this host.";

/// A [`Health::features`] entry: the agent applies the egress limits of [`DeploySpec::egress`] and
/// reports [`Health::egress`], and `PUT /v1/egress` changes the rules in force. An older agent
/// ignores the stamp and starts the container unlimited, so the control plane checks this first.
pub const FEATURE_EGRESS: &str = "egress";

/// A [`Health::features`] entry: the agent mounts [`VolumeMount::source`] other than
/// [`VolumeSource::Named`] and answers `POST /v1/volume-sources/probe`. An older agent ignores the
/// field and would create a named volume, so the control plane checks this first.
pub const FEATURE_VOLUME_SOURCES: &str = "volume-sources";

/// A [`Health::features`] entry: the agent runs a given argv in a container over
/// `GET /v1/containers/{id}/command`, with or without a TTY.
pub const FEATURE_TERMINAL_EXEC: &str = "terminal-exec";

/// A [`Health::features`] entry: the agent answers `PUT /v1/containers/{id}/pooler-auth`, which
/// manages the login role a connection pooler looks passwords up with.
pub const FEATURE_POOLER: &str = "database-pooler";

/// A [`Health::features`] entry: the agent runs sandboxes (`/v1/sandboxes`).
pub const FEATURE_SANDBOXES: &str = "sandboxes";

/// A [`Health::features`] entry: the agent runs `allowlist` sandboxes and their proxy, with
/// credential injection.
pub const FEATURE_SANDBOX_ALLOWLIST: &str = "sandbox-allowlist";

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

/// A [`Health::features`] entry: the agent runs [`DeploySpec::predeploy`]. An older agent ignores
/// the field and would skip the command without a word, so the control plane checks this first.
pub const FEATURE_PREDEPLOY: &str = "predeploy";

/// A [`Health::features`] entry: the agent answers `/v1/database-upgrades`, which moves a
/// Postgres database to a newer major version by dump and restore into a new volume.
pub const FEATURE_DATABASE_UPGRADE: &str = "database-upgrade";

/// [`Health::features`] value of an agent that records request logs: the `/v1/requests` routes
/// and [`Routing::request_log`].
pub const FEATURE_REQUEST_LOG: &str = "request-log";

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

/// How long one `PUT /v1/lease` keeps the named services running on the agent's own clock.
/// The control plane renews it every sweep (30 s) and reschedules only after this and a margin
/// have passed since the last renewal it saw answered.
pub const LEASE_TTL_S: u32 = 120;

/// `GET /v1/hardware` response: a snapshot of what the host offers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Hardware {
	/// Processor.
	pub cpu: Cpu,
	/// RAM.
	pub memory: Memory,
	/// The Podman graph root and the agent data dir (one entry each, when they differ).
	pub disks: Vec<Disk>,
	/// Detected GPUs, NVIDIA first.
	pub gpus: Vec<Gpu>,
	/// CDI specs on the host.
	pub cdi: Cdi,
}

/// Processor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cpu {
	/// Model name as the kernel reports it.
	pub model: String,
	/// Logical CPUs.
	pub threads: u32,
}

/// RAM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
	/// Total, in MB.
	pub total_mb: u64,
	/// Available without swapping, in MB.
	pub available_mb: u64,
}

/// Space on the filesystem holding `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
	/// Directory the figures are for.
	pub path: String,
	/// Free to unprivileged users, in MB.
	pub free_mb: u64,
	/// Total, in MB.
	pub total_mb: u64,
}

/// One GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gpu {
	/// `nvidia` or `amd`.
	pub vendor: String,
	/// Marketing name.
	pub name: String,
	/// Total VRAM, in MB.
	pub vram_mb: u64,
	/// `None` when the source cannot tell (AMD sysfs without `mem_info_vram_used`).
	pub vram_used_mb: Option<u64>,
}

/// Container Device Interface specs found on the host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cdi {
	/// True when `/etc/cdi` or `/var/run/cdi` hold at least one spec file.
	pub available: bool,
	/// The spec files' `kind`s, e.g. `nvidia.com/gpu`.
	pub devices: Vec<String>,
}

/// `GET /v1/stats` response: one live sample of the host and its containers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
	/// The host as a whole.
	pub host: HostStats,
	/// Running containers that belong to a podkit resource.
	pub containers: Vec<ContainerStats>,
	/// Traefik's counters per routed service. Empty without ingress or metrics. Absent from
	/// agents older than the HTTP charts.
	#[serde(default)]
	pub http: Vec<HttpStats>,
	/// Disk used by the volumes of each resource.
	#[serde(default)]
	pub volumes: Vec<VolumeStats>,
	/// GPU memory held by the containers of each resource (NVIDIA only).
	#[serde(default)]
	pub vram: Vec<VramStats>,
}

/// Cumulative request counters of one routed service, read from Traefik's Prometheus
/// metrics. Counters only grow (until Traefik restarts), so the reader works with the
/// difference of two samples.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HttpStats {
	/// The resource behind the Traefik service (`app-7`, `stack-3-web`).
	pub resource: Option<ResourceRef>,
	/// Requests answered with a 2xx status.
	pub r2xx: f64,
	/// Requests answered with a 3xx status.
	pub r3xx: f64,
	/// Requests answered with a 4xx status.
	pub r4xx: f64,
	/// Requests answered with a 5xx status.
	pub r5xx: f64,
	/// Request body bytes received.
	pub bytes_in: f64,
	/// Response body bytes sent.
	pub bytes_out: f64,
	/// Cumulative latency histogram over all statuses, `le` ascending; `None` is `+Inf`.
	pub buckets: Vec<HistogramBucket>,
}

/// One cumulative bucket of a latency histogram.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HistogramBucket {
	/// Upper bound in seconds; `None` is `+Inf`.
	pub le: Option<f64>,
	/// Observations at or under `le`.
	pub count: f64,
}

/// Bytes on disk used by the volumes of one resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStats {
	/// The owner of the volumes.
	pub resource: ResourceRef,
	/// Bytes used.
	pub used: u64,
}

/// GPU memory in use by one resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VramStats {
	/// The owner of the processes.
	pub resource: ResourceRef,
	/// Bytes of VRAM.
	pub used: u64,
}

/// What a container did that the charts mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerEventKind {
	/// The main process exited with a status other than 0.
	Exit,
	/// The kernel killed the container for using too much memory.
	Oom,
	/// Podman restarted the container.
	Restart,
	/// A container event a newer agent reports and this build does not know.
	#[serde(other)]
	Unknown,
}

impl ContainerEventKind {
	/// The word stored and shown.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Exit => "exit",
			Self::Oom => "oom",
			Self::Restart => "restart",
			Self::Unknown => "unknown",
		}
	}
}

/// One entry of `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerEvent {
	/// Unix seconds.
	pub at: i64,
	/// What happened.
	pub kind: ContainerEventKind,
	/// The resource the container belongs to.
	pub resource: ResourceRef,
	/// Container name.
	pub container: String,
	/// The exit status, for `exit`.
	pub exit_code: Option<i64>,
}

/// How serious a stored log line says it is. Lines that say nothing count as [`Self::Info`]
/// when a search filters by level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
	/// Trace and debug.
	Debug,
	/// Everything routine.
	Info,
	/// Warnings.
	Warn,
	/// Errors, fatals, panics.
	Error,
	/// A level a newer agent reports and this build does not know.
	#[serde(other)]
	Unknown,
}

impl LogLevel {
	/// The word stored, sent and shown.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Debug => "debug",
			Self::Info => "info",
			Self::Warn => "warn",
			Self::Error => "error",
			Self::Unknown => "unknown",
		}
	}

	/// The inverse of [`Self::as_str`].
	#[must_use]
	pub fn parse(s: &str) -> Option<Self> {
		match s {
			"debug" => Some(Self::Debug),
			"info" => Some(Self::Info),
			"warn" => Some(Self::Warn),
			"error" => Some(Self::Error),
			_ => None,
		}
	}
}

/// One stored log line: a line of the agent's per-resource log files and an element of a
/// search answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
	/// Unix milliseconds, as Podman stamped the line.
	pub ts: i64,
	/// stdout or stderr.
	pub stream: Stream,
	/// The deployment (for an application) or job the container belonged to.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub dep: Option<i64>,
	/// The level the line says it has, when it says one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub level: Option<LogLevel>,
	/// The line, without its newline.
	pub line: String,
	/// The `podkit.service` of the container (`app-7`). Not written to the files (the
	/// directory says it); filled in by a search.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub svc: String,
}

/// `POST /v1/logs/search` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSearchRequest {
	/// `podkit.service` values (`app-7`, `stack-3`: a stack stands for all its services).
	/// Empty searches everything the agent holds.
	#[serde(default)]
	pub services: Vec<String>,
	/// Unix milliseconds, inclusive.
	#[serde(default)]
	pub since: Option<i64>,
	/// Unix milliseconds, exclusive.
	#[serde(default)]
	pub until: Option<i64>,
	/// Words the line must contain (any case), or a regular expression when `regex`.
	#[serde(default)]
	pub text: Option<String>,
	/// Whether `text` is a regular expression.
	#[serde(default)]
	pub regex: bool,
	/// Levels to keep; empty keeps all.
	#[serde(default)]
	pub levels: Vec<LogLevel>,
	/// Only lines of this deployment.
	#[serde(default)]
	pub deployment: Option<i64>,
	/// Most lines to return (the agent caps it).
	pub limit: u32,
	/// Which end of the range the limit keeps: the newest lines (the default) or the oldest.
	#[serde(default = "yes")]
	pub newest: bool,
}

fn yes() -> bool {
	true
}

/// `POST /v1/logs/search` answer: at most `limit` lines, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSearchResult {
	/// The matching lines.
	pub records: Vec<LogRecord>,
	/// The agent stopped reading before the end of the range (it took too long), so older
	/// or newer lines may be missing.
	#[serde(default)]
	pub partial: bool,
	/// More lines matched than `limit`: the ones at the far end are not in `records`.
	#[serde(default)]
	pub truncated: bool,
}

/// Where the agent forwards logs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogExportKind {
	/// Loki's push API (`POST /loki/api/v1/push`, JSON).
	Loki,
	/// OTLP over HTTP with JSON encoding (`POST /v1/logs`).
	Otlp,
}

/// Forwarding of every stored line to a log backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogExport {
	/// The protocol.
	pub kind: LogExportKind,
	/// The endpoint, complete with its path.
	pub url: String,
	/// The value of the `Authorization` header, when the backend wants one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub authorization: Option<String>,
	/// Loki's tenant (`X-Scope-OrgID`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tenant: Option<String>,
	/// Added to every line as a Loki label or an OTLP resource attribute: the team and the
	/// server's name.
	#[serde(default)]
	pub labels: Vec<(String, String)>,
	/// Whether the control plane lets requests reach private network addresses: the agent
	/// applies the same outbound policy to the backend's address as the control plane does.
	/// Loopback, link-local and metadata addresses are never reachable.
	#[serde(default)]
	pub allow_private: bool,
}

/// A [`Health::features`] entry: the agent keeps and forwards logs per team, from
/// [`LogConfig::teams`]. An older agent holds one forwarding target for the whole host.
pub const FEATURE_LOG_TEAMS: &str = "log-teams";

/// One team's settings on a host, and which of the agent's services are its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogTeam {
	/// The team.
	pub id: i64,
	/// Lines of its services older than this many days are deleted.
	pub retention_days: u32,
	/// Its oldest files go while its logs take more than this many bytes.
	pub max_bytes: u64,
	/// Where its lines are forwarded, if anywhere.
	#[serde(default)]
	pub export: Option<LogExport>,
	/// The `podkit.service` values that are its own (`app-7`, `db-3`, `model-2`, and `stack-4`
	/// for all the services of a stack).
	pub services: Vec<String>,
}

/// `PUT /v1/logs/config` body: how long and how much the agent keeps, and where it forwards.
/// One body for the whole host, whichever team's server row it is sent through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogConfig {
	/// Lines of a service no team in [`Self::teams`] claims are deleted after this many days.
	pub retention_days: u32,
	/// The oldest of those lines go while they take more than this many bytes.
	pub max_bytes: u64,
	/// For an agent without [`FEATURE_LOG_TEAMS`], which forwards every line of the host here:
	/// set only while one team uses the host. An agent with the feature ignores it.
	#[serde(default)]
	pub export: Option<LogExport>,
	/// What each team using the host keeps and where its lines go. A line of a service none of
	/// them claims is stored and forwarded nowhere.
	#[serde(default)]
	pub teams: Vec<LogTeam>,
}

/// `GET /v1/logs/status` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStatus {
	/// Bytes the log files take.
	pub bytes: u64,
	/// Number of log files.
	pub files: u64,
	/// Containers being followed right now.
	pub following: u64,
	/// Lines not forwarded because the backend was slow or refused them.
	pub export_dropped: u64,
	/// Unix milliseconds of the oldest stored line (by file), if any.
	#[serde(default)]
	pub oldest: Option<i64>,
	/// [`Self::export_dropped`] by the team whose lines they were.
	#[serde(default)]
	pub dropped_by_team: std::collections::BTreeMap<i64, u64>,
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

/// Service-name prefix of the Tailscale sidecars podkit runs next to an application.
pub const TAILSCALE_SERVICE_PREFIX: &str = "ts-";

/// The least CPU a container limit may name, in cores: one hundredth. The kernel needs a CFS
/// quota of at least 1 ms per 100 ms, so a smaller limit is accepted by Podman but the
/// container then fails to start with `crun: write to cpu.max: Invalid argument`.
pub const MIN_CPU_CORES: f64 = 0.01;

/// Whether `cores` reaches [`MIN_CPU_CORES`]. A limit kept as a 32-bit float reads back a hair
/// under what was typed (0.01 comes back as 0.009999999776), so both sides are compared as the
/// float it is kept as. NaN reaches nothing.
#[must_use]
#[allow(
	clippy::cast_possible_truncation,
	reason = "compared at the width it is stored at"
)]
pub fn cpu_meets_floor(cores: f64) -> bool {
	cores as f32 >= MIN_CPU_CORES as f32
}

/// The most CPU a container limit may name, in cores.
pub const MAX_CPU_CORES: f64 = 65_536.0;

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

/// Host-wide figures. Sizes are bytes; `net_*` are counters since boot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostStats {
	/// CPU busy share since the previous sample, 0 to 100.
	pub cpu_percent: Option<f64>,
	/// Memory in use (total minus available).
	pub mem_used: u64,
	/// Physical memory.
	pub mem_total: u64,
	/// The filesystems holding the Podman storage and the agent data dir.
	pub disks: Vec<DiskStats>,
	/// Bytes received on the physical interfaces since boot.
	pub net_rx: u64,
	/// Bytes sent on the physical interfaces since boot.
	pub net_tx: u64,
	/// Utilisation of the busiest NVIDIA GPU, 0 to 100. `None` without `nvidia-smi`.
	pub gpu_util: Option<f64>,
	/// VRAM in use over all NVIDIA GPUs. `None` without `nvidia-smi`.
	pub vram_used: Option<u64>,
}

/// Space on the filesystem holding `path`, in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskStats {
	/// Directory the figures are for.
	pub path: String,
	/// Bytes in use.
	pub used: u64,
	/// Bytes free to unprivileged users.
	pub free: u64,
	/// Size of the filesystem.
	pub total: u64,
}

/// One container's resource use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerStats {
	/// Container name.
	pub name: String,
	/// What the container is part of.
	pub resource: ResourceRef,
	/// Share of the whole host's CPU, 0 to 100. `None` until a second sample exists.
	pub cpu_percent: Option<f64>,
	/// Memory without page cache, in bytes.
	pub mem_used: u64,
}

/// The podkit resource a container belongs to, from its `podkit.service` label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRef {
	/// `application`, `database`, `model` or `stack`.
	pub kind: String,
	/// The resource's id.
	pub id: i64,
	/// The compose service, for a stack.
	pub service: Option<String>,
}

/// `POST /v1/deploy` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploySpec {
	/// `app-{application_id}` or `db-{database_id}`.
	pub service: String,
	/// Container name suffix: deployment id for apps, job id for databases.
	pub instance_id: i64,
	/// Where the image comes from.
	pub source: Source,
	/// Container environment.
	pub env: Vec<(String, String)>,
	/// Overrides the image command.
	pub command: Option<Vec<String>>,
	/// Port Traefik routes to.
	pub container_port: Option<u16>,
	/// Traefik routing; `None` keeps the container off the ingress.
	pub routing: Option<Routing>,
	/// Extra DNS names on the `podkit` network.
	pub network_aliases: Vec<String>,
	/// Named volumes to mount.
	pub volumes: Vec<VolumeMount>,
	/// Ports published on the host.
	pub published_ports: Vec<PublishedPort>,
	/// Memory limit in bytes.
	pub memory_bytes: Option<i64>,
	/// CPU limit in cores.
	pub cpu_cores: Option<f64>,
	/// How the new container replaces old ones.
	pub strategy: Strategy,
	/// Traefik settings for the server.
	pub ingress: Ingress,
	/// GPUs to hand to the container; `None` for none. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub gpus: Option<GpuRequest>,
	/// Replaces the image entrypoint. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub entrypoint: Option<Vec<String>>,
	/// Size of `/dev/shm` in bytes; `None` keeps the runtime default.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub shm_bytes: Option<i64>,
	/// Seconds between SIGTERM and SIGKILL when the container is stopped.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_timeout_s: Option<u32>,
	/// Extra networks to join, created when missing: the per-stack networks of
	/// compose stacks. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub networks: Vec<String>,
	/// Container settings only compose stacks use. Absent in older payloads.
	#[serde(default, skip_serializing_if = "ContainerOptions::is_default")]
	pub options: ContainerOptions,
	/// The environment and user networks the container joins, the first one
	/// being where it lives and where Traefik reaches it. Empty (older
	/// payloads) keeps the container on the shared `podkit` network.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub attach: Vec<NetworkAttach>,
	/// Gates the swap on the new container being healthy. `None` keeps the plain
	/// "stays running" check. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub health: Option<HealthGate>,
	/// Several copies of the container behind one route. `None` is a single container.
	/// Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replicas: Option<Replicas>,
	/// The control plane checks the image's tag and redeploys when it moves (image
	/// auto-update); the container is labelled `podkit.autoupdate=registry` to say so.
	/// Absent in older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub auto_update: bool,
	/// Stop the container when podgate sees no request for a while and start it on the next
	/// one (`podgate.scale_to_zero.*`). Only podgate can hold a request while the container
	/// wakes. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sleep: Option<Sleep>,
	/// Roll the new revision out beside the old one and promote it only while it stays healthy
	/// (`podgate.canary`). Only podgate splits traffic by revision. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub canary: Option<Canary>,
	/// Outbound limits of a limited team's container; `None` for any other team. Set by the
	/// control plane's quota guard. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress: Option<Egress>,
	/// A command to run once in the new image before any new container starts. Gated on
	/// [`FEATURE_PREDEPLOY`]: an older agent would ignore it and deploy unmigrated. Absent in
	/// older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub predeploy: Option<PreDeploy>,
}

/// The one-off command of [`DeploySpec::predeploy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreDeploy {
	/// Run as `sh -c`.
	pub command: String,
	/// Seconds it may run before it is killed and the deploy fails.
	pub timeout_secs: u32,
}

/// How a canary rollout ramps up and when it is pulled back. The fields are podgate's own
/// (`podgate.canary`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Canary {
	/// Percent of new sessions the canary gets first, and what is added each interval, `1..=100`.
	pub step_percent: u32,
	/// Seconds between two judgments, at least `1`.
	pub interval_secs: u32,
	/// Pulled back when its `5xx` per thousand requests reach this, `1..=1000`.
	pub max_error_permille: u32,
}

/// When an idle application sleeps and how long a request waits for it to wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sleep {
	/// Seconds without a request after which the container is stopped.
	pub idle_secs: u32,
	/// Seconds a request waits for the container to start before it gets a `503`.
	pub wake_timeout_secs: u32,
}

/// How many copies of a service run, and how a deploy replaces them. The copies are
/// distinct containers (`podkit-{service}-{instance_id}`, then `-r2`, `-r3`, ...) with
/// identical Traefik labels, so Traefik balances over them round robin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replicas {
	/// Containers to run, 1 to 10.
	pub count: u32,
	/// Containers a rolling update may start on top of the old ones at one time.
	pub max_surge: u32,
	/// Old containers a rolling update may take away before their replacements are healthy.
	/// Only used when `max_surge` is 0.
	pub max_unavailable: u32,
	/// Pin a client to one replica with a cookie.
	pub sticky: bool,
}

/// What makes a container healthy, and how long a deploy waits for it. The agent turns the
/// check into a Podman healthcheck, so Traefik (which skips containers that are not
/// `healthy`) sends no traffic to the new container before it passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthGate {
	/// The check itself.
	pub check: HealthCheck,
	/// Time between checks, in milliseconds.
	pub interval_ms: u64,
	/// Time one check may take, in milliseconds.
	pub timeout_ms: u64,
	/// Consecutive failures after the start period that make the container unhealthy.
	pub retries: u32,
	/// Time after start during which failures do not count, in milliseconds.
	pub start_period_ms: u64,
	/// Seconds a deploy waits for the container to become healthy before it fails.
	pub gate_timeout_s: u32,
	/// Seconds the old container keeps running once the new one is healthy.
	pub drain_s: u32,
}

/// One health check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HealthCheck {
	/// `GET path` on the container's own port, from inside the container, and the status
	/// that counts as healthy. Needs nothing from the image: the agent binary does the request.
	Http {
		/// Path and query, starting with `/`.
		path: String,
		/// The status that means healthy.
		status: u16,
		/// The port the application listens on.
		port: u16,
	},
	/// A shell command run in the container; exit 0 is healthy.
	Command {
		/// The command line, run with `sh -c`.
		command: String,
	},
}

/// A stdio MCP server run behind `podkit-agent --mcp-bridge`: the agent binary is
/// mounted into the container and replaces its entrypoint, so the server answers
/// streamable HTTP on `port` at `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBridge {
	/// Port the bridge listens on.
	pub port: u16,
	/// Path of the endpoint.
	pub path: String,
	/// The server's command line. Empty: the image's own entrypoint and command.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub command: Vec<String>,
}

/// A network a container joins, with the DNS aliases it has there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkAttach {
	/// Podman network name.
	pub name: String,
	/// DNS aliases on this network.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub aliases: Vec<String>,
	/// Created without outbound access when missing.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub internal: bool,
}

/// Name prefix of the per-environment networks podkit creates.
pub const ENV_NETWORK_PREFIX: &str = "podkit-env-";
/// Name prefix of the user networks podkit creates.
pub const USER_NETWORK_PREFIX: &str = "podkit-net-";
/// Name prefix of the per-stack networks podkit creates.
pub const STACK_NETWORK_PREFIX: &str = "podkit-stack-";
/// The shared network of system containers (Traefik, the gateway).
pub const SYSTEM_NETWORK: &str = "podkit";

/// `POST /v1/networks` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkCreate {
	/// A name with one of the podkit prefixes.
	pub name: String,
	/// No outbound access.
	#[serde(default)]
	pub internal: bool,
}

/// A Podman network as `GET /v1/networks` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
	/// Network name.
	pub name: String,
	/// No outbound access.
	pub internal: bool,
	/// Network driver, e.g. `bridge`.
	pub driver: String,
	/// Names of the containers on it.
	pub containers: Vec<String>,
}

/// `GET /v1/ingress/connections`: how many connections are open to the proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressConnections {
	/// Established TCP connections on the proxy's published ports. `None` when the agent cannot
	/// tell: no proxy runs, or the host's socket tables cannot be read.
	pub open: Option<u32>,
}

/// `POST /v1/networks/{name}/connect` body; `disconnect` ignores `aliases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMember {
	/// Container name.
	pub container: String,
	/// DNS aliases on the network.
	#[serde(default)]
	pub aliases: Vec<String>,
}

/// What the agent does when a supervised container exits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
	/// Restart it with backoff (the default for everything podkit runs).
	#[default]
	Always,
	/// Leave it stopped after it exits.
	Never,
}

/// Transport of a published port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
	/// TCP.
	#[default]
	Tcp,
	/// UDP.
	Udp,
}

impl Protocol {
	/// Serde's `skip_serializing_if` hands over a reference.
	#[allow(clippy::trivially_copy_pass_by_ref)]
	fn is_tcp(&self) -> bool {
		*self == Self::Tcp
	}

	/// `tcp` or `udp`, as Podman spells it in port keys.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Tcp => "tcp",
			Self::Udp => "udp",
		}
	}
}

/// A container health check, in Docker's `Test` form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Healthcheck {
	/// `["CMD", arg...]`, `["CMD-SHELL", "cmd"]` or `["NONE"]`.
	pub test: Vec<String>,
	/// Time between checks, in milliseconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub interval_ms: Option<u64>,
	/// Time a check may take, in milliseconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
	/// Consecutive failures that make the container unhealthy.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retries: Option<u32>,
	/// Time after start during which failures do not count, in milliseconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub start_period_ms: Option<u64>,
}

/// `ulimit` of a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ulimit {
	/// Limit name, e.g. `nofile`.
	pub name: String,
	/// Soft limit.
	pub soft: i64,
	/// Hard limit.
	pub hard: i64,
}

/// A file the agent writes on the host and mounts read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMount {
	/// Absolute path in the container.
	pub path: String,
	/// File content.
	pub content: String,
}

/// Container settings beyond what apps, databases and models need. Every
/// field is optional on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerOptions {
	/// Run the container's stdio MCP server behind the agent's own bridge.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mcp_bridge: Option<McpBridge>,
	/// Restart behaviour.
	#[serde(default, skip_serializing_if = "is_default")]
	pub restart: Restart,
	/// Skip the shared `podkit` network and live only on `networks`.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub isolated: bool,
	/// DNS aliases on each of `networks` (`network_aliases` are for `podkit`).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub net_aliases: Vec<String>,
	/// Health check run by Podman.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub healthcheck: Option<Healthcheck>,
	/// `user[:group]` to run as.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub user: Option<String>,
	/// Working directory.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub working_dir: Option<String>,
	/// Container hostname.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub hostname: Option<String>,
	/// Read-only root filesystem.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub read_only: bool,
	/// Run an init process as PID 1.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub init: bool,
	/// tmpfs mount paths.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub tmpfs: Vec<String>,
	/// `host:ip` entries for `/etc/hosts`.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub extra_hosts: Vec<String>,
	/// Resource limits.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ulimits: Vec<Ulimit>,
	/// Capabilities to add.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub cap_add: Vec<String>,
	/// Capabilities to drop.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub cap_drop: Vec<String>,
	/// Namespaced kernel parameters.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub sysctls: Vec<(String, String)>,
	/// DNS servers.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dns: Vec<String>,
	/// Extra groups of the container user.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub group_add: Vec<String>,
	/// Extra container labels (never `traefik.*` or `podgate.*`).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub labels: Vec<(String, String)>,
	/// Files written on the host and mounted read-only.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub files: Vec<FileMount>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
	*value == T::default()
}

impl ContainerOptions {
	fn is_default(&self) -> bool {
		*self == Self::default()
	}
}

/// GPUs a container asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuRequest {
	/// Whose GPUs.
	pub vendor: GpuVendor,
	/// Which of them.
	pub devices: GpuDevices,
}

/// GPU vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
	/// NVIDIA, through CDI (`nvidia.com/gpu=...`).
	Nvidia,
	/// AMD, through `/dev/kfd` and `/dev/dri`.
	Amd,
}

/// Which GPUs of a vendor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuDevices {
	/// Every GPU.
	All,
	/// The first `n` GPUs (NVIDIA only).
	Count(u32),
	/// Specific devices: indices or UUIDs for NVIDIA, render node names
	/// (`renderD128`) for AMD.
	Ids(Vec<String>),
}

/// Image source of a deploy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Source {
	/// Clone and build.
	Git {
		/// `https://`, `ssh://` or scp-form url.
		repo_url: String,
		/// Branch or tag.
		git_ref: String,
		/// Build exactly this commit (a full object name) instead of the branch tip. Absent
		/// in older payloads.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		commit: Option<String>,
		/// Credentials for the clone.
		auth: GitAuth,
		/// How to build the image.
		build: Build,
		/// Cache, limits and the cache budget of the build. Absent in older payloads.
		#[serde(default)]
		options: BuildOptions,
	},
	/// Use an existing image.
	Image {
		/// Image reference.
		reference: String,
		/// Pull before use; `false` requires the image to exist locally.
		pull: bool,
		/// Registry credentials for the pull; `None` pulls anonymously.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		auth: Option<RegistryAuth>,
	},
	/// Unpack an uploaded archive and build it. Needs [`upload::FEATURE_UPLOAD`].
	Upload {
		/// The staged archive on this server (a [`bundle::StagedFile::path`]).
		path: String,
		/// Hex SHA-256 of the archive; names the image.
		sha256: String,
		/// How to build the image.
		build: Build,
		/// Cache and limits.
		#[serde(default)]
		options: BuildOptions,
	},
}

/// Credentials for pulling from a private registry.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryAuth {
	/// Registry user.
	pub username: String,
	/// Registry password or access token.
	pub password: String,
	/// Registry host the credentials belong to (`ghcr.io`); `None` lets the
	/// agent derive it from the image reference.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub server: Option<String>,
}

impl std::fmt::Debug for RegistryAuth {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RegistryAuth")
			.field("username", &self.username)
			.field("password", &"<redacted>")
			.field("server", &self.server)
			.finish()
	}
}

/// `POST /v1/registry-login` body: asks the agent to log in to a registry the
/// way a pull would, so a wrong password is found before a deploy.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryLogin {
	/// Registry user.
	pub username: String,
	/// Registry password or access token.
	pub password: String,
	/// Registry host, with the port when it is not the default (`ghcr.io`,
	/// `127.0.0.1:5000`).
	pub server: String,
}

impl std::fmt::Debug for RegistryLogin {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RegistryLogin")
			.field("username", &self.username)
			.field("password", &"<redacted>")
			.field("server", &self.server)
			.finish()
	}
}

/// `POST /v1/registry-login` response. A refused login is an answer, not an
/// error: `ok` is false and `message` says why. The password is never in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryLoginResult {
	/// Whether the registry accepted the login.
	pub ok: bool,
	/// One line for the user.
	pub message: String,
}

/// `POST /v1/image-digest` body: which manifest a tag names at its registry right now, the
/// check behind image auto-update. The agent asks the registry itself (the same place its
/// pulls go), so nothing is pulled.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDigestRequest {
	/// The tag to look up (`ghcr.io/me/app:latest`). A reference pinned by digest is refused.
	pub reference: String,
	/// Registry credentials, sent only to the image's own registry and the token service it
	/// names.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub auth: Option<RegistryAuth>,
	/// The image the application runs now, to report every digest it is known by.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub local: Option<String>,
}

impl std::fmt::Debug for ImageDigestRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ImageDigestRequest")
			.field("reference", &self.reference)
			.field("auth", &self.auth)
			.field("local", &self.local)
			.finish()
	}
}

/// `POST /v1/image-digest` answer. A registry that cannot be asked is an error with a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDigestResult {
	/// `sha256:…` of the manifest (or the multi-platform index) the tag names.
	pub digest: String,
	/// The digests the local image is known by (an index and its platform manifest both
	/// count); empty when there is no local image.
	#[serde(default)]
	pub local_digests: Vec<String>,
}

/// Git credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitAuth {
	/// Public repository.
	None,
	/// SSH deploy key (PEM).
	SshKey {
		/// The private key.
		private_key: String,
	},
	/// HTTPS access token.
	HttpsToken {
		/// The token.
		token: String,
		/// The user name sent with it; `x-access-token` when absent. Gitea only accepts a token
		/// together with the login of the account it belongs to.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		username: Option<String>,
	},
}

/// Build strategy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Build {
	/// Build the Dockerfile at `path`, relative to the repo root.
	Dockerfile {
		/// Relative Dockerfile path.
		path: String,
	},
	/// Generate a Dockerfile with nixpacks.
	Nixpacks,
	/// Plan the build with Railpack and build the plan with `BuildKit`. Railpack writes no
	/// Dockerfile, so this is the one strategy that does not go through Podman's own build.
	Railpack,
	/// Run `build_command`, then serve `output_dir` with a static file server.
	Static(StaticSite),
}

/// A static site: a build step, then the directory it writes, served as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticSite {
	/// The image the build command runs in, for example `docker.io/library/node:lts-alpine`.
	pub builder_image: String,
	/// What builds the site, run with `sh` in the repository root. Empty: the repository
	/// already holds the files.
	#[serde(default)]
	pub build_command: String,
	/// The directory the site is in once built, relative to the repository root. `.` serves
	/// the whole repository.
	pub output_dir: String,
	/// An unknown path answers with `/index.html`, so a single-page app's own router can take
	/// it. Off: an unknown path is a 404.
	#[serde(default)]
	pub spa: bool,
}

impl StaticSite {
	/// The most a build command may hold.
	pub const MAX_COMMAND_BYTES: usize = 16 * 1024;

	/// Why this site cannot be built, in words for the person who configured it.
	///
	/// # Errors
	/// The builder image is not a plain reference, the command is too long, or the output
	/// directory is not inside the repository.
	pub fn check(&self) -> Result<(), String> {
		let image = &self.builder_image;
		let plain = |b: u8| {
			b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@')
		};
		if image.is_empty()
			|| image.starts_with('-')
			|| image.len() > 255
			|| !image.bytes().all(plain)
		{
			return Err(format!("{image:?} is not an image reference"));
		}
		if self.build_command.len() > Self::MAX_COMMAND_BYTES {
			return Err("the build command is too long".to_owned());
		}
		let dir = &self.output_dir;
		if dir.is_empty()
			|| dir.starts_with('/')
			|| dir.contains(['\0', '\n', '\r'])
			|| dir.split('/').any(|part| part == "..")
		{
			return Err(format!(
				"the output directory {dir:?} must be inside the repository"
			));
		}
		Ok(())
	}
}

/// How one image build runs: whether it may reuse layers, what it may use, and how big the
/// layer cache may stay afterwards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildOptions {
	/// Reuse the layers of earlier builds. `false` builds every step again.
	#[serde(default = "yes")]
	pub cache: bool,
	/// CPU cap of the build containers, in cores. `None`: no cap.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cpu_cores: Option<f64>,
	/// Memory cap of the build containers, in bytes. `None`: no cap.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub memory_bytes: Option<i64>,
	/// After the build the agent prunes the layer cache down to this many bytes. `None`:
	/// leave it alone.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_max_bytes: Option<u64>,
	/// Whether the clone may reach a repository on a private network (RFC 1918, CGNAT, unique
	/// local): the instance's `outbound_private` setting. Loopback and link-local addresses are
	/// never allowed. Absent in the payload of a control plane from before the check, which
	/// keeps what it did then: private addresses are allowed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allow_private_git: Option<bool>,
}

impl BuildOptions {
	/// Whether a clone may reach a repository on a private network. A control plane that does
	/// not say (one from before the check) never refused it, so neither does this.
	#[must_use]
	pub fn private_git_allowed(&self) -> bool {
		self.allow_private_git.unwrap_or(true)
	}
}

impl Default for BuildOptions {
	fn default() -> Self {
		Self {
			cache: true,
			cpu_cores: None,
			memory_bytes: None,
			cache_max_bytes: None,
			allow_private_git: None,
		}
	}
}

/// `POST /v1/build` body: clone and build an image, and keep it on this server (a build
/// server). The stream ends with [`Event::Built`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRequest {
	/// Service the image is for; the tag is `podkit-<service>:<short sha>`.
	pub service: String,
	/// `https://`, `ssh://` or scp-form url.
	pub repo_url: String,
	/// Branch or tag.
	pub git_ref: String,
	/// Build exactly this commit instead of the branch tip; see [`Source::Git`].
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub commit: Option<String>,
	/// Credentials for the clone.
	pub auth: GitAuth,
	/// How to build the image.
	pub build: Build,
	/// Cache and limits.
	#[serde(default)]
	pub options: BuildOptions,
	/// Build this staged archive instead of cloning: its path on the build server, with
	/// `commit` its SHA-256. Needs [`upload::FEATURE_UPLOAD`].
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub upload: Option<String>,
}

/// `GET /v1/build-cache` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCacheInfo {
	/// Bytes the cached layers take (layers that no tag and no container uses).
	pub bytes: u64,
	/// How many layers that is.
	pub layers: u32,
}

/// `POST /v1/build-cache/prune` body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCachePrune {
	/// Keep at most this many bytes; the oldest layers go first. 0 empties the cache.
	pub max_bytes: u64,
}

/// `POST /v1/build-cache/prune` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCachePruned {
	/// Layers removed.
	pub removed: u32,
	/// Bytes they took.
	pub freed_bytes: u64,
	/// What the cache takes now.
	pub remaining_bytes: u64,
}

/// `POST /v1/images/import` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageImported {
	/// Content id of the image, `sha256:…`.
	pub image_id: String,
}

/// The header `GET /v1/images/export` answers with: the content id of the image sent.
pub const IMAGE_ID_HEADER: &str = "x-podkit-image-id";

/// Traefik hosts for a service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Routing {
	/// Hosts served on the HTTP entrypoint.
	pub http_hosts: Vec<String>,
	/// Hosts served on the HTTPS entrypoint with ACME certs proven over HTTP-01.
	pub https_hosts: Vec<String>,
	/// Hosts served on the HTTPS entrypoint with certs proven over DNS-01, by the provider each
	/// names. A host `*.example.com` is a wildcard. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dns_hosts: Vec<DnsHost>,
	/// Hosts served only under a path prefix, each its own HTTPS router. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub paths: Vec<PathRoute>,
	/// The other spellings of custom domains that the `redirect_www` rule sends to the domain,
	/// chosen by the control plane among the names nobody else holds.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub www: Vec<WwwRedirect>,
	/// The HTTPS port of the ingress when it is not 443, for the redirects that name it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub https_port: Option<u16>,
	/// Who may reach the hosts and how; `None` adds no middleware. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub access: Option<AccessRules>,
	/// Hosts served on the proxy's private entrypoint ([`Ingress::private`]) to the proxy of
	/// another server, which holds their certificates and access rules. A name `*.example.com`
	/// is a wildcard. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub edge_hosts: Vec<String>,
	/// Hosts served through the server's Cloudflare Tunnel: a router on the tunnel entrypoint
	/// with no TLS, since Cloudflare serves HTTPS. Exact names only. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub tunnel_hosts: Vec<String>,
	/// Whether the proxy records each request of these hosts for the request log. Absent in
	/// older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub request_log: bool,
}

/// A host served under a path prefix: `host` and the requests whose path is `prefix` or below it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRoute {
	/// An exact host, never a wildcard.
	pub host: String,
	/// `/api`: slash-led segments, no trailing slash.
	pub prefix: String,
	/// Whether the service sees the path without the prefix.
	#[serde(default)]
	pub strip: bool,
	/// Id of the [`DnsResolver`] that proves the host's certificate; `None` is HTTP-01.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub provider: Option<i64>,
	/// The `Host` header the service sees in place of the one the client sent. Only for buckets,
	/// whose agent feature gates it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub upstream_host: Option<String>,
}

/// A host whose certificate a DNS provider proves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsHost {
	/// `app.example.com`, or `*.example.com` for a wildcard.
	pub host: String,
	/// Id of the [`DnsResolver`] in the [`Ingress`] that answers its challenge.
	pub provider: i64,
	/// The wildcard certificate (`*.example.com`) that already covers this host. The proxy asks
	/// for that one and never orders a certificate for the host, so any number of hosts under
	/// the wildcard share one order. Absent: the host gets a certificate of its own.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cert: Option<String>,
}

/// What Traefik does to requests before they reach a service: the middlewares the agent
/// writes as labels, in the order they run (IP lists, rate limit, basic auth, body size,
/// security headers).
#[allow(
	clippy::struct_excessive_bools,
	reason = "independent switches, each a middleware"
)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRules {
	/// Source ranges that may connect (CIDR or single addresses); empty allows everyone.
	#[serde(default)]
	pub allow: Vec<String>,
	/// Source ranges refused. Traefik has no deny list, so the agent subtracts these from
	/// `allow` (see [`cidr::effective_allow`]).
	#[serde(default)]
	pub deny: Vec<String>,
	/// Requests per second one client may average; `None` has no limit.
	#[serde(default)]
	pub rate_average: Option<u32>,
	/// Requests above the average a client may send in a burst.
	#[serde(default)]
	pub rate_burst: Option<u32>,
	/// `user:hash` entries for HTTP basic auth (a bcrypt hash); empty asks for no login.
	#[serde(default)]
	pub basic_auth: Vec<String>,
	/// HSTS, frame-deny, nosniff and a referrer policy on every response.
	#[serde(default)]
	pub security_headers: bool,
	/// Largest request body in bytes; `None` has no limit.
	#[serde(default)]
	pub max_body_bytes: Option<u64>,
	/// Send plain HTTP requests for the custom domains to HTTPS.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub redirect_https: bool,
	/// Send the other spelling of each custom domain (`www.` added or removed) to the domain.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub redirect_www: bool,
	/// 301 for the redirects above and below, 302 otherwise.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub redirect_permanent: bool,
	/// Redirects by regular expression over the whole URL, in order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub redirect_rules: Vec<RegexRedirect>,
	/// Headers added to every request on its way to the application; an empty value removes it.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub request_headers: BTreeMap<String, String>,
	/// Headers added to every response; an empty value removes it.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub response_headers: BTreeMap<String, String>,
	/// Traefik labels (`key=value`) an administrator set by hand, checked by
	/// [`access::check_raw_label`].
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub raw_labels: Vec<String>,
}

/// A name that is sent to a custom domain: the other spelling (`www.` added or removed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WwwRedirect {
	/// The name that is redirected; it gets a router and a certificate.
	pub from: String,
	/// The custom domain it goes to.
	pub to: String,
}

/// A redirect by regular expression: Traefik's `redirectregex` over the whole request URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegexRedirect {
	/// Go (RE2) syntax, matched against `scheme://host/path?query`.
	pub regex: String,
	/// Where to send the request; `${1}` is the first group.
	pub replacement: String,
}

impl AccessRules {
	/// Whether any middleware would be written.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.allow.is_empty()
			&& self.deny.is_empty()
			&& self.rate_average.is_none()
			&& self.basic_auth.is_empty()
			&& !self.security_headers
			&& self.max_body_bytes.is_none()
			&& !self.redirect_https
			&& !self.redirect_www
			&& self.redirect_rules.is_empty()
			&& self.request_headers.is_empty()
			&& self.response_headers.is_empty()
			&& self.raw_labels.is_empty()
	}
}

/// Where the storage of a [`VolumeMount`] comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VolumeSource {
	/// The Podman volume [`VolumeMount::name`]. Absent in older payloads.
	#[default]
	Named,
	/// The folder `subpath` under `root`, a directory an administrator registered. The agent
	/// refuses one that reaches it through a symlink, or that another container could swap.
	HostPath {
		/// Absolute path on the server.
		root: String,
		/// Relative to `root`; empty for the root itself.
		subpath: String,
		/// Relabel for `SELinux` (`:z`).
		#[serde(default)]
		relabel: bool,
	},
	/// Memory that dies with the container.
	Tmpfs {
		/// Size cap in MiB.
		size_mb: u32,
	},
}

impl VolumeSource {
	/// Whether this is a plain Podman volume, which every agent can mount.
	#[must_use]
	pub fn is_named(&self) -> bool {
		*self == Self::Named
	}
}

/// A volume mount.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMount {
	/// Podman volume name. For another source a name no Podman volume can have, so that an
	/// agent which does not know the field refuses it instead of creating a volume.
	pub name: String,
	/// Absolute mount path in the container.
	pub path: String,
	/// Mount read-only. Absent in older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub read_only: bool,
	/// What is mounted there.
	#[serde(default, skip_serializing_if = "VolumeSource::is_named")]
	pub source: VolumeSource,
}

/// `POST /v1/volume-sources/probe`: whether the agent's user can read `root`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeSourceRequest {
	/// Absolute path on the server.
	pub root: String,
}

/// A host port mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPort {
	/// Host port.
	pub host: u16,
	/// Container port.
	pub container: u16,
	/// TCP unless said otherwise. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Protocol::is_tcp")]
	pub protocol: Protocol,
	/// Host address to bind; all addresses when absent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub host_ip: Option<String>,
}

impl PublishedPort {
	/// A TCP port on every host address.
	#[must_use]
	pub fn tcp(host: u16, container: u16) -> Self {
		Self {
			host,
			container,
			protocol: Protocol::Tcp,
			host_ip: None,
		}
	}
}

/// Replacement strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
	/// Start the new container, then retire the old ones.
	Rolling,
	/// Retire the old containers first (required with volumes).
	Recreate,
}

/// The name of Traefik's container on a server.
pub const TRAEFIK_CONTAINER: &str = "podkit-traefik";
/// The name of podgate's container on a server.
pub const PODGATE_CONTAINER: &str = "podkit-podgate";
/// The port of Traefik's `tunnel` entrypoint, which `cloudflared` forwards to over the `podkit`
/// network. It is never published on the host.
pub const TUNNEL_PORT: u16 = 8081;

/// The reverse proxy a server runs in front of routed containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Proxy {
	/// Traefik.
	#[default]
	Traefik,
	/// podgate (experimental).
	Podgate,
}

impl Proxy {
	/// Serde's `skip_serializing_if` hands over a reference.
	#[allow(clippy::trivially_copy_pass_by_ref)]
	fn is_traefik(&self) -> bool {
		*self == Self::Traefik
	}

	/// The proxy's name as stored and as `INGRESS_PROXY` spells it.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Traefik => "traefik",
			Self::Podgate => "podgate",
		}
	}

	/// The proxy's name as the UI shows it.
	#[must_use]
	pub fn label(self) -> &'static str {
		match self {
			Self::Traefik => "Traefik",
			Self::Podgate => "podgate",
		}
	}
}

impl std::str::FromStr for Proxy {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s.trim().to_ascii_lowercase().as_str() {
			"traefik" => Ok(Self::Traefik),
			"podgate" => Ok(Self::Podgate),
			other => Err(format!(
				"invalid ingress proxy {other:?}; use traefik or podgate"
			)),
		}
	}
}

/// Ingress settings: ports, ACME contact and which proxy serves them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ingress {
	/// Host port for HTTP.
	pub http_port: u16,
	/// Host port for HTTPS.
	pub https_port: u16,
	/// ACME contact; `None` disables HTTPS.
	pub acme_email: Option<String>,
	/// Which proxy runs; absent in older payloads (Traefik).
	#[serde(default, skip_serializing_if = "Proxy::is_traefik")]
	pub proxy: Proxy,
	/// ACME directory URL the proxy orders from; `None` is Let's Encrypt production. For testing
	/// against a CA of your own such as pebble. Only read with `acme_email`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acme_directory: Option<String>,
	/// Absolute path, on the server that runs the proxy, of the PEM file with the root it
	/// trusts for `acme_directory`. Only read with `acme_directory`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acme_ca_file: Option<String>,
	/// The DNS providers ACME challenges can be answered with. Ids and versions only: the
	/// credentials travel once, as [`DnsCredentials`], and sit in files on the server.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dns: Vec<DnsResolver>,
	/// A second HTTP entrypoint on the server's private address, for the proxies of other
	/// servers that route to it. Absent: none, and nothing listens there.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub private: Option<PrivateEntry>,
}

/// The entrypoint a proxy offers to the proxies of other servers: HTTP, bound to one address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateEntry {
	/// The server's private address (a LAN or VPC IP). Nothing is bound to another address.
	pub host_ip: String,
	/// The port, on the host and in the proxy's container ([`PRIVATE_ENTRY_PORT`] by default).
	pub port: u16,
}

/// The port of [`PrivateEntry`] on every server.
pub const PRIVATE_ENTRY_PORT: u16 = 8480;

/// One routed service whose containers run on another server, as the proxy that is its edge
/// serves it (`PUT /v1/ingress/remote-routes`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteRoute {
	/// `app-{application_id}`: the name of the routers and the service.
	pub service: String,
	/// The routers: the custom domains, their certificates and the access rules. `http_hosts`
	/// and `edge_hosts` stay empty here: the first belongs to the server that runs the service.
	pub routing: Routing,
	/// `host:port` of the private entrypoint of the server that runs the service.
	pub backend: String,
	/// Path the proxy asks the backend, with the application's host; while it does not answer
	/// 2xx or 3xx the proxy answers 503 itself.
	pub health_path: String,
}

/// `PUT /v1/lease` body: the services that stop themselves when the control plane stops
/// renewing. Each call replaces the previous one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
	/// Seconds from receipt, on the agent's clock, until the lease lapses.
	pub ttl_s: u32,
	/// Services (`app-<id>`) that may only run while the lease holds. Only these are ever
	/// stopped by a lapse; databases and anything not listed are left alone.
	pub services: Vec<String>,
	/// Every application service that lives on this server, fenced or not. A held service that
	/// is in neither list now lives elsewhere and stays stopped until it is deleted; one that is
	/// here but no longer fenced (failover was turned off during the outage) is started again.
	#[serde(default)]
	pub resident: Vec<String>,
}

/// The whole table of one edge server: what its proxy routes to other servers. A push replaces
/// the previous one; a route left out is removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteRoutes {
	/// The proxy's settings, as a deploy sends them, so a server that only edges for others
	/// still has its certificate resolvers.
	pub ingress: Ingress,
	/// Every route this server is the edge of.
	pub routes: Vec<RemoteRoute>,
}

/// One DNS provider of an [`Ingress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsResolver {
	/// The provider's id on the control plane; its files are `dns/<id>/` on the server.
	pub id: i64,
	/// How it answers a challenge.
	pub kind: DnsKind,
	/// The zones it may answer challenges in, lower case.
	pub zones: Vec<String>,
	/// Counts up on every change of its credentials or settings. The ingress configuration
	/// hashes it, so a rotated credential replaces the proxy, and the agent compares it with
	/// the version of the files it holds.
	pub version: i64,
}

impl DnsResolver {
	/// The certificate resolver this provider is a Traefik one under.
	#[must_use]
	pub fn name(&self) -> String {
		format!("le-dns-{}", self.id)
	}
}

/// How a DNS-01 challenge gets answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DnsKind {
	/// An RFC 2136 dynamic update signed with a TSIG key.
	Rfc2136,
	/// A webhook that publishes and removes the TXT record.
	Webhook,
}

impl DnsKind {
	/// The name stored and shown.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Rfc2136 => "rfc2136",
			Self::Webhook => "webhook",
		}
	}
}

/// What a DNS provider needs to answer a challenge, minus its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DnsConfig {
	/// An RFC 2136 update.
	Rfc2136 {
		/// `host` or `host:port` of the name server that takes the update.
		server: String,
		/// The TSIG key's name.
		key_name: String,
		/// `hmac-sha256`, `hmac-sha384` or `hmac-sha512`.
		algorithm: String,
	},
	/// A webhook.
	Webhook {
		/// The base URL; the solver appends the action.
		url: String,
	},
}

impl DnsConfig {
	/// Which kind of provider this configures.
	#[must_use]
	pub fn kind(&self) -> DnsKind {
		match self {
			Self::Rfc2136 { .. } => DnsKind::Rfc2136,
			Self::Webhook { .. } => DnsKind::Webhook,
		}
	}

	/// Whether a provider of this kind cannot work without its secret.
	#[must_use]
	pub fn needs_secret(&self) -> bool {
		matches!(self, Self::Rfc2136 { .. })
	}
}

/// The TSIG secret or webhook password of a DNS provider. `Debug` never shows it, so a log line or a
/// panic message that holds one stays clean.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DnsSecret(String);

impl DnsSecret {
	/// Wraps a secret as it was typed.
	#[must_use]
	pub fn new(secret: String) -> Self {
		Self(secret)
	}

	/// The secret itself. Only where it is written to its file.
	#[must_use]
	pub fn expose(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Debug for DnsSecret {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("DnsSecret(<redacted>)")
	}
}

/// The run token of a Cloudflare Tunnel. `Debug` never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TunnelSecret(String);

impl TunnelSecret {
	/// Wraps a token as Cloudflare issued it.
	#[must_use]
	pub fn new(token: String) -> Self {
		Self(token)
	}

	/// The token itself. Only where it is written to its file.
	#[must_use]
	pub fn expose(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Debug for TunnelSecret {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("TunnelSecret(<redacted>)")
	}
}

/// `PUT /v1/tunnel`: the token `cloudflared` runs with. The agent keeps it in a file and runs
/// the `podkit-cloudflared` container; `DELETE /v1/tunnel` removes both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelCredentials {
	/// The tunnel's run token.
	pub token: TunnelSecret,
}

/// `GET /v1/tunnel`: whether the server holds a tunnel token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelHeld {
	/// A token is in the data directory.
	pub held: bool,
}

/// `PUT /v1/dns-providers/{id}`: a provider's settings and secret, sent when they are saved and
/// when a server needs them again. Never part of an [`Ingress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsCredentials {
	/// The provider's id.
	pub id: i64,
	/// Its version; the ingress names the one it wants.
	pub version: i64,
	/// The zones it answers challenges in.
	pub zones: Vec<String>,
	/// Its settings, minus the secret.
	pub config: DnsConfig,
	/// Required for [`DnsKind::Rfc2136`], optional for a webhook without authentication.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret: Option<DnsSecret>,
}

/// A DNS provider a server holds, as `GET /v1/dns-providers` lists it: what the control plane
/// compares with what the server should hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsHeld {
	/// The provider's id.
	pub id: i64,
	/// The version of the credentials the server holds.
	pub version: i64,
}

/// `POST /v1/dns-providers/{id}/test`: what to publish a test record in, and for which proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsTestRequest {
	/// One of the provider's zones: the record is `_acme-challenge-podkit-test.<zone>`.
	pub zone: String,
	/// The proxy the server runs, which decides how a webhook is called: Traefik sends basic
	/// authentication (user `podkit`), podgate a bearer token.
	pub proxy: Proxy,
}

/// The steps of a provider test, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DnsTestStepKind {
	/// The name server is not on this host (RFC 2136, rootless Podman only).
	Reachable,
	/// Ask the name server which zone the record belongs to (RFC 2136).
	Zone,
	/// Add the TXT record.
	Publish,
	/// See the record on the name server.
	Visible,
	/// Remove the record.
	Remove,
	/// See that the record is gone.
	Gone,
	/// A step a newer agent runs and this build does not know.
	#[serde(other)]
	Unknown,
}

/// How a step of a provider test went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DnsTestStatus {
	/// It worked.
	Ok,
	/// It worked, with a limit `detail` explains; the test is not failed by it.
	Warning,
	/// It did not; `detail` says why, in words.
	Failed,
	/// It could not be checked or an earlier step failed; `detail` says which.
	Skipped,
	/// A status a newer agent reports and this build does not know. Never counts as a success.
	#[serde(other)]
	Unknown,
}

/// One step of a provider test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsTestStep {
	/// Which step.
	pub step: DnsTestStepKind,
	/// How it went.
	pub status: DnsTestStatus,
	/// What happened, or why it failed.
	pub detail: String,
}

/// The answer of a provider test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsTestReport {
	/// The record's name.
	pub record: String,
	/// Its value, so that a record left behind can be found.
	pub value: String,
	/// What ran.
	pub steps: Vec<DnsTestStep>,
	/// The record was published and its removal failed or could not be confirmed.
	pub left_behind: bool,
}

impl DnsTestReport {
	/// Whether every step that ran worked, and the record is not left behind. A step whose
	/// status this build cannot read does not count as worked.
	#[must_use]
	pub fn ok(&self) -> bool {
		!self.left_behind
			&& self
				.steps
				.iter()
				.all(|s| !matches!(s.status, DnsTestStatus::Failed | DnsTestStatus::Unknown))
	}
}

/// One line of an agent stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
	/// Output line.
	Log {
		/// Source stream.
		stream: Stream,
		/// The line, without trailing newline.
		line: String,
	},
	/// Progress marker.
	Phase {
		/// The phase entered.
		phase: Phase,
	},
	/// Bytes of a model download written so far; not terminal.
	Progress {
		/// Size of the download volume's contents.
		bytes: u64,
	},
	/// Terminal: deploy succeeded.
	Deployed {
		/// New container id.
		container_id: String,
		/// Image the container runs.
		image: String,
		/// Built commit, for git sources.
		commit_sha: Option<String>,
	},
	/// Terminal: an image was built and is on this server (`POST /v1/build`).
	Built {
		/// The image reference.
		image: String,
		/// The commit that was built.
		commit_sha: String,
	},
	/// Terminal: dump file written on the agent host.
	DumpWritten {
		/// Path of the gzip file.
		path: String,
		/// Compressed size in bytes.
		size: u64,
		/// Hex SHA-256 of the compressed file.
		sha256: String,
		/// The file is age-encrypted to the request's `age_recipient`. An agent that predates
		/// the field leaves this `false`, so a caller that asked for encryption can refuse the file.
		#[serde(default)]
		encrypted: bool,
	},
	/// Terminal: a volume was archived to a gzip file on the agent host.
	VolumeDumped {
		/// Path of the gzip file.
		path: String,
		/// Compressed size in bytes.
		size: u64,
		/// Hex SHA-256 of the compressed file.
		sha256: String,
		/// Entries (files, directories, links) in the tar stream.
		entries: u64,
		/// Bytes of the tar stream before compression.
		raw_bytes: u64,
	},
	/// Terminal: every part of a multipart upload is stored.
	PartsUploaded {
		/// The `ETag` response header of each part, in part order.
		etags: Vec<String>,
	},
	/// Terminal: a `pg_basebackup` was written and uploaded (`POST /v1/pitr/{container}/base`).
	BaseBackedUp {
		/// Compressed size in bytes.
		size: u64,
		/// Hex SHA-256 of the compressed file.
		sha256: String,
		/// The first WAL segment a restore from it needs, from its `backup_label`.
		start_segment: String,
	},
	/// Terminal: success without payload.
	Done,
	/// Terminal: the user tables of a database were counted (`POST /v1/backups/count`), or a
	/// restore drill restored the dump and counted what it found (`POST /v1/backups/drill`).
	TablesCounted {
		/// Tables (Postgres, `MySQL`) or collections (`MongoDB`), system ones left out.
		tables: u64,
	},
	/// Terminal: a scheduled task's command ran to its end; zero is success.
	Exited {
		/// The command's exit code.
		code: i64,
	},
	/// Terminal: failure.
	Failed {
		/// Human-readable cause.
		message: String,
	},
	/// An event a newer agent sends and this build does not know. It is skipped: it neither ends the stream nor counts as success.
	#[serde(other)]
	Unknown,
}

impl Event {
	/// True for the events that end a stream.
	#[must_use]
	pub fn is_terminal(&self) -> bool {
		matches!(
			self,
			Self::Deployed { .. }
				| Self::Built { .. }
				| Self::DumpWritten { .. }
				| Self::Done
				| Self::Exited { .. }
				| Self::VolumeDumped { .. }
				| Self::PartsUploaded { .. }
				| Self::BaseBackedUp { .. }
				| Self::TablesCounted { .. }
				| Self::Failed { .. }
		)
	}
}

/// Origin of a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
	/// Process stdout.
	Stdout,
	/// Process stderr.
	Stderr,
	/// Generated by podkit.
	System,
	/// A request the proxy served, forwarded from the request log.
	Request,
	/// A stream a newer agent tags a line with and this build does not know.
	#[serde(other)]
	Unknown,
}

/// Deploy phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
	/// Cloning the repository.
	Cloning,
	/// Building the image.
	Building,
	/// Running the application's pre-deploy command in the new image.
	#[serde(rename = "predeploy")]
	PreDeploy,
	/// Creating and starting the container.
	Starting,
	/// Waiting for the container to stay up.
	HealthCheck,
	/// Retiring old containers.
	Swapping,
	/// A canary revision serves a share of the traffic while podgate judges it.
	Canary,
	/// A phase a newer agent reports and this build does not know.
	#[serde(other)]
	Unknown,
}

/// `GET /v1/containers` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerInfo {
	/// Container id.
	pub id: String,
	/// Container name.
	pub name: String,
	/// Current state.
	pub state: ContainerState,
	/// Exit code once exited.
	pub exit_code: Option<i64>,
	/// The supervisor stopped restarting it.
	pub gave_up: bool,
	/// The agent stopped it because its application sleeps when idle, and it starts again on the
	/// next request. Absent from an older agent.
	#[serde(default)]
	pub sleeping: bool,
}

/// What podgate told the agent that a control plane may act on. Unknown kinds of a newer agent
/// read as [`Self::Other`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PodgateEvent {
	/// A request reached a sleeping application and the agent started its containers.
	WakeRequested {
		/// podgate's app id (`podkit-app-7`).
		app: String,
	},
	/// An application had no request for its idle time and the agent stopped its containers.
	AppIdle {
		/// podgate's app id.
		app: String,
	},
	/// A canary revision breached its error budget and podgate pulled it back.
	CanaryRegressed {
		/// podgate's app id.
		app: String,
		/// The canary revision (`d-<deployment id>`).
		revision: String,
		/// Its `5xx` per thousand requests over the judged window.
		error_permille: u64,
	},
	/// A draining revision has no request in flight any more.
	RevisionDrained {
		/// podgate's app id.
		app: String,
		/// The drained revision.
		revision: String,
	},
	/// A kind this build does not know.
	#[serde(other)]
	Other,
}

/// One entry of the agent's podgate event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodgateEventRecord {
	/// Position in this boot's log, from 1.
	pub seq: u64,
	/// When the agent handled it, Unix seconds.
	pub at: u64,
	/// What happened.
	pub event: PodgateEvent,
}

/// `GET /v1/podgate/events?after=<seq>` answers `200` with this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodgateEvents {
	/// Changes whenever the agent restarts, which also restarts `seq`.
	pub boot_id: String,
	/// The newest `seq` in the log, `0` when it holds nothing yet. Ask `after` beyond it to read
	/// only this and start from now.
	#[serde(default)]
	pub latest: u64,
	/// The events with `seq` above `after`, oldest first.
	pub events: Vec<PodgateEventRecord>,
}

/// The `410` body of `GET /v1/podgate/events`: `after` is older than the log keeps, or from
/// another boot. Start again from the newest event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodgateEventsGone {
	/// The agent's current boot.
	pub boot_id: String,
	/// The oldest `seq` still kept.
	pub oldest: u64,
}

/// Container state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerState {
	/// Created, never started.
	Created,
	/// Running.
	Running,
	/// Paused.
	Paused,
	/// Restarting.
	Restarting,
	/// Exited.
	Exited,
	/// Dead.
	Dead,
	/// Anything else Podman reports.
	#[serde(other)]
	Unknown,
}

/// Podman's verdict of a container's health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
	/// The check has not passed yet.
	Starting,
	/// The check passes.
	Healthy,
	/// The check failed `retries` times in a row.
	Unhealthy,
	/// A health state a newer agent reports and this build does not know. Never counts as healthy.
	#[serde(other)]
	Unknown,
}

/// `GET /v1/containers/{id}/health` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerHealth {
	/// Container id.
	pub id: String,
	/// Container name.
	pub name: String,
	/// Current state.
	pub state: ContainerState,
	/// Exit code once exited.
	pub exit_code: Option<i64>,
	/// `None` when the container has no health check (or it is `NONE`).
	pub health: Option<HealthStatus>,
	/// The supervisor stopped restarting it.
	pub gave_up: bool,
	/// Times the supervisor restarted it recently (its failure window). Absent from older
	/// agents.
	#[serde(default)]
	pub restarts: u32,
}

/// Database engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
	/// `PostgreSQL`.
	Postgres,
	/// `MySQL`.
	Mysql,
	/// `MongoDB`.
	Mongodb,
	/// Redis.
	Redis,
}

impl Engine {
	/// Shell command that writes a logical dump to stdout. `None` for Redis.
	#[must_use]
	pub fn dump_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => {
				Some(r#"pg_dump --clean --if-exists --no-owner -U "$POSTGRES_USER" "$POSTGRES_DB""#)
			}
			Self::Mysql => Some(
				r#"mysqldump -uroot -p"$MYSQL_ROOT_PASSWORD" --single-transaction --set-gtid-purged=OFF --routines --triggers --databases "$MYSQL_DATABASE""#,
			),
			Self::Mongodb => Some(
				r#"mongodump --archive -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin"#,
			),
			Self::Redis => None,
		}
	}

	/// Shell command that restores a dump read from stdin. `None` for Redis.
	#[must_use]
	pub fn restore_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => {
				Some(r#"psql -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB""#)
			}
			Self::Mysql => Some(r#"mysql -uroot -p"$MYSQL_ROOT_PASSWORD""#),
			Self::Mongodb => Some(
				r#"mongorestore --archive --drop -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin"#,
			),
			Self::Redis => None,
		}
	}

	/// Shell command that prints `connections|size|operations|memory` on one line, an empty
	/// field where the engine has no cheap answer. It runs inside the database container, so
	/// it reads the credentials from the container's own environment and sends none over
	/// the wire; every query only reads.
	///
	/// Sources: `PostgreSQL` `pg_stat_database`
	/// (<https://www.postgresql.org/docs/current/monitoring-stats.html>), `MySQL` status
	/// variables (<https://dev.mysql.com/doc/refman/9.0/en/server-status-variables.html>),
	/// `MongoDB` `serverStatus` and `dbStats`
	/// (<https://www.mongodb.com/docs/manual/reference/command/serverStatus/>), Redis `INFO`
	/// (<https://redis.io/docs/latest/commands/info/>).
	#[must_use]
	pub fn stats_cmd(self) -> &'static str {
		match self {
			Self::Postgres => {
				r#"PGOPTIONS='-c default_transaction_read_only=on -c search_path=pg_catalog,pg_temp' psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atq -c "SELECT numbackends || '|' || pg_database_size(datname) || '|' || (xact_commit + xact_rollback) || '|' FROM pg_stat_database WHERE datname = current_database()""#
			}
			Self::Mysql => {
				r#"MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot -N -B -e "SET SESSION TRANSACTION READ ONLY; SELECT CONCAT_WS('|', (SELECT VARIABLE_VALUE FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Threads_connected'), (SELECT COALESCE(SUM(data_length + index_length), 0) FROM information_schema.tables WHERE table_schema = '$MYSQL_DATABASE'), (SELECT VARIABLE_VALUE FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Questions'), '')""#
			}
			Self::Mongodb => {
				r#"mongosh --quiet -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --eval 'const s = db.serverStatus(); const d = db.getSiblingDB(process.env.MONGO_INITDB_DATABASE || "admin").stats(); const ops = Object.values(s.opcounters).reduce((a, b) => a + Number(b), 0); print([s.connections.current, d.dataSize, ops, Number(s.mem.resident) * 1048576].join("|"))'"#
			}
			Self::Redis => {
				r#"REDISCLI_AUTH="$REDIS_PASSWORD" redis-cli INFO | tr -d '\r' | awk -F: '/^connected_clients:/{c=$2} /^used_memory:/{m=$2} /^total_commands_processed:/{o=$2} END{print c "||" o "|" m}'"#
			}
		}
	}

	/// Shell command that writes the dump a project bundle carries, to be restored into a
	/// database with another password: no users, roles or grants. `None` for Redis.
	///
	/// `mongodump` cannot leave one database's collections out of an archive, so the `MongoDB`
	/// dump is a tar of its directory output with `admin.system.*` (users, roles) removed.
	#[must_use]
	pub fn bundle_dump_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => Some(
				r#"pg_dump --clean --if-exists --no-owner --no-privileges -U "$POSTGRES_USER" "$POSTGRES_DB""#,
			),
			Self::Mongodb => Some(
				r#"d=$(mktemp -d) && trap 'rm -rf "$d"' EXIT && mongodump -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --out="$d" >&2 && rm -f "$d"/admin/system.* && tar -cf - -C "$d" ."#,
			),
			Self::Mysql | Self::Redis => self.dump_cmd(),
		}
	}

	/// Shell command that restores what [`Engine::bundle_dump_cmd`] wrote, read from stdin.
	#[must_use]
	pub fn bundle_restore_cmd(self) -> Option<&'static str> {
		match self {
			// A subshell, so that a redirect of stdin after it reaches `tar`.
			Self::Mongodb => Some(
				r#"(d=$(mktemp -d) && trap 'rm -rf "$d"' EXIT && tar -xf - -C "$d" && cat >/dev/null && mongorestore --drop -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin "$d")"#,
			),
			Self::Postgres | Self::Mysql | Self::Redis => self.restore_cmd(),
		}
	}

	/// Object-key extension of a dump.
	#[must_use]
	pub fn dump_ext(self) -> Option<&'static str> {
		match self {
			Self::Postgres | Self::Mysql => Some("sql.gz"),
			Self::Mongodb => Some("archive.gz"),
			Self::Redis => None,
		}
	}

	/// Shell command that prints the number of user tables (collections for `MongoDB`) as
	/// the last line of its output. It only reads, and it runs inside the database
	/// container with the credentials of the container's own environment. `None` for Redis,
	/// which has no backups to compare against.
	///
	/// Sources: `pg_class` (<https://www.postgresql.org/docs/current/catalog-pg-class.html>),
	/// `MySQL` `information_schema.TABLES`
	/// (<https://dev.mysql.com/doc/refman/9.0/en/information-schema-tables-table.html>),
	/// `MongoDB` `listDatabases` and `listCollections`
	/// (<https://www.mongodb.com/docs/manual/reference/command/listDatabases/>).
	#[must_use]
	pub fn count_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => Some(
				r#"PGOPTIONS='-c default_transaction_read_only=on -c search_path=pg_catalog,pg_temp' psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atq -c "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%'""#,
			),
			Self::Mysql => Some(
				r#"mysql -uroot -p"$MYSQL_ROOT_PASSWORD" -N -B -e "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'" "$MYSQL_DATABASE""#,
			),
			Self::Mongodb => Some(
				r#"mongosh --quiet -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --eval 'let n = 0; db.adminCommand({ listDatabases: 1, nameOnly: true }).databases.forEach((d) => { if (!["admin", "local", "config"].includes(d.name)) { n += db.getSiblingDB(d.name).getCollectionNames().filter((c) => !c.startsWith("system.")).length } }); print(n)'"#,
			),
			Self::Redis => None,
		}
	}

	/// Shell command that exits 0 once the engine accepts connections from its final server
	/// process. The official images run a temporary server while they initialise; it listens
	/// on a socket only (Postgres, `MySQL`) or on `127.0.0.1` without `--bind_ip_all`
	/// (`MongoDB`), so asking over TCP, or asking how it was started, tells the two apart.
	/// `None` for Redis.
	#[must_use]
	pub fn ready_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => {
				Some(r#"pg_isready -q -h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB""#)
			}
			Self::Mysql => {
				Some(r#"mysqladmin ping --silent -h 127.0.0.1 -uroot -p"$MYSQL_ROOT_PASSWORD""#)
			}
			Self::Mongodb => Some(
				r#"mongosh --quiet --host 127.0.0.1 -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --eval 'const o = db.adminCommand({ getCmdLineOpts: 1 }); quit(o.parsed && o.parsed.net && o.parsed.net.bindIpAll ? 0 : 1)'"#,
			),
			Self::Redis => None,
		}
	}
}

/// Reads the output of [`Engine::count_cmd`]: the last non-empty line, a whole number.
///
/// # Errors
/// A message that quotes (a bounded part of) what was printed instead.
pub fn parse_table_count(output: &str) -> Result<u64, String> {
	let line = output
		.lines()
		.map(str::trim)
		.rfind(|l| !l.is_empty())
		.ok_or_else(|| "the table count printed nothing".to_owned())?;
	line.parse::<u64>().map_err(|_| {
		let shown: String = line.chars().take(120).collect();
		format!("the table count printed {shown:?}, not a number")
	})
}

/// `POST /v1/backups/dump` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DumpRequest {
	/// Write [`Engine::bundle_dump_cmd`]'s dump, for a project bundle.
	#[serde(default)]
	pub bundle: bool,
	/// Names the dump file `<data_dir>/backups/{backup_id}.gz`.
	pub backup_id: i64,
	/// Container to exec in.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
	/// Postgres only: dump `access.database` as `access.user` instead of reading
	/// `POSTGRES_USER` and `POSTGRES_DB` from the container's environment.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub access: Option<DumpAccess>,
	/// Public age recipient the agent encrypts the gzip to, so the agent never holds a key that
	/// opens it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub age_recipient: Option<String>,
}

/// Who a Postgres dump runs as, and which database it reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DumpAccess {
	/// Postgres role to connect as.
	pub user: String,
	/// Database to dump.
	pub database: String,
}

/// `POST /v1/backups/upload` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadRequest {
	/// Dump file path returned in [`Event::DumpWritten`].
	pub path: String,
	/// Presigned PUT url.
	pub url: String,
}

/// `POST /v1/backups/restore` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRequest {
	/// Container to exec in.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
	/// Presigned GET url of the gzip dump.
	pub url: String,
}

/// `POST /v1/backups/count` body. Streams [`Event::TablesCounted`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountRequest {
	/// Container to exec in; the command only reads.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
}

/// `POST /v1/backups/drill` body: restore a dump into a throwaway container of the
/// database's engine and count what came back. The container is private to the drill: no
/// network, no published port, no named volume, resource limits, and it is removed whatever
/// happens. Streams [`Event::Log`], then [`Event::TablesCounted`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrillRequest {
	/// Names the container `podkit-drill-{drill_id}`.
	pub drill_id: i64,
	/// Engine of the database.
	pub engine: Engine,
	/// The same image (engine and version) the database runs.
	pub image: String,
	/// The engine's environment, as the database gets it, so the dump's owners and users
	/// exist in the copy.
	pub env: Vec<(String, String)>,
	/// Overrides the image command, as for the database.
	pub command: Option<Vec<String>>,
	/// Memory limit in bytes.
	pub memory_bytes: i64,
	/// CPU limit in cores.
	pub cpu_cores: f64,
	/// Seconds to wait for the engine to accept connections.
	pub ready_timeout_s: u32,
	/// Presigned GET url of the gzip dump. Empty for a point-in-time drill, which restores
	/// [`DrillRequest::pitr`] instead.
	pub url: String,
	/// Restore a base backup and WAL to a time into the copy's own volumes.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pitr: Option<PitrPlan>,
}

/// One WAL object a point-in-time restore replays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalObject {
	/// The segment's file name, as Postgres archived it.
	pub name: String,
	/// Presigned GET url of the gzip object.
	pub url: String,
}

/// What a point-in-time restore needs: the base backup, the WAL after it and the time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrPlan {
	/// Presigned GET url of the gzip tar `pg_basebackup` wrote.
	pub base_url: String,
	/// The WAL segments, in order.
	pub wal: Vec<WalObject>,
	/// Where recovery stops, as `YYYY-MM-DD HH:MM:SS.ffffff+00`. `None` replays the whole
	/// archive and promotes at its end.
	#[serde(default)]
	pub target_time: Option<String>,
	/// Where the image keeps the data directory's mount, as for the database.
	pub data_path: String,
}

/// `POST /v1/pitr/restore` body: builds the data volume of a database from a base backup and
/// WAL, and leaves it set to recover to `plan.target_time` when its container starts. The WAL
/// goes into `wal_volume`, which the container mounts at `/wal-restore` while it recovers.
/// Streams [`Event::Log`], then [`Event::Done`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrRestoreRequest {
	/// The database's image, which has the `tar` and the `postgres` user the data needs.
	pub image: String,
	/// Podman volume that becomes the data directory.
	pub data_volume: String,
	/// Podman volume that receives the WAL.
	pub wal_volume: String,
	/// The base backup, the WAL and the time.
	pub plan: PitrPlan,
}

/// `POST /v1/pitr/relax` body: after a server stopped because the WAL it was given ends before
/// the target time, either add the WAL that follows it (`wal` is not empty) so that the next
/// start can read on, or drop the target from its data directory so that the next start
/// replays what there is and promotes. Refused unless the server's log says that is why it
/// stopped. Streams [`Event::Log`], then [`Event::Done`] or [`Event::Failed`].
///
/// An agent from before `wal` existed ignores it and drops the target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrRelaxRequest {
	/// The database's service name, such as `db-12`.
	pub service: String,
	/// The database's image.
	pub image: String,
	/// Podman volume of the data directory.
	pub data_volume: String,
	/// Where the image mounts it.
	pub data_path: String,
	/// Podman volume that holds the WAL of the restore; needed with `wal`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wal_volume: Option<String>,
	/// WAL to add to `wal_volume`, in order. The target is kept.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub wal: Vec<WalObject>,
}

/// `POST /v1/pitr/{container}/base` body. Streams [`Event::Log`], then
/// [`Event::BaseBackedUp`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrBaseRequest {
	/// Presigned PUT url of the gzip tar.
	pub url: String,
}

/// `POST /v1/pitr/{container}/finish` body: wait until the server has replayed its WAL and
/// promoted, then drop the settings of the recovery. Streams [`Event::Log`], then
/// [`Event::Done`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrFinishRequest {
	/// Seconds to wait.
	pub timeout_s: u32,
}

/// A WAL file in a database's spool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalSegment {
	/// File name, as Postgres archived it.
	pub name: String,
	/// Unix seconds the file was written, which is when Postgres finished the segment.
	pub modified: i64,
}

/// `GET /v1/pitr/{container}/wal`: the complete files waiting in the spool, by name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalList {
	/// Segments in name order.
	pub segments: Vec<WalSegment>,
}

/// One segment to ship.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalShip {
	/// File name in the spool.
	pub name: String,
	/// Presigned PUT url of the gzip object.
	pub url: String,
}

/// `POST /v1/pitr/{container}/wal/ship` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalShipRequest {
	/// The segments to compress, upload and remove from the spool.
	pub segments: Vec<WalShip>,
}

/// How shipping one segment went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalShipResult {
	/// File name in the spool.
	pub name: String,
	/// Why it was not shipped; `None` when it is stored and gone from the spool.
	pub error: Option<String>,
}

/// The answer to [`WalShipRequest`], one result per segment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalShipped {
	/// In request order.
	pub results: Vec<WalShipResult>,
}

/// `POST /v1/volume-backups/dump` body. Streams [`Event::Log`], then
/// [`Event::VolumeDumped`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeDumpRequest {
	/// Names the archive file `<data_dir>/backups/{backup_id}.tar.gz`.
	pub backup_id: i64,
	/// Podman volume to archive; mounted read-only into a helper container.
	pub volume: String,
}

/// `POST /v1/volume-backups/upload` body: the file is sent as the parts of an
/// S3 multipart upload the control plane created, then deleted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadPartsRequest {
	/// Archive path returned in [`Event::VolumeDumped`].
	pub path: String,
	/// Bytes of every part but the last, which takes the rest.
	pub part_size: u64,
	/// Presigned `UploadPart` urls, in part order.
	pub urls: Vec<String>,
}

/// `POST /v1/volume-backups/restore` body. Streams [`Event::Log`], then
/// [`Event::Done`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeRestoreRequest {
	/// Podman volume to fill; created when missing.
	pub volume: String,
	/// Presigned GET url of the gzip archive.
	pub url: String,
	/// Hex SHA-256 the downloaded archive must have; checked before anything is
	/// deleted from the volume.
	pub sha256: String,
	/// Empty the volume before extracting.
	pub wipe: bool,
}

/// `POST /v1/model-downloads` body. Streams [`Event::Log`] and
/// [`Event::Progress`], then [`Event::Done`] or [`Event::Failed`].
///
/// Running it again for the same `volume` resumes: the volume keeps the files
/// and the partial downloads.
#[derive(Clone, Serialize, Deserialize)]
pub struct ModelDownloadRequest {
	/// Podman volume that receives the files; created when missing.
	pub volume: String,
	/// Hugging Face repo id, `owner/name`.
	pub repo: String,
	/// Branch, tag or commit.
	pub revision: String,
	/// `hf download --include` patterns; empty downloads the whole repo.
	pub include: Vec<String>,
	/// Hugging Face token for gated repos. Passed to the container in its
	/// environment; the agent never logs it.
	pub token: Option<String>,
}

impl std::fmt::Debug for ModelDownloadRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ModelDownloadRequest")
			.field("volume", &self.volume)
			.field("repo", &self.repo)
			.field("revision", &self.revision)
			.field("include", &self.include)
			.field("token", &self.token.as_ref().map(|_| "<redacted>"))
			.finish()
	}
}

/// `POST /v1/cron/run` body. Streams [`Event::Log`] lines of the command's output, then
/// [`Event::Exited`] with its exit code, or [`Event::Failed`] when it could not be run.
///
/// Dropping the connection stops the command: an exec is killed, a container is removed.
#[derive(Clone, Serialize, Deserialize)]
pub struct CronRunRequest {
	/// Names the pid file of an exec and the container of a one-shot run.
	pub run_id: i64,
	/// What to run, and where.
	pub target: CronTarget,
}

impl std::fmt::Debug for CronRunRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The environment of a container task carries secrets.
		f.debug_struct("CronRunRequest")
			.field("run_id", &self.run_id)
			.finish_non_exhaustive()
	}
}

/// Where a scheduled command runs.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CronTarget {
	/// Inside a running container, as `sh -c <command>`.
	Exec {
		/// Container name or id.
		container: String,
		/// The shell command.
		command: String,
	},
	/// In a new container of `image`, removed afterwards.
	Container {
		/// Image reference; pulled when the server does not have it.
		image: String,
		/// Registry credentials for the pull.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		auth: Option<RegistryAuth>,
		/// The shell command; replaces the image's entrypoint and command.
		command: String,
		/// Container environment.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		env: Vec<(String, String)>,
		/// Networks to join, the first being where it lives. Without aliases.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		attach: Vec<NetworkAttach>,
		/// Memory limit in bytes.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		memory_bytes: Option<i64>,
		/// CPU limit in cores.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		cpu_cores: Option<f64>,
		/// Volumes to mount, as the application has them.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		volumes: Vec<VolumeMount>,
		/// Outbound limits of a limited team's container; `None` for any other team.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		egress: Option<Box<Egress>>,
	},
}

/// `POST /v1/probes` body: one HTTP request to a container's port, made from
/// a throwaway container on the `podkit` network so it works with rootless
/// Podman, where the host cannot reach container addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRequest {
	/// Container to check; the request goes to it.
	pub container_id: String,
	/// DNS name on the `podkit` network (one of the container's aliases).
	pub host: String,
	/// Port inside the container.
	pub port: u16,
	/// `GET` or `POST`.
	pub method: String,
	/// Path and query, starting with `/`.
	pub path: String,
	/// Request body, sent as JSON for `POST`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub body: Option<String>,
	/// Seconds before the request is given up on.
	pub timeout_s: u32,
}

/// `POST /v1/probes` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResponse {
	/// False when the container has exited; no request was made then.
	pub running: bool,
	/// HTTP status, or `None` when nothing answered (connection refused, timeout).
	pub status: Option<u16>,
	/// Start of the response body or the transport error.
	pub detail: String,
}

/// The sidecar gateway's container name on the `podkit` network, and the DNS
/// name containers reach it by.
pub const GATEWAY_HOST: &str = "llm.podkit.internal";
/// Port the gateway listens on inside its container.
pub const GATEWAY_PORT: u16 = 8088;

/// One model a gateway key may use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayModel {
	/// Server-side model id; usage is reported against it.
	pub model_id: i64,
	/// The `model` clients send.
	pub name: String,
	/// DNS name of the engine container on the `podkit` network.
	pub host: String,
	/// Port the engine listens on.
	pub port: u16,
	/// Whether OpenAI-style streaming requests may get `stream_options.include_usage` added.
	pub stream_usage: bool,
}

/// One gateway key and the models it may use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayKey {
	/// Hex SHA-256 of the key; the key itself never reaches the agent.
	pub key_hash: String,
	/// Models the key may use.
	pub models: Vec<GatewayModel>,
}

/// `PUT /v1/gateway/config` body: every key of the server and what it routes to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayConfig {
	/// All keys. An empty list stops serving everyone.
	pub keys: Vec<GatewayKey>,
	/// Models that exist on the server but belong to no key above, by name.
	/// Only used to tell "not allowed" (403) from "unknown" (404).
	#[serde(default)]
	pub other_models: Vec<String>,
	/// Networks the sidecar must be on: those of the apps that use a model
	/// and of the models. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub networks: Vec<String>,
	/// Keys of application-to-MCP-server links, one server each. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub mcp_keys: Vec<GatewayMcpKey>,
	/// Names of the MCP servers on the server that belong to no key above.
	/// Only used to tell "not allowed" (403) from "unknown" (404).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub other_mcp: Vec<String>,
}

/// One MCP server the gateway forwards `/mcp/<name>` to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayMcp {
	/// Server-side id of the MCP server's application; usage is reported against it.
	pub server_id: i64,
	/// The `<name>` in `/mcp/<name>`.
	pub name: String,
	/// DNS name of the MCP server's container on its environment network.
	pub host: String,
	/// Port it listens on.
	pub port: u16,
	/// Path of its streamable HTTP endpoint, e.g. `/mcp`.
	pub path: String,
}

/// The key of one link, and the one MCP server it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayMcpKey {
	/// Hex SHA-256 of the key.
	pub key_hash: String,
	/// What the key reaches.
	pub mcp: GatewayMcp,
}

/// Token counters of one key and model during one hour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayUsage {
	/// Hex SHA-256 of the key.
	pub key_hash: String,
	/// Server-side model id.
	pub model_id: i64,
	/// Start of the hour, unix seconds.
	pub hour: i64,
	/// Requests served.
	pub requests: u64,
	/// Prompt tokens, as far as the engine reported them.
	pub input_tokens: u64,
	/// Generated tokens, as far as the engine reported them.
	pub output_tokens: u64,
	/// An MCP link's counter: `model_id` is then the MCP server's application id and
	/// the token counts are zero. Absent in older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub mcp: bool,
}

/// `POST /v1/scan/resolve` body: which image a reference names right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResolveRequest {
	/// Image reference or id on the server.
	pub image: String,
}

/// `POST /v1/scan/resolve` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResolveResponse {
	/// Content id of the image (`sha256:…`): the key scans are cached under.
	pub image_id: String,
}

/// `POST /v1/scan` body. With `image` the agent exports the image, runs Syft on
/// it and Grype on the SBOM; with `sbom` alone it only runs Grype (a rescan,
/// which never reads the image again).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanRequest {
	/// Image to scan; it must exist on the server.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image: Option<String>,
	/// `CycloneDX` JSON of an earlier scan, for a rescan.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sbom: Option<String>,
	/// CPU cap of each scanner container.
	pub cpus: f64,
	/// Memory cap of each scanner container, in MiB.
	pub memory_mb: u32,
}

/// One vulnerability found in one package, reduced from Grype's match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanFinding {
	/// `CVE-…`, `GHSA-…` or `GO-…`.
	pub vuln_id: String,
	/// Package name.
	pub package: String,
	/// Installed version.
	pub version: String,
	/// First version that fixes it, when there is one.
	#[serde(default)]
	pub fixed_version: Option<String>,
	/// `critical`, `high`, `medium`, `low` or `unknown`.
	pub severity: String,
	/// Highest CVSS base score reported.
	#[serde(default)]
	pub cvss: Option<f64>,
	/// EPSS probability (0 to 1).
	#[serde(default)]
	pub epss: Option<f64>,
	/// Listed in CISA's Known Exploited Vulnerabilities catalog.
	#[serde(default)]
	pub kev: bool,
	/// Where to read about it.
	#[serde(default)]
	pub url: Option<String>,
}

/// `POST /v1/scan` answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanResult {
	/// Content id of the scanned image; empty for a rescan.
	#[serde(default)]
	pub image_id: String,
	/// `CycloneDX` JSON, set when the agent built it (not for a rescan).
	#[serde(default)]
	pub sbom: Option<String>,
	/// What Grype found.
	pub findings: Vec<ScanFinding>,
	/// When the vulnerability database Grype used was built.
	#[serde(default)]
	pub db_built: Option<String>,
	/// `syft@1.57.2 grype@0.122.1`-style versions of the tools that ran.
	#[serde(default)]
	pub tools: String,
}

/// Shown when Hugging Face answers a download or listing with 401 or 403.
pub const GATED_MODEL_MESSAGE: &str =
	"gated model: accept the license on huggingface.co and add an HF token";

// --- terminal ------------------------------------------------------------------------

/// The web terminal speaks WebSocket on both hops (browser to server, server to agent):
/// **binary** frames are the raw terminal bytes (keystrokes towards the container, output
/// towards the browser), **text** frames are JSON: [`TerminalControl`] towards the
/// container, [`TerminalNotice`] towards the browser.
///
/// Agent route: `GET /v1/containers/{id}/terminal?cols=<n>&rows=<n>`.
///
/// `GET /v1/containers/{id}/command?cols=<n>&rows=<n>` ([`FEATURE_TERMINAL_EXEC`]) runs a command
/// instead of a shell: the first frame towards the container is [`TerminalControl::Exec`],
/// and every binary frame from it starts with one byte, [`EXEC_STDOUT`] or [`EXEC_STDERR`].
/// The argv travels in a frame, not in the URL, which proxies log.
pub const TERMINAL_MAX_COLS: u16 = 500;
/// See [`TERMINAL_MAX_COLS`].
pub const TERMINAL_MAX_ROWS: u16 = 200;
/// The first byte of an exec's output frame: standard output, or all of a TTY's.
pub const EXEC_STDOUT: u8 = 1;
/// The first byte of an exec's output frame: standard error of a command without a TTY.
pub const EXEC_STDERR: u8 = 2;

/// A control message from the browser, as a JSON text frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalControl {
	/// The terminal changed size.
	Resize {
		/// Width in characters.
		cols: u16,
		/// Height in lines.
		rows: u16,
	},
	/// The command of an exec, its first frame.
	Exec {
		/// Run as it is: no shell joins or splits it.
		argv: Vec<String>,
		/// Whether to give it a terminal.
		tty: bool,
	},
	/// The end of an exec's standard input.
	Eof,
}

/// A message from the container side, as a JSON text frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalNotice {
	/// The shell ended. `code` is its exit status when Podman reported one.
	Exit {
		/// The exit status.
		code: Option<i64>,
	},
	/// The terminal could not start or broke.
	Error {
		/// What to tell the user.
		message: String,
	},
}

/// Body of every non-2xx agent response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
	/// Error message.
	pub error: String,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn proxy_parses_either_name_and_refuses_the_rest() {
		assert_eq!("podgate".parse::<Proxy>(), Ok(Proxy::Podgate));
		assert_eq!(" Traefik ".parse::<Proxy>(), Ok(Proxy::Traefik));
		assert_eq!(
			"nginx".parse::<Proxy>(),
			Err(r#"invalid ingress proxy "nginx"; use traefik or podgate"#.to_string())
		);
	}

	#[test]
	fn ingress_names_its_proxy_only_when_it_is_not_traefik() {
		let mut ingress = Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: None,
			proxy: Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		};
		let json = serde_json::to_value(&ingress).unwrap();
		assert_eq!(
			json,
			serde_json::json!({"http_port": 80, "https_port": 443, "acme_email": null})
		);
		ingress.proxy = Proxy::Podgate;
		assert_eq!(serde_json::to_value(&ingress).unwrap()["proxy"], "podgate");
		let old: Ingress = serde_json::from_str(
			r#"{"http_port":80,"https_port":443,"acme_email":null,"proxy":"podgate"}"#,
		)
		.unwrap();
		assert_eq!(old.proxy, Proxy::Podgate);
		let older: Ingress =
			serde_json::from_str(r#"{"http_port":80,"https_port":443,"acme_email":null}"#).unwrap();
		assert_eq!(older.proxy, Proxy::Traefik);
	}

	#[test]
	fn table_count_reads_the_last_line() {
		assert_eq!(parse_table_count("12\n"), Ok(12));
		assert_eq!(parse_table_count("  0 \r\n\n"), Ok(0));
		// mongosh and mysql can print a notice before the answer.
		assert_eq!(parse_table_count("Warning: something\n7\n"), Ok(7));
	}

	#[test]
	fn table_count_refuses_anything_else() {
		assert!(parse_table_count("").unwrap_err().contains("nothing"));
		assert!(parse_table_count("\n  \n").is_err());
		let err = parse_table_count("ERROR: relation does not exist").unwrap_err();
		assert!(err.contains("not a number"), "{err}");
		assert!(parse_table_count("-1").is_err());
		let long = "x".repeat(500);
		assert!(parse_table_count(&long).unwrap_err().len() < 200);
	}

	#[test]
	fn every_engine_with_backups_can_be_drilled() {
		for engine in [Engine::Postgres, Engine::Mysql, Engine::Mongodb] {
			assert!(engine.dump_cmd().is_some());
			assert!(engine.count_cmd().is_some(), "{engine:?}");
			assert!(engine.ready_cmd().is_some(), "{engine:?}");
		}
		assert_eq!(Engine::Redis.count_cmd(), None);
		assert_eq!(Engine::Redis.ready_cmd(), None);
	}

	#[test]
	fn the_source_count_only_reads() {
		let postgres = Engine::Postgres.count_cmd().unwrap();
		assert!(postgres.contains("default_transaction_read_only=on"));
		for engine in [Engine::Postgres, Engine::Mysql, Engine::Mongodb] {
			let cmd = engine.count_cmd().unwrap().to_ascii_lowercase();
			for write in ["insert", "update ", "delete", "drop", "create"] {
				assert!(!cmd.contains(write), "{engine:?} count mentions {write}");
			}
		}
	}

	#[test]
	fn tables_counted_is_terminal_and_tagged() {
		let event = Event::TablesCounted { tables: 3 };
		assert!(event.is_terminal());
		assert_eq!(
			serde_json::to_string(&event).unwrap(),
			r#"{"type":"tables_counted","tables":3}"#
		);
	}

	const OLD_DEPLOY: &str = r#"{
		"service": "app-1", "instance_id": 3,
		"source": {"type": "image", "reference": "alpine:3", "pull": true},
		"env": [], "command": null, "container_port": null, "routing": null,
		"network_aliases": [], "volumes": [], "published_ports": [],
		"memory_bytes": null, "cpu_cores": null, "strategy": "rolling",
		"ingress": {"http_port": 80, "https_port": 443, "acme_email": null}
	}"#;

	#[test]
	fn health_from_an_older_agent_has_no_rootless() {
		let old: Health =
			serde_json::from_str(r#"{"version": "0.1.0", "podman_version": "5.4.0"}"#).unwrap();
		assert_eq!(old.rootless, None);
		assert!(old.runtimes.is_empty() && old.default_runtime.is_none());
		assert!(!serde_json::to_string(&old).unwrap().contains("rootless"));
		let new: Health = serde_json::from_str(
			r#"{"version": "0.2.0", "podman_version": "5.4.0", "rootless": true}"#,
		)
		.unwrap();
		assert_eq!(new.rootless, Some(true));
	}

	#[test]
	fn image_source_without_auth_round_trips() {
		let spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
		let Source::Image { auth, .. } = &spec.source else {
			panic!("expected an image source");
		};
		assert_eq!(*auth, None);
		// `None` is not written, so older agents accept new payloads.
		assert!(!serde_json::to_string(&spec).unwrap().contains("auth"));
	}

	#[test]
	fn image_source_with_auth_round_trips_and_redacts_debug() {
		let json = OLD_DEPLOY.replace(
			r#""pull": true}"#,
			r#""pull": true, "auth": {"username": "u", "password": "hunter2", "server": "ghcr.io"}}"#,
		);
		let spec: DeploySpec = serde_json::from_str(&json).unwrap();
		let want = RegistryAuth {
			username: "u".to_string(),
			password: "hunter2".to_string(),
			server: Some("ghcr.io".to_string()),
		};
		assert!(matches!(&spec.source, Source::Image { auth: Some(a), .. } if *a == want));
		let again: DeploySpec =
			serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
		assert!(matches!(again.source, Source::Image { auth: Some(a), .. } if a == want));
		assert!(!format!("{spec:?}").contains("hunter2"));
	}

	#[test]
	fn deploy_spec_without_stack_fields_still_deserializes() {
		let spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
		assert!(spec.networks.is_empty());
		assert_eq!(spec.options, ContainerOptions::default());
		// Defaults are not written, so older agents accept apps' payloads.
		let json = serde_json::to_string(&spec).unwrap();
		assert!(
			!json.contains("networks") && !json.contains("options"),
			"{json}"
		);
	}

	#[test]
	fn attach_is_absent_unless_set() {
		let mut spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
		assert!(spec.attach.is_empty());
		assert!(!serde_json::to_string(&spec).unwrap().contains("attach"));
		spec.attach = vec![NetworkAttach {
			name: "podkit-env-1".into(),
			aliases: vec!["db".into()],
			internal: false,
		}];
		let back: DeploySpec =
			serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
		assert_eq!(back.attach, spec.attach);
	}

	#[test]
	fn health_gate_is_absent_unless_set_and_round_trips() {
		let mut spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
		assert!(spec.health.is_none());
		assert!(!serde_json::to_string(&spec).unwrap().contains("health"));
		spec.health = Some(HealthGate {
			check: HealthCheck::Http {
				path: "/up".into(),
				status: 200,
				port: 8080,
			},
			interval_ms: 5000,
			timeout_ms: 3000,
			retries: 3,
			start_period_ms: 10_000,
			gate_timeout_s: 90,
			drain_s: 5,
		});
		let json = serde_json::to_string(&spec).unwrap();
		assert!(json.contains(r#""check":{"type":"http","path":"/up","status":200,"port":8080}"#));
		let back: DeploySpec = serde_json::from_str(&json).unwrap();
		assert_eq!(back.health, spec.health);
		let command = HealthCheck::Command {
			command: "true".into(),
		};
		assert_eq!(
			serde_json::from_str::<HealthCheck>(&serde_json::to_string(&command).unwrap()).unwrap(),
			command
		);
	}

	#[test]
	fn stack_options_round_trip() {
		let mut spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
		spec.networks = vec!["podkit-stack-1".into()];
		spec.options.isolated = true;
		spec.options.restart = Restart::Never;
		spec.options.healthcheck = Some(Healthcheck {
			test: vec!["CMD-SHELL".into(), "true".into()],
			interval_ms: Some(2000),
			timeout_ms: None,
			retries: Some(3),
			start_period_ms: None,
		});
		let back: DeploySpec =
			serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
		assert_eq!(back.networks, spec.networks);
		assert_eq!(back.options, spec.options);
	}

	#[test]
	fn published_port_protocol_defaults_to_tcp() {
		let port: PublishedPort =
			serde_json::from_str(r#"{"host": 80, "container": 8080}"#).unwrap();
		assert_eq!(port.protocol, Protocol::Tcp);
		let udp = PublishedPort {
			protocol: Protocol::Udp,
			..port.clone()
		};
		assert!(serde_json::to_string(&udp).unwrap().contains("udp"));
		assert!(!serde_json::to_string(&port).unwrap().contains("protocol"));
	}

	#[test]
	fn deploy_spec_without_gpus_still_deserializes() {
		let spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
		assert_eq!(spec.gpus, None);
		// `None` is not written, so older agents accept new payloads without gpus.
		assert!(!serde_json::to_string(&spec).unwrap().contains("gpus"));
	}

	#[test]
	fn gpu_request_wire_format() {
		let with = |gpus: &str| {
			let json = OLD_DEPLOY.replacen('{', &format!("{{\"gpus\": {gpus},"), 1);
			serde_json::from_str::<DeploySpec>(&json).unwrap().gpus
		};
		let want = |vendor, devices| Some(GpuRequest { vendor, devices });
		assert_eq!(
			with(r#"{"vendor": "nvidia", "devices": "all"}"#),
			want(GpuVendor::Nvidia, GpuDevices::All)
		);
		assert_eq!(
			with(r#"{"vendor": "nvidia", "devices": {"count": 2}}"#),
			want(GpuVendor::Nvidia, GpuDevices::Count(2))
		);
		assert_eq!(
			with(r#"{"vendor": "amd", "devices": {"ids": ["renderD128"]}}"#),
			want(GpuVendor::Amd, GpuDevices::Ids(vec!["renderD128".into()]))
		);
		assert_eq!(with("null"), None);
	}

	#[test]
	fn a_build_request_from_an_older_control_plane_allows_private_git() {
		let old: BuildOptions = serde_json::from_str(r#"{"cache":true}"#).unwrap();
		assert_eq!(old.allow_private_git, None);
		assert!(old.private_git_allowed());
		for allowed in [true, false] {
			let sent = BuildOptions {
				allow_private_git: Some(allowed),
				..BuildOptions::default()
			};
			let back: BuildOptions =
				serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
			assert_eq!(back.private_git_allowed(), allowed);
		}
		let json = serde_json::to_string(&BuildOptions::default()).unwrap();
		assert!(!json.contains("allow_private_git"), "{json}");
	}

	#[test]
	fn a_dns_test_report_from_a_newer_agent_is_read_and_never_passes() {
		let report: DnsTestReport = serde_json::from_str(
			r#"{"record":"_acme-challenge-podkit-test.example.com","value":"v","left_behind":false,
			"steps":[
				{"step":"publish","status":"ok","detail":"added"},
				{"step":"propagated","status":"ok","detail":"a step of a later agent"},
				{"step":"gone","status":"degraded","detail":"a status of a later agent"}]}"#,
		)
		.unwrap();
		let seen: Vec<_> = report.steps.iter().map(|s| (s.step, s.status)).collect();
		assert_eq!(
			seen,
			[
				(DnsTestStepKind::Publish, DnsTestStatus::Ok),
				(DnsTestStepKind::Unknown, DnsTestStatus::Ok),
				(DnsTestStepKind::Gone, DnsTestStatus::Unknown),
			]
		);
		assert!(!report.ok());
		let only_a_new_step: DnsTestReport = serde_json::from_str(
			r#"{"record":"r","value":"v","left_behind":false,
			"steps":[{"step":"propagated","status":"ok","detail":"d"}]}"#,
		)
		.unwrap();
		assert!(
			only_a_new_step.ok(),
			"a known status of an unknown step is still read as it says"
		);
	}

	#[test]
	fn events_use_snake_case_type_tags() {
		let line = serde_json::to_string(&Event::Log {
			stream: Stream::Stderr,
			line: "x".into(),
		})
		.unwrap();
		assert_eq!(line, r#"{"type":"log","stream":"stderr","line":"x"}"#);
		let parsed: Event =
			serde_json::from_str(r#"{"type":"phase","phase":"health_check"}"#).unwrap();
		assert_eq!(
			parsed,
			Event::Phase {
				phase: Phase::HealthCheck
			}
		);
	}
}

/// `POST /v1/gateway/chat` body: one streaming chat completion sent through
/// the gateway, from a throwaway container on the `podkit` network (the host
/// cannot reach the gateway itself on rootless Podman). The answer is an
/// NDJSON stream of [`Event::Log`] lines, each the JSON the container printed:
/// `{"data": "<one SSE data payload>"}`, then `{"end": true}`, or
/// `{"error": "<why>"}`; then a terminal event.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayChatRequest {
	/// Gateway key sent as the bearer token. Never logged.
	pub key: String,
	/// The `/v1/chat/completions` JSON body.
	pub body: String,
	/// Seconds the gateway may stay silent before the request is given up on.
	pub timeout_s: u32,
}

impl std::fmt::Debug for GatewayChatRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GatewayChatRequest")
			.field("key", &"***")
			.field("body_bytes", &self.body.len())
			.field("timeout_s", &self.timeout_s)
			.finish()
	}
}

/// `POST /v1/gateway/mcp/tools` body: `initialize` and `tools/list` against one
/// MCP server through the gateway, from a throwaway container on the `podkit`
/// network. The answer is an NDJSON stream of [`Event::Log`] lines: one JSON
/// object, `{"tools": [...]}` or `{"error": "<why>"}`; then a terminal event.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayMcpToolsRequest {
	/// Gateway key sent as the bearer token. Never logged.
	pub key: String,
	/// The `<name>` of `/mcp/<name>`.
	pub name: String,
	/// Seconds each request may take.
	pub timeout_s: u32,
}

impl std::fmt::Debug for GatewayMcpToolsRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GatewayMcpToolsRequest")
			.field("key", &"***")
			.field("name", &self.name)
			.field("timeout_s", &self.timeout_s)
			.finish()
	}
}

#[cfg(test)]
mod dns_tests {
	use super::*;

	fn ingress(dns: Vec<DnsResolver>) -> Ingress {
		Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: Some("ops@example.com".to_owned()),
			proxy: Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns,
			private: None,
		}
	}

	#[test]
	fn an_ingress_without_providers_serializes_as_it_always_did() {
		let json = serde_json::to_string(&ingress(vec![])).unwrap();
		assert!(!json.contains("dns"), "{json}");
		let back: Ingress = serde_json::from_str(&json).unwrap();
		assert!(back.dns.is_empty());
	}

	#[test]
	fn an_ingress_names_providers_by_id_and_version_and_nothing_else() {
		let resolver = DnsResolver {
			id: 3,
			kind: DnsKind::Rfc2136,
			zones: vec!["example.com".to_owned()],
			version: 2,
		};
		assert_eq!(resolver.name(), "le-dns-3");
		let json = serde_json::to_value(ingress(vec![resolver])).unwrap();
		assert_eq!(
			json["dns"],
			serde_json::json!([{ "id": 3, "kind": "rfc2136", "zones": ["example.com"], "version": 2 }])
		);
	}

	#[test]
	fn credentials_travel_with_their_secret_and_never_print_it() {
		let creds = DnsCredentials {
			id: 3,
			version: 1,
			zones: vec!["example.com".to_owned()],
			config: DnsConfig::Webhook {
				url: "https://dns.example.com/hook".to_owned(),
			},
			secret: Some(DnsSecret::new("s3cr3t-token".to_owned())),
		};
		let wire = serde_json::to_string(&creds).unwrap();
		assert!(
			wire.contains("s3cr3t-token"),
			"the one call that carries it: {wire}"
		);
		let back: DnsCredentials = serde_json::from_str(&wire).unwrap();
		assert_eq!(back, creds);

		let shown = format!("{creds:?} {:#?}", Some(&creds));
		assert!(!shown.contains("s3cr3t-token"), "{shown}");
		assert!(shown.contains("redacted"), "{shown}");
	}
}

#[cfg(test)]
mod unknown_from_a_newer_agent {
	use super::*;

	/// What this build reads for a name no version of it has.
	fn newer<T: serde::de::DeserializeOwned>() -> T {
		serde_json::from_str("\"added_later\"").unwrap()
	}

	#[test]
	fn an_event() {
		let event: Event = serde_json::from_str(r#"{"type":"added_later","detail":1}"#).unwrap();
		assert_eq!(event, Event::Unknown);
	}

	#[test]
	fn a_phase() {
		assert_eq!(newer::<Phase>(), Phase::Unknown);
	}

	#[test]
	fn a_stream() {
		assert_eq!(newer::<Stream>(), Stream::Unknown);
	}

	#[test]
	fn a_log_level() {
		assert_eq!(newer::<LogLevel>(), LogLevel::Unknown);
	}

	#[test]
	fn a_container_event_kind() {
		assert_eq!(newer::<ContainerEventKind>(), ContainerEventKind::Unknown);
	}

	#[test]
	fn a_container_state() {
		assert_eq!(newer::<ContainerState>(), ContainerState::Unknown);
	}

	#[test]
	fn a_health_status() {
		assert_eq!(newer::<HealthStatus>(), HealthStatus::Unknown);
	}

	#[test]
	fn an_egress_state() {
		assert_eq!(newer::<EgressState>(), EgressState::Unknown);
	}
}
