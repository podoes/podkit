//! Sandboxes: short-lived containers for code nobody trusts (`/v1/sandboxes`).
//!
//! The agent creates them through the libpod API with every capability dropped, a non-root
//! user, no new privileges, limits on processes, memory (no swap) and CPU, and a lifetime the
//! host's container monitor enforces.

use serde::{Deserialize, Serialize};

use crate::{Egress, VolumeMount};

/// The prefix of a sandbox's container name and of its own network's.
pub const SANDBOX_PREFIX: &str = "podkit-sbx-";
/// The user and group every process of a sandbox runs as.
pub const SANDBOX_USER: &str = "1000:1000";
/// The longest the agent works on one create, the pull included, in seconds. Below what the
/// control plane waits, so no sandbox appears after it has given up.
pub const SANDBOX_CREATE_LIMIT_S: u64 = 8 * 60;
/// The longest one command may run, in seconds.
pub const SANDBOX_MAX_EXEC_S: u32 = 600;
/// The most of each output stream of a command that is kept.
pub const SANDBOX_MAX_OUTPUT: usize = 1 << 20;
/// The largest file that is read or written through the API.
pub const SANDBOX_MAX_FILE: usize = 10 << 20;
/// The most entries one listing answers.
pub const SANDBOX_MAX_LIST: usize = 1000;
/// The longest a command line may be.
pub const SANDBOX_MAX_CMD: usize = 64 << 10;

/// What a sandbox may reach.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetwork {
	/// Loopback only.
	#[default]
	None,
	/// Nothing but a proxy that reaches the hosts of the sandbox's allow list.
	Allowlist,
	/// A network of its own that reaches the public internet and no private address.
	Open,
}

impl SandboxNetwork {
	/// The stored and API name.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Allowlist => "allowlist",
			Self::Open => "open",
		}
	}

	/// From the stored name.
	#[must_use]
	pub fn parse(raw: &str) -> Option<Self> {
		[Self::None, Self::Allowlist, Self::Open]
			.into_iter()
			.find(|n| n.as_str() == raw)
	}
}

/// A credential the proxy puts into requests to one host; the sandbox only has a placeholder.
#[derive(Clone, Serialize, Deserialize)]
pub struct SandboxInjection {
	/// The one host, as the allow list writes names.
	pub host: String,
	/// Its TLS port.
	pub port: u16,
	/// The request header the placeholder is replaced in.
	pub header: String,
	/// What the sandbox holds instead of the value.
	pub placeholder: String,
	/// The secret itself.
	pub value: String,
	/// The secrets `value` is made of: masked in answers also where they come back alone.
	#[serde(default)]
	pub masks: Vec<String>,
}

// The value never reaches a log.
impl std::fmt::Debug for SandboxInjection {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SandboxInjection")
			.field("host", &self.host)
			.field("port", &self.port)
			.field("header", &self.header)
			.finish_non_exhaustive()
	}
}

/// What the proxy of an [`SandboxNetwork::Allowlist`] sandbox is given.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxProxy {
	/// The allow list's entries.
	#[serde(default)]
	pub allow: Vec<String>,
	/// Addresses refused on top of every private one: podkit's and its servers' own.
	#[serde(default)]
	pub refused: Vec<std::net::IpAddr>,
	/// The credentials put into requests.
	#[serde(default)]
	pub inject: Vec<SandboxInjection>,
}

/// `PUT /v1/sandboxes/{name}/network` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SandboxAllow {
	/// The whole new allow list.
	pub allow: Vec<String>,
}

/// One connection the proxy refused. The host is what the sandbox asked for: hostile text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SandboxBlocked {
	/// Cut at 100 characters, printable ASCII only.
	pub host: String,
	/// The port asked for, 0 when there was none.
	pub port: u16,
	/// Why, in the proxy's words.
	pub reason: String,
}

/// `GET /v1/sandboxes/{name}/network` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxBlocks {
	/// Refusals since the proxy started.
	pub blocked: u64,
	/// The last few, each host and port once, oldest first.
	pub recent: Vec<SandboxBlocked>,
}

/// `POST /v1/sandboxes` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSpec {
	/// The container's name: [`SANDBOX_PREFIX`] and digits.
	pub name: String,
	/// The id of the control plane that asks. The container is labelled with it, and only that
	/// control plane sweeps it: several may share an agent.
	#[serde(default)]
	pub owner: String,
	/// The image, which needs `sh` and `sleep`.
	pub image: String,
	/// The image is one of podkit's own templates: a copy the server holds may run when the
	/// pull fails.
	#[serde(default)]
	pub builtin: bool,
	/// The OCI runtime class, one the agent reports.
	pub runtime: String,
	/// Variables of the container.
	#[serde(default)]
	pub env: Vec<(String, String)>,
	/// Memory limit; there is no swap beyond it.
	pub memory_bytes: i64,
	/// CPU limit in cores.
	pub cpu_cores: f64,
	/// Most processes and threads at once.
	pub pids_limit: i64,
	/// Seconds after the start at which the host kills the container.
	pub lifetime_s: u64,
	/// What it may reach.
	#[serde(default)]
	pub network: SandboxNetwork,
	/// The proxy of an allowlist sandbox.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub proxy: Option<SandboxProxy>,
	/// The outbound limits of a limited team, on top of what every open sandbox is refused.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress: Option<Egress>,
	/// A tmpfs, a data volume or a registered folder, mounted at its path.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub workspace: Option<VolumeMount>,
}

/// `POST /v1/sandboxes/{name}/exec` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxExec {
	/// A command line for `sh -c`.
	pub cmd: String,
	/// The directory it runs in; the workspace or `/tmp` when absent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cwd: Option<String>,
	/// Variables of this command only.
	#[serde(default)]
	pub env: Vec<(String, String)>,
	/// Seconds after which every process it started is killed.
	pub timeout_s: u32,
}

/// The first byte of a binary message of a streamed command: standard output.
pub const SANDBOX_STREAM_STDOUT: u8 = 1;
/// The first byte of a binary message of a streamed command: standard error.
pub const SANDBOX_STREAM_STDERR: u8 = 2;

/// The last, text message of a streamed command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxStreamEnd {
	/// The exit status; 124 when it timed out.
	pub exit_code: i64,
	/// Whether the time limit killed it.
	pub timed_out: bool,
	/// Whether a stream was cut at [`SANDBOX_MAX_OUTPUT`].
	pub truncated: bool,
	/// Why it did not run, or why its end is unknown.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

/// What a command did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SandboxExecResult {
	/// Standard output, invalid UTF-8 replaced.
	pub stdout: String,
	/// Standard error, invalid UTF-8 replaced.
	pub stderr: String,
	/// The exit status; 124 when it timed out.
	pub exit_code: i64,
	/// Whether the time limit killed it.
	pub timed_out: bool,
	/// Whether a stream was cut at [`SANDBOX_MAX_OUTPUT`].
	pub truncated: bool,
}

/// One entry of a directory in a sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SandboxFile {
	/// The name, without the directory.
	pub name: String,
	/// `file`, `dir`, `symlink` or `other`.
	pub kind: String,
	/// Size in bytes.
	pub size: u64,
}

/// `GET /v1/sandboxes/{name}/files` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SandboxFiles {
	/// At most [`SANDBOX_MAX_LIST`] entries, by name.
	pub entries: Vec<SandboxFile>,
	/// Whether there are more.
	pub truncated: bool,
}

/// `GET /v1/sandboxes/{name}` answer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SandboxState {
	/// Whether the container runs.
	pub running: bool,
}
