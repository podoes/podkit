//! DNS provider use cases shared by the JSON API and the web UI: authorize, then validate, then
//! touch the database, then send to the servers.
//!
//! Rights are those of domains: a provider exists to certify them.

use std::net::{IpAddr, SocketAddr};

use proto::DnsConfig;
use sqlx::types::Json;

use super::{DnsProvider, PushFailure, columns, push, push_delete};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::backups::targets::service::parse_endpoint;
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{DnsProviderId, TeamId, UserId};
use crate::state::AppState;
use crate::validate;

/// Unique constraint on `dns_providers (team_id, name)`.
const NAME_CONSTRAINT: &str = "dns_providers_team_id_name_key";
const MAX_ZONES: usize = 20;
const MAX_SECRET: usize = 4096;
const ALGORITHMS: [&str; 3] = ["hmac-sha256", "hmac-sha384", "hmac-sha512"];

/// What a provider is made from. `secret: None` on an update keeps the stored one.
pub struct Input {
	pub name: String,
	pub zones: Vec<String>,
	pub config: DnsConfig,
	pub secret: Option<String>,
}

/// A saved provider, and the servers that did not take it: it is saved either way, and
/// [`resend`] repeats the call.
pub struct Saved {
	pub provider: DnsProvider,
	pub failed: Vec<PushFailure>,
}

fn invalid(what: &str) -> ServerError {
	ServerError::Validation(format!("invalid {what}"))
}

fn text(value: &str, what: &str, max: usize) -> Result<(), ServerError> {
	if value.trim().is_empty() || value.len() > max || value.chars().any(char::is_control) {
		return Err(invalid(what));
	}
	Ok(())
}

/// `host`, `host:port` or an address, with or without a port.
fn nameserver(value: &str) -> bool {
	if value.parse::<SocketAddr>().is_ok() || value.parse::<IpAddr>().is_ok() {
		return true;
	}
	let (host, port) = match value.split_once(':') {
		Some((host, port)) => (host, Some(port)),
		None => (value, None),
	};
	validate::hostname(host) && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|p| p > 0))
}

/// Lower case, no trailing dot, valid and unique.
fn zones(zones: &[String]) -> Result<Vec<String>, ServerError> {
	let mut out: Vec<String> = Vec::new();
	for zone in zones {
		let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
		if !validate::hostname(&zone) {
			return Err(invalid("zone"));
		}
		if !out.contains(&zone) {
			out.push(zone);
		}
	}
	if out.is_empty() || out.len() > MAX_ZONES {
		return Err(ServerError::Validation(format!(
			"a provider needs between 1 and {MAX_ZONES} zones"
		)));
	}
	Ok(out)
}

fn config(config: &DnsConfig) -> Result<(), ServerError> {
	match config {
		DnsConfig::Rfc2136 {
			server,
			key_name,
			algorithm,
		} => {
			if !nameserver(server) {
				return Err(invalid("name server"));
			}
			text(key_name, "TSIG key name", 255)?;
			if key_name.contains(char::is_whitespace) {
				return Err(invalid("TSIG key name"));
			}
			if !ALGORITHMS.contains(&algorithm.as_str()) {
				return Err(ServerError::Validation(format!(
					"the algorithm is one of {}",
					ALGORITHMS.join(", ")
				)));
			}
		}
		DnsConfig::Webhook { url } => {
			parse_endpoint(url.trim()).map_err(|_| {
				ServerError::Validation(
					"the webhook URL must use https (http is only allowed for localhost) and hold no credentials"
						.to_owned(),
				)
			})?;
		}
	}
	Ok(())
}

fn validate_input(input: &mut Input) -> Result<(), ServerError> {
	input.name = input.name.trim().to_owned();
	text(&input.name, "name", 60)?;
	input.zones = zones(&input.zones)?;
	if let DnsConfig::Webhook { url } = &mut input.config {
		*url = url.trim().to_owned();
	}
	config(&input.config)?;
	if let Some(secret) = &input.secret {
		text(secret, "secret", MAX_SECRET)?;
	}
	Ok(())
}

fn audit_diff(input: &Input) -> Diff {
	let diff = Diff::new()
		.set("name", input.name.clone())
		.set("kind", input.config.kind().as_str())
		.set("zones", input.zones.join(","));
	if input.secret.is_some() {
		diff.secret("secret")
	} else {
		diff
	}
}

/// Saves a provider and sends it to the team's servers; needs `create domain`.
///
/// # Errors
/// `Forbidden`, `Validation`, `Conflict` for a name the team already uses.
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	mut input: Input,
) -> AppResult<Saved> {
	authorize(&s.db, user, team, Action::Create, Resource::Domain).await?;
	validate_input(&mut input)?;
	let Some(secret) = &input.secret else {
		if input.config.needs_secret() {
			return Err(ServerError::Validation(
				"this kind of provider needs a secret".to_owned(),
			));
		}
		return insert(s, user, team, &input, None).await;
	};
	let sealed = s.secrets.encrypt(secret).map_err(|e| {
		tracing::error!("cannot encrypt DNS provider secret: {e}");
		ServerError::Internal
	})?;
	insert(s, user, team, &input, Some(sealed)).await
}

