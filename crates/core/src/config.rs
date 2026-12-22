use forgeconf::Config;

use crate::error::ServerError;

#[allow(dead_code)]
#[cfg(feature = "config_file")]
pub fn config_path() -> String {
	let dir = dirs::config_dir()
		.unwrap_or(std::path::PathBuf::from("."))
		.join("podkit");
	let config_name = "config.toml";

	dir.join(config_name)
		.to_str()
		.unwrap_or(config_name)
		.to_string()
}

#[derive(Config)]
#[cfg_attr(feature = "config_file", config(file(path = config_path())))]
pub struct ServerConfig {
	#[config(env = "DATABASE_URL")]
	pub database_url: String,

	/// The age identities that protect secrets at rest, separated by whitespace or commas.
	/// The first one encrypts and all of them decrypt. Use a post-quantum identity
	/// (`AGE-SECRET-KEY-PQ-1...`) for new installs. To move an install from a classic
	/// `AGE-SECRET-KEY-1...` key, put the new identity first and keep the old one after it:
	/// data already written stays readable, and new data uses the new identity.
	/// `podkit rotate-secrets` moves the data already written; docs/secrets.md has the steps.
	#[config(env = "AGE_SECRET_KEY")]
	pub age_secret_key: String,

	#[config(env = "HOST", default = "0.0.0.0")]
	pub host: String,

	#[config(env = "PORT", default = 8080)]
	// detski NOTE: This thing gave me a lovely Os { code: 98, kind: AddrInUse, message: "Address already in use" }
	// chiko NOTE: should be fixed by now, ill leave the comment anyways in case it happens again.
	pub port: i32,

	/// Host port each server's Traefik instance publishes for HTTP ingress.
	/// Defaults to 80; override for rootless podman hosts that haven't
	/// lowered `net.ipv4.ip_unprivileged_port_start` (or aren't running
	/// rootful podman) and so can't bind privileged ports.
	#[config(env = "INGRESS_PORT", default = 80)]
	pub ingress_port: i32,

	/// Host port each server's Traefik instance publishes for HTTPS.
	/// Only opened when `acme_email` is set.
	#[config(env = "HTTPS_PORT", default = 443)]
	pub https_port: i32,

	/// Enables Traefik's Let's Encrypt certificate resolver for custom
	/// domains when set; `None` disables ACME entirely (no `websecure`
	/// entrypoint opened, no HTTPS routers created).
	#[config(env = "ACME_EMAIL")]
	pub acme_email: Option<String>,

	/// Which reverse proxy a server runs unless its own setting says otherwise, `traefik`
	/// (default) or `podgate` (experimental). A change reaches a server at its next routed deploy.
	#[config(env = "INGRESS_PROXY", default = "traefik")]
	pub ingress_proxy: String,

	/// ACME directory URL the proxy orders certificates from, instead of Let's Encrypt
	/// production. For testing against a CA of your own such as pebble; needs `ACME_EMAIL`
	/// and must be `https://`.
	#[config(env = "ACME_DIRECTORY_URL")]
	pub acme_directory_url: Option<String>,

	/// Absolute path, on each server, of the PEM file with the root certificate the proxy trusts
	/// for `ACME_DIRECTORY_URL` (pebble's `pebble.minica.pem`). Needs `ACME_DIRECTORY_URL`.
	#[config(env = "ACME_CA_FILE")]
	pub acme_ca_file: Option<String>,

	/// Control-plane state directory; defaults to `dirs::data_dir()/podkit`.
	#[config(env = "DATA_DIR")]
	pub data_dir: Option<String>,

	/// Unix socket of the local server's agent; defaults to
	/// `$HOME/.podkit/agent.sock`.
	#[config(env = "LOCAL_AGENT_SOCKET")]
	pub local_agent_socket: Option<String>,

	/// Directory with `podkit-agent[-{arch}]` binaries uploaded during server
	/// bootstrap; defaults to the directory of the running executable.
	#[config(env = "AGENT_BINARIES_DIR")]
	pub agent_binaries_dir: Option<String>,

	/// Base URL of the Hugging Face hub used to size model downloads;
	/// defaults to `https://huggingface.co`.
	#[config(env = "HF_ENDPOINT")]
	pub hf_endpoint: Option<String>,

	/// Where the template catalog is fetched from when an administrator refreshes it;
	/// defaults to `https://podoes.github.io/podkit-templates`.
	#[config(env = "TEMPLATE_CATALOG_URL")]
	pub template_catalog_url: Option<String>,

