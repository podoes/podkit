//! External secret managers (Vault, `OpenBao`, Infisical) that a variable names with
//! `${{secret.<provider>.<ref>}}`. A value is fetched when a spec is built for a job
//! ([`session`]) and is never stored: what a deployment keeps is a keyed tag of it, which
//! [`drift`] compares later. A provider belongs to a team and is usable only in the projects
//! and environments it is assigned to.
//!
//! A kind is one arm of [`Kind`] and one client file.

pub mod drift;
mod infisical;
pub mod redact;
pub mod routes;
pub mod service;
pub mod session;
mod vault;

use std::time::Duration;

use outbound::{BodyError, Outbound, read_capped};
use reqwest::{RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::ids::{EnvironmentId, ProjectId, SecretProviderId, TeamId};

pub use routes::router;

/// How long one request to a provider may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The most of an answer that is read.
const MAX_BODY: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", schemars(rename = "SecretProvidersKind"))]
pub enum Kind {
	Vault,
	/// The same API as Vault.
	Openbao,
	Infisical,
}

impl Kind {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Vault => "vault",
			Self::Openbao => "openbao",
			Self::Infisical => "infisical",
		}
	}

	#[must_use]
	pub const fn label(self) -> &'static str {
		match self {
			Self::Vault => "Vault",
			Self::Openbao => "OpenBao",
			Self::Infisical => "Infisical",
		}
	}
}

/// What is sealed in `secret_providers.config`. Not `Debug`: it holds the credential.
#[derive(Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Config {
	pub url: String,
	/// Vault: the KV v2 mount.
	pub mount: String,
	/// Vault: a path below the mount that every reference starts at.
	pub prefix: String,
	/// Vault: the namespace.
	pub namespace: String,
	/// Vault: set for `AppRole`; empty for a token.
	pub role_id: String,
	/// Infisical: the machine identity.
	pub client_id: String,
	pub project_id: String,
	pub environment: String,
	/// Infisical: the folder every reference starts at.
	pub path: String,
	/// The token, the `AppRole` secret id or the client secret.
	pub credential: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Provider {
	pub id: SecretProviderId,
	pub team_id: TeamId,
	pub name: String,
	pub kind: Kind,
	pub config: Vec<u8>,
	pub checked_at: Option<OffsetDateTime>,
	pub check_failure: Option<String>,
}

macro_rules! columns {
	() => {
		"id, team_id, name, kind, config, checked_at, check_failure"
	};
}
pub(crate) use columns;

/// A project, or one environment of it, that a provider may be used in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Assignment {
	pub project_id: ProjectId,
	#[serde(default)]
	pub environment_id: Option<EnvironmentId>,
}

/// Why a provider gave nothing. The text is all a person is shown: never what it answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
	#[error("that address cannot be reached from here")]
	Address,
	#[error("the provider did not answer")]
	Unreachable,
	#[error("permission denied by the provider")]
	Denied,
	#[error("the provider has no such secret")]
	NotFound,
	#[error("the secret is empty")]
	Empty,
	#[error(
		"not a reference this provider reads: a Vault reference is path:field or path:field@version, an Infisical one NAME or folder/NAME, with no empty, '.' or '..' part"
	)]
	Reference,
	#[error("the provider has no stored credential")]
	NoCredential,
	#[error("the provider answered with HTTP {0}")]
	Status(u16),
	#[error("the provider's answer could not be read")]
	Answer,
}

/// One value, and the version the provider says it is.
pub(crate) struct Secret {
	pub value: String,
	pub version: Option<i64>,
}

/// A login to one provider, for as long as one resolution or one request.
pub(crate) struct Client {
	outbound: Outbound,
	kind: Kind,
	config: Config,
	/// The token a login gave, kept no longer than the client.
	token: Option<String>,
}

impl Client {
	pub fn new(outbound: &Outbound, kind: Kind, config: Config) -> Self {
		Self {
			outbound: outbound.clone(),
			kind,
			config,
			token: None,
		}
	}

	pub async fn get(&mut self, reference: &str) -> Result<Secret, Failure> {
		let secret = match self.kind {
			Kind::Vault | Kind::Openbao => vault::get(self, reference).await?,
			Kind::Infisical => infisical::get(self, reference).await?,
		};
		if secret.value.is_empty() {
			return Err(Failure::Empty);
		}
		Ok(secret)
	}

