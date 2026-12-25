//! The request log: what the control plane tells an agent to record, and what it asks back.

use serde::{Deserialize, Serialize};

/// What is stored of the client's address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientIpMode {
	/// The whole address.
	Full,
	/// IPv4 cut to its /24, IPv6 to its /48.
	#[default]
	Masked,
	/// Nothing.
	None,
}

/// One application of a server that has, or had, a request log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestLogApp {
	/// The application.
	pub application_id: i64,
	/// Whether new requests are stored. Off keeps what is stored until it expires.
	pub enabled: bool,
	/// Lines older than this are deleted.
	pub retention_hours: u32,
	/// Whether the query string is stored.
	pub keep_query: bool,
	/// What is stored of the client's address.
	pub client_ip: ClientIpMode,
	/// Whether lines also go to the log forwarding of the application's team.
	pub forward: bool,
	/// The team the application is of.
	#[serde(default)]
	pub team: i64,
	/// The oldest of that team's request lines go while they take more than this many bytes;
	/// 0 leaves only [`RequestLogConfig::max_bytes`], for all of them together.
	#[serde(default)]
	pub team_max_bytes: u64,
}

/// `PUT /v1/requests/config` body: every application of the server with a request log. The
/// agent deletes the stored lines of any application that is not listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestLogConfig {
	/// The oldest files go while the request logs of the server take more than this.
	pub max_bytes: u64,
	/// The applications.
	pub apps: Vec<RequestLogApp>,
}

/// The answer to a config: what each application's lines take on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestLogStatus {
	/// `(application id, bytes)`, for applications with stored lines.
	pub bytes: Vec<(i64, u64)>,
}

/// One stored request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct RequestEntry {
	/// Unix milliseconds the request arrived.
	pub ts: i64,
	/// The method.
	pub method: String,
	/// The host asked for.
	pub host: String,
	/// The path, with the query only when the application keeps it.
	pub path: String,
	/// The status answered.
	pub status: u16,
	/// Milliseconds from the request to the end of the answer.
	pub duration_ms: f64,
	/// Body bytes sent back.
	pub bytes: u64,
	/// The client's address as the application keeps it; empty for none.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub client: String,
	/// The proxy's router that served it.
	pub router: String,
}

/// `POST /v1/requests/search` body. Every set filter must hold.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestSearchRequest {
	/// Whose lines.
	pub application_id: i64,
	/// Unix milliseconds, inclusive.
	pub since: i64,
	/// Unix milliseconds, exclusive.
	pub until: Option<i64>,
	/// `5` for 5xx.
	pub status_class: Option<u8>,
	/// The method, any case.
	pub method: Option<String>,
	/// What the path starts with.
	pub path_prefix: Option<String>,
	/// At least this long.
	pub min_duration_ms: Option<f64>,
	/// Words in the method, host, path, status or client address, any case.
	pub text: Option<String>,
	/// Most lines to return, the newest ones.
	pub limit: u32,
	/// Leave the query strings out, before matching too: for a caller who may not see them.
	pub redact_query: bool,
}

/// Figures over every line that matched, not only the returned ones.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct RequestSummary {
	/// Lines that matched.
	pub matched: u64,
	/// Of them, answered with a 5xx.
	pub errors_5xx: u64,
	/// Median duration.
	pub p50_ms: Option<f64>,
	/// 95th percentile duration.
	pub p95_ms: Option<f64>,
	/// The path most lines ask for, and how many do.
	pub busiest_path: Option<(String, u64)>,
}

/// The answer to a search.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestSearchResult {
	/// Oldest first.
	pub entries: Vec<RequestEntry>,
	/// The figures of the whole match.
	pub summary: RequestSummary,
	/// The agent stopped reading early, so older lines and figures are incomplete.
	pub partial: bool,
	/// More lines matched than were returned.
	pub truncated: bool,
}
