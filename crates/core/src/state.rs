//! Shared state handed to every route handler.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crypto::age::SecretBox;
use sqlx::PgPool;

use crate::agents::AgentPool;
use crate::jobs::worker::Jobs;
use crate::logs::LogHub;

/// The HTTP client of [`AppState`], built when something first uses it.
///
/// `reqwest::Client::new()` loads the platform's root certificates, about 1 MB of heap that a
/// server with no outbound traffic (no importer, no webhook, no registry) never needs. Clones
/// share the one client.
#[derive(Clone, Default)]
pub struct Http(Arc<OnceLock<reqwest::Client>>);

impl std::ops::Deref for Http {
	type Target = reqwest::Client;

	fn deref(&self) -> &reqwest::Client {
		self.0.get_or_init(reqwest::Client::new)
	}
}

impl From<reqwest::Client> for Http {
	fn from(client: reqwest::Client) -> Self {
		Self(Arc::new(OnceLock::from(client)))
	}
}

/// Who may sign up through `POST /auth/register` and `/register`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Registration {
	/// Only while no account exists yet: the first user becomes the admin.
	#[default]
	FirstUser,
	/// Anyone may create an account.
	Open,
	/// Nobody may.
	Closed,
}

impl std::str::FromStr for Registration {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s.trim().to_ascii_lowercase().as_str() {
			"first-user" => Ok(Self::FirstUser),
			"open" => Ok(Self::Open),
			"closed" => Ok(Self::Closed),
			other => Err(format!(
				"invalid registration policy {other:?}; use first-user, open or closed"
			)),
		}
	}
}

/// Who may create a team through the API, the dashboard and any other path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TeamCreation {
	/// Only the instance administrator.
	#[default]
	Admin,
	/// Every signed-in user.
	Anyone,
}

impl std::str::FromStr for TeamCreation {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s.trim().to_ascii_lowercase().as_str() {
			"admin" => Ok(Self::Admin),
			"anyone" => Ok(Self::Anyone),
			other => Err(format!(
				"invalid team creation policy {other:?}; use admin or anyone"
			)),
		}
	}
}

/// Resolved runtime configuration routes and background tasks need.
#[derive(Debug, Clone)]
pub struct Config {
	/// Port Traefik listens on for plain HTTP ingress.
	pub ingress_port: u16,
	/// Port Traefik listens on for HTTPS ingress.
	pub https_port: u16,
	/// Contact email for ACME certs; `None` disables HTTPS/custom domains.
	pub acme_email: Option<String>,
	/// Reverse proxy a server runs unless its own setting says otherwise.
	pub ingress_proxy: proto::Proxy,
	/// ACME directory podgate uses instead of production; see `proto::Ingress`.
	pub acme_directory: Option<String>,
	/// Root podgate trusts for `acme_directory`; see `proto::Ingress`.
	pub acme_ca_file: Option<String>,
	/// Control-plane state directory (job logs live in `logs/jobs`).
	pub data_dir: PathBuf,
	/// Unix socket of the local server's agent.
	pub local_agent_socket: PathBuf,
	/// Directory holding `podkit-agent[-{arch}]` binaries for bootstrap.
	pub agent_binaries_dir: PathBuf,
	/// Base URL of the Hugging Face hub; tests point it at a local stub.
	pub hf_endpoint: String,
	/// Base URL of the Cloudflare API, without a trailing slash; tests point it at a stub.
	pub cloudflare_api: String,
	/// Where the template catalog is published (`index.json` and its archive).
	pub template_catalog_url: String,
	/// Replaces the per-engine readiness timeout of model starts; tests shorten it.
	pub model_ready_timeout: Option<std::time::Duration>,
	/// Pause between readiness probes of a starting model.
	pub model_ready_interval: std::time::Duration,
	/// Who may create an account.
	pub registration: Registration,
	/// Who may create a team.
	pub team_creation: TeamCreation,
	/// `OUTBOUND_PRIVATE`: `Some` pins whether private addresses are reachable, over the
	/// instance setting. `None` leaves it to the setting and the registration default.
	pub outbound_private: Option<bool>,
	/// How long a deploy job may run (`DEPLOY_DEADLINE_MINUTES`); see [`crate::jobs`].
	pub deploy_deadline: std::time::Duration,
	/// The address git providers can reach podkit at (`PUBLIC_URL`), without a trailing slash.
	/// `None` on a homelab with no public address: push webhooks cannot be created then.
	pub public_url: Option<String>,
}

