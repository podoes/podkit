use super::{Deserialize, Serialize, yes};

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
