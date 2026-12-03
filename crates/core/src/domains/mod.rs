//! Custom hostnames routed to an application (table `custom_domains`).

use crate::ids::{ApplicationId, DnsProviderId, DomainId};

pub mod routes;
pub mod service;

pub use routes::router;

/// Row from the `custom_domains` table.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Domain {
	pub id: DomainId,
	pub application_id: ApplicationId,
	/// Unique across the whole install, since a hostname can only point at
	/// one place at a time. `*.example.com` is a wildcard.
	pub hostname: String,
	/// The DNS provider that answers its certificate challenge; `None` is HTTP-01.
	pub dns_provider_id: Option<DnsProviderId>,
	/// The wildcard certificate (`*.preview.example.com`) that already covers this host: set for
	/// the domains previews make, so the proxy never orders a certificate for the host.
	pub wildcard: Option<String>,
}

/// Unique constraint on `custom_domains.hostname`.
pub const HOSTNAME_CONSTRAINT: &str = "custom_domains_hostname_key";

pub async fn insert(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
	hostname: &str,
	dns_provider_id: Option<DnsProviderId>,
	wildcard: Option<&str>,
) -> Result<Domain, sqlx::Error> {
	sqlx::query_as(
		"INSERT INTO custom_domains (id, application_id, hostname, dns_provider_id, wildcard)
		VALUES ($1, $2, $3, $4, $5)
		RETURNING id, application_id, hostname, dns_provider_id, wildcard",
	)
	.bind(DomainId::generate())
	.bind(application_id)
	.bind(hostname)
	.bind(dns_provider_id)
	.bind(wildcard)
	.fetch_one(db)
	.await
}

/// Every custom domain attached to an application, ordered by hostname.
pub async fn list(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
) -> Result<Vec<Domain>, sqlx::Error> {
	sqlx::query_as(
		"SELECT id, application_id, hostname, dns_provider_id, wildcard
		FROM custom_domains WHERE application_id = $1 ORDER BY hostname",
	)
	.bind(application_id)
	.fetch_all(db)
	.await
}

/// Whether `zones` hold `host` (a wildcard's base included): the host is a zone or under one.
#[must_use]
pub fn in_zones(host: &str, zones: &[String]) -> bool {
	let host = host.strip_prefix("*.").unwrap_or(host);
	zones.iter().any(|z| {
		host == z
			|| host
				.strip_suffix(z.as_str())
				.is_some_and(|p| p.ends_with('.'))
	})
}

/// Deletes a domain of `application_id`. Returns whether a row was removed.
pub async fn delete(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
	id: DomainId,
) -> Result<bool, sqlx::Error> {
	let done = sqlx::query!(
		"DELETE FROM custom_domains WHERE id = $2 AND application_id = $1",
		application_id as ApplicationId,
		id as DomainId,
	)
	.execute(db)
	.await?;
	Ok(done.rows_affected() > 0)
}
