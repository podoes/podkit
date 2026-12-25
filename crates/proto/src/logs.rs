use super::{Deserialize, ResourceRef, Serialize, Stream};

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
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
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

pub(super) fn yes() -> bool {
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