/// The ACME overrides only make sense together and only for podgate; refuse anything else
/// instead of ignoring it, so a misconfigured test cannot quietly order from production.
///
/// # Errors
/// An override is set without what it needs, or is malformed.
pub fn check_acme_overrides(
	proxy: proto::Proxy,
	acme_email: Option<&str>,
	directory: Option<&str>,
	ca_file: Option<&str>,
) -> Result<(), String> {
	if let Some(directory) = directory {
		if proxy != proto::Proxy::Podgate {
			return Err(
				"ACME_DIRECTORY_URL is read by podgate only; set INGRESS_PROXY=podgate".to_owned(),
			);
		}
		if acme_email.is_none() {
			return Err("ACME_DIRECTORY_URL needs ACME_EMAIL".to_owned());
		}
		if !directory.starts_with("https://") {
			return Err("ACME_DIRECTORY_URL must start with https://".to_owned());
		}
	}
	if let Some(ca_file) = ca_file {
		if directory.is_none() {
			return Err("ACME_CA_FILE needs ACME_DIRECTORY_URL".to_owned());
		}
		if !ca_file.starts_with('/') {
			return Err("ACME_CA_FILE must be an absolute path".to_owned());
		}
	}
	Ok(())
}

impl Config {
	/// The instance's ingress settings, with the default proxy: for what is not sent to a server.
	#[must_use]
	pub fn ingress(&self) -> proto::Ingress {
		proto::Ingress {
			http_port: self.ingress_port,
			https_port: self.https_port,
			acme_email: self.acme_email.clone(),
			proxy: self.ingress_proxy,
			acme_directory: self.acme_directory.clone(),
			acme_ca_file: self.acme_ca_file.clone(),
			dns: Vec::new(),
			private: None,
		}
	}

	/// The ingress settings sent with every deploy to `server`: its own proxy, else the instance's.
	#[must_use]
	pub fn ingress_for(&self, server: &crate::servers::Server) -> proto::Ingress {
		proto::Ingress {
			proxy: server.proxy_choice().unwrap_or(self.ingress_proxy),
			..self.ingress()
		}
	}
}

#[derive(Clone)]
pub struct AppState {
	pub db: PgPool,
	/// Encrypts secrets at rest (ssh keys, deploy keys, env var values).
	pub secrets: Arc<SecretBox>,
	pub config: Arc<Config>,
	pub agents: Arc<AgentPool>,
	pub jobs: Arc<Jobs>,
	pub logs: Arc<LogHub>,
	/// The shared HTTP client; built on the first outbound request (see [`Http`]).
	pub http: Http,
	/// Every request to an address a person typed goes through this: see `net::outbound`.
	pub outbound: outbound::Outbound,
	/// The first-run setup token, armed at start while no account exists (`auth::setup`).
	pub setup: Arc<crate::auth::setup::SetupToken>,
	/// Cancelled on SIGINT/SIGTERM; long-lived streams end on it so graceful shutdown can drain.
	pub shutdown: tokio_util::sync::CancellationToken,
	/// The billing provider of this build (`cloud` feature; see `docs/cloud-extension.md`).
	#[cfg(feature = "cloud")]
	pub billing: crate::billing::Billing,
}

#[cfg(test)]
mod acme_override_tests {
	use super::check_acme_overrides;
	use proto::Proxy;

	const DIR: Option<&str> = Some("https://pebble:14000/dir");

	#[test]
	fn an_override_needs_podgate_an_email_and_https() {
		let ok = |p, e, d, c| check_acme_overrides(p, e, d, c);
		assert_eq!(
			ok(Proxy::Podgate, Some("a@b.c"), DIR, Some("/ca.pem")),
			Ok(())
		);
		assert_eq!(ok(Proxy::Podgate, None, None, None), Ok(()));
		assert!(
			ok(Proxy::Traefik, Some("a@b.c"), DIR, None)
				.unwrap_err()
				.contains("podgate only")
		);
		assert!(
			ok(Proxy::Podgate, None, DIR, None)
				.unwrap_err()
				.contains("needs ACME_EMAIL")
		);
		assert!(
			ok(Proxy::Podgate, Some("a@b.c"), Some("http://x/dir"), None)
				.unwrap_err()
				.contains("https://")
		);
		assert!(
			ok(Proxy::Podgate, Some("a@b.c"), None, Some("/ca.pem"))
				.unwrap_err()
				.contains("needs ACME_DIRECTORY_URL")
		);
		assert!(
			ok(Proxy::Podgate, Some("a@b.c"), DIR, Some("ca.pem"))
				.unwrap_err()
				.contains("absolute")
		);
	}
}
