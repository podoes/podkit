use super::{Deserialize, Egress, NetworkAttach, RegistryAuth, Serialize, VolumeMount};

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