async fn insert(
	s: &AppState,
	user: UserId,
	team: TeamId,
	input: &Input,
	sealed: Option<Vec<u8>>,
) -> AppResult<Saved> {
	let provider: DnsProvider = sqlx::query_as(concat!(
		"INSERT INTO dns_providers (id, team_id, name, config, zones, secret)
		VALUES ($1, $2, $3, $4, $5, $6) RETURNING ",
		columns!()
	))
	.bind(DnsProviderId::generate())
	.bind(team)
	.bind(&input.name)
	.bind(Json(&input.config))
	.bind(&input.zones)
	.bind(sealed)
	.fetch_one(&s.db)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_CONSTRAINT) {
			ServerError::Conflict("a DNS provider with that name exists".to_owned())
		} else {
			e.into()
		}
	})?;
	audit::log(
		&s.db,
		user,
		team,
		"dns_provider.create",
		Target::new("dns_provider", provider.id).named(&provider.name),
		audit_diff(input),
	)
	.await;
	let failed = push(s, team, std::slice::from_ref(&provider)).await;
	Ok(Saved { provider, failed })
}

/// Changes a provider, counts its version up and sends it again; needs `update domain`. Without a
/// new secret the stored one stays, unless the kind changed: a TSIG secret is not a webhook password.
///
/// # Errors
/// `Forbidden`, `NotFound`, `Validation`, `Conflict`.
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: DnsProviderId,
	mut input: Input,
) -> AppResult<Saved> {
	authorize(&s.db, user, team, Action::Update, Resource::Domain).await?;
	validate_input(&mut input)?;
	let current = super::find(&s.db, team, id)
		.await?
		.ok_or(ServerError::NotFound)?;
	let uncovered: Vec<String> = sqlx::query_scalar(
		"SELECT hostname FROM custom_domains WHERE dns_provider_id = $1
		UNION SELECT wildcard_domain FROM preview_settings WHERE dns_provider_id = $1",
	)
	.bind(id)
	.fetch_all(&s.db)
	.await?
	.into_iter()
	.filter(|host: &String| !crate::domains::in_zones(host, &input.zones))
	.take(3)
	.collect();
	if !uncovered.is_empty() {
		return Err(ServerError::Conflict(format!(
			"domains that use this provider are outside the new zones ({}): remove them first",
			uncovered.join(", ")
		)));
	}
	let sealed = match (&input.secret, current.secret) {
		(Some(secret), _) => Some(s.secrets.encrypt(secret).map_err(|e| {
			tracing::error!("cannot encrypt DNS provider secret: {e}");
			ServerError::Internal
		})?),
		(None, Some(old)) if current.config.0.kind() == input.config.kind() => Some(old),
		(None, _) => None,
	};
	if input.config.needs_secret() && sealed.is_none() {
		return Err(ServerError::Validation(
			"this kind of provider needs a secret".to_owned(),
		));
	}
	let provider: DnsProvider = sqlx::query_as(concat!(
		"UPDATE dns_providers SET name = $3, config = $4, zones = $5, secret = $6,
			version = version + 1, updated_at = NOW()
		WHERE id = $1 AND team_id = $2 RETURNING ",
		columns!()
	))
	.bind(id)
	.bind(team)
	.bind(&input.name)
	.bind(Json(&input.config))
	.bind(&input.zones)
	.bind(sealed)
	.fetch_one(&s.db)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_CONSTRAINT) {
			ServerError::Conflict("a DNS provider with that name exists".to_owned())
		} else {
			e.into()
		}
	})?;
	audit::log(
		&s.db,
		user,
		team,
		"dns_provider.update",
		Target::new("dns_provider", provider.id).named(&provider.name),
		audit_diff(&input),
	)
	.await;
	let failed = push(s, team, std::slice::from_ref(&provider)).await;
	Ok(Saved { provider, failed })
}

/// Deletes a provider and tells the servers to drop its files; needs `delete domain`.
///
/// # Errors
/// `Forbidden`, `NotFound`, `Conflict` while a domain uses it.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: DnsProviderId,
) -> AppResult<Vec<PushFailure>> {
	authorize(&s.db, user, team, Action::Delete, Resource::Domain).await?;
	let provider = super::find(&s.db, team, id)
		.await?
		.ok_or(ServerError::NotFound)?;
	let domains: Vec<String> = sqlx::query_scalar(
		"SELECT hostname FROM custom_domains WHERE dns_provider_id = $1
		UNION SELECT '*.' || wildcard_domain FROM preview_settings WHERE dns_provider_id = $1
		ORDER BY 1 LIMIT 3",
	)
	.bind(id)
	.fetch_all(&s.db)
	.await?;
	if !domains.is_empty() {
		return Err(ServerError::Conflict(format!(
			"domains still use this provider ({}): remove them first",
			domains.join(", ")
		)));
	}
	sqlx::query("DELETE FROM dns_providers WHERE id = $1 AND team_id = $2")
		.bind(id)
		.bind(team)
		.execute(&s.db)
		.await?;
	audit::log(
		&s.db,
		user,
		team,
		"dns_provider.delete",
		Target::new("dns_provider", provider.id).named(&provider.name),
		Diff::new().set("name", provider.name.clone()),
	)
	.await;
	Ok(push_delete(s, team, id).await)
}

/// The team's providers; needs `read domain`.
///
/// # Errors
/// `Forbidden`.
pub async fn list(db: &sqlx::PgPool, user: UserId, team: TeamId) -> AppResult<Vec<DnsProvider>> {
	authorize(db, user, team, Action::Read, Resource::Domain).await?;
	Ok(super::list(db, team).await?)
}

/// Sends every provider to every reachable server again: for a server whose files are gone, or
/// that was not reachable when a provider was saved; needs `update domain`.
///
/// # Errors
/// `Forbidden`.
pub async fn resend(s: &AppState, user: UserId, team: TeamId) -> AppResult<Vec<PushFailure>> {
	authorize(&s.db, user, team, Action::Update, Resource::Domain).await?;
	Ok(super::resend_team(s, team).await)
}