	/// The address git providers (GitHub, GitLab, Gitea, Bitbucket) reach podkit at, like
	/// `https://podkit.example.com`. Push webhooks need it; without it deploys are manual.
	#[config(env = "PUBLIC_URL")]
	pub public_url: Option<String>,

	/// The instance's own outgoing mail relay, for what podkit sends to a person rather than to
	/// a team: password reset links. Unset, nobody can reset a password by email (the sign-in
	/// page says so) and the rest of podkit works as before. Needs `SMTP_FROM` and `PUBLIC_URL`.
	#[config(env = "SMTP_HOST")]
	pub smtp_host: Option<String>,

	/// Port of `SMTP_HOST`.
	#[config(env = "SMTP_PORT", default = 587)]
	pub smtp_port: i32,

	/// How the connection to `SMTP_HOST` is secured: `starttls` (default, usually port 587),
	/// `tls` (from the first byte, usually 465) or `none` (a relay on a trusted network only).
	#[config(env = "SMTP_SECURITY", default = "starttls")]
	pub smtp_security: String,

	/// Login for `SMTP_HOST`; with `SMTP_PASSWORD`.
	#[config(env = "SMTP_USERNAME")]
	pub smtp_username: Option<String>,

	/// Password for `SMTP_USERNAME`.
	#[config(env = "SMTP_PASSWORD")]
	pub smtp_password: Option<String>,

	/// The address podkit's mail comes from, like `podkit@example.com`.
	#[config(env = "SMTP_FROM")]
	pub smtp_from: Option<String>,

	/// Reverse proxies whose `X-Forwarded-For` / `Forwarded` headers are believed:
	/// addresses or CIDR ranges, comma-separated (`127.0.0.1, 172.18.0.0/16`). Empty by
	/// default, so the client address is always the socket peer's.
	#[config(env = "TRUSTED_PROXIES")]
	pub trusted_proxies: Option<String>,

	/// Who may create an account: `first-user` (only while no account
	/// exists; the default, for a homelab where the first user is the
	/// admin), `open` (anyone; for a hosted instance) or `closed` (nobody).
	#[config(env = "REGISTRATION", default = "first-user")]
	pub registration: String,

	/// Who may create a team: `admin` (only the instance administrator, the oldest account;
	/// the default) or `anyone` (every signed-in user; for a hosted instance).
	#[config(env = "TEAM_CREATION", default = "admin")]
	pub team_creation: String,

	/// The first-run setup token, for an automated install that creates the first account
	/// itself. Unset, podkit makes a random one at every start while no account exists and
	/// prints it to its log. At least 32 characters; ignored once an account exists.
	#[config(env = "SETUP_TOKEN")]
	pub setup_token: Option<String>,

	/// Whether podkit may make requests to private network addresses (RFC 1918, `fc00::/7`,
	/// CGNAT) on behalf of notification channels, importers, uptime checks, git providers,
	/// identity providers and backup targets: `allow` or `deny`. Unset, the instance admin's
	/// setting decides, and without one `first-user` and `closed` instances allow it (a
	/// homelab) while `open` ones deny it. Loopback, link-local and metadata addresses are
	/// never reachable.
	#[config(env = "OUTBOUND_PRIVATE")]
	pub outbound_private: Option<String>,
	/// Minutes a deploy job may run (the wait for a build place and the build included) before
	/// it is cancelled and fails. 10 to 1440. An application with a canary policy gets this
	/// plus the canary's own timeout.
	#[config(env = "DEPLOY_DEADLINE_MINUTES", default = 60)]
	pub deploy_deadline_minutes: i32,
	/// Seconds between the samples of each active server's CPU, memory, disk,
	/// network and containers (`/v1/stats`). At least 5.
	#[config(env = "METRICS_INTERVAL_SECS", default = 30)]
	pub metrics_interval_secs: i32,
}

impl ServerConfig {
	pub fn load() -> Result<Self, ServerError> {
		Ok(Self::loader().load()?)
	}

	#[cfg(feature = "config_file")]
	pub fn create_if_missing() -> std::io::Result<()> {
		let path = std::path::PathBuf::from(config_path());
		let dir = path.parent().unwrap();

		if !dir.exists() {
			std::fs::create_dir_all(dir)?;
		}

		if !path.exists() {
			std::fs::write(&path, include_str!("../../../config.default.toml"))?;
		}

		Ok(())
	}
}