	/// The names under `dir`; a folder ends in `/`.
	pub async fn list(&mut self, dir: &str) -> Result<Vec<String>, Failure> {
		match self.kind {
			Kind::Vault | Kind::Openbao => vault::list(self, dir).await,
			Kind::Infisical => infisical::list(self, dir).await,
		}
	}

	/// Whether the address answers and takes the credential.
	pub async fn test(&mut self) -> Result<(), Failure> {
		match self.kind {
			Kind::Vault | Kind::Openbao => vault::test(self).await,
			Kind::Infisical => infisical::test(self).await,
		}
	}

	fn credential(&self) -> Result<&str, Failure> {
		self.config
			.credential
			.as_deref()
			.ok_or(Failure::NoCredential)
	}

	/// A request to the provider's address with `path` added, each segment percent-encoded.
	async fn request<'a>(
		&self,
		method: reqwest::Method,
		path: impl IntoIterator<Item = &'a str>,
		query: &[(&str, String)],
	) -> Result<RequestBuilder, Failure> {
		let mut url = url::Url::parse(&self.config.url).map_err(|_| Failure::Address)?;
		url.path_segments_mut()
			.map_err(|()| Failure::Address)?
			.pop_if_empty()
			.extend(path);
		if !query.is_empty() {
			url.query_pairs_mut().extend_pairs(query);
		}
		Ok(self
			.outbound
			.request_url(method, url)
			.await
			.map_err(|_| Failure::Address)?
			.timeout(TIMEOUT))
	}
}

/// The `/`-separated parts of `path`. Refused: empty parts, `.`, `..` and backslashes, so
/// that no text reaches another API path of the provider or leaves the mount or folder.
pub(crate) fn segments(path: &str) -> Result<Vec<&str>, Failure> {
	path.split('/')
		.map(|part| {
			let bad = matches!(part, "" | "." | "..")
				|| part.contains(|c: char| c == '\\' || c.is_control());
			(!bad).then_some(part).ok_or(Failure::Reference)
		})
		.collect()
}

/// Like [`segments`], for a path that may be empty and may carry slashes around it.
pub(crate) fn optional_segments(path: &str) -> Result<Vec<&str>, Failure> {
	let path = path.trim_matches('/');
	if path.is_empty() {
		Ok(Vec::new())
	} else {
		segments(path)
	}
}

/// Sends `request` and reads a JSON answer.
async fn send(request: RequestBuilder) -> Result<Value, Failure> {
	let response = request.send().await.map_err(|_| Failure::Unreachable)?;
	let status = response.status();
	match status {
		StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Failure::Denied),
		StatusCode::NOT_FOUND => return Err(Failure::NotFound),
		s if !s.is_success() => return Err(Failure::Status(s.as_u16())),
		_ => {}
	}
	let body = read_capped(response, MAX_BODY).await.map_err(|e| match e {
		BodyError::TooLarge => Failure::Answer,
		BodyError::Transport => Failure::Unreachable,
	})?;
	serde_json::from_slice(&body).map_err(|_| Failure::Answer)
}

pub(crate) async fn find_by_name(
	db: &PgPool,
	team: TeamId,
	name: &str,
) -> Result<Option<Provider>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM secret_providers WHERE team_id = $1 AND name = $2"
	))
	.bind(team)
	.bind(name)
	.fetch_optional(db)
	.await
}

/// Whether `provider` may be used by a resource of `environment`.
pub(crate) async fn assigned(
	db: &PgPool,
	provider: SecretProviderId,
	project: ProjectId,
	environment: EnvironmentId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM secret_provider_assignments
		WHERE provider_id = $1 AND project_id = $2
			AND (environment_id IS NULL OR environment_id = $3))",
	)
	.bind(provider)
	.bind(project)
	.bind(environment)
	.fetch_one(db)
	.await
}

/// The stored configuration.
pub(crate) fn open(
	secrets: &crypto::age::SecretBox,
	provider: &Provider,
) -> Result<Config, crate::error::ServerError> {
	secrets
		.decrypt(&provider.config)
		.ok()
		.and_then(|text| serde_json::from_str(&text).ok())
		.ok_or_else(|| {
			tracing::error!(secret_provider = provider.id.0, "cannot open the config");
			crate::error::ServerError::Internal
		})
}

#[cfg(test)]
pub(crate) mod tests;
