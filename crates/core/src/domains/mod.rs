//! Custom hostnames routed to an application (table `custom_domains`).

use crate::error::{AppResult, ServerError};
use crate::ids::{
	ApplicationId, BucketId, DnsProviderId, DomainId, ServerId, StackServiceId, TeamId,
};
use crate::state::AppState;

pub mod routes;
pub mod service;

#[cfg(test)]
mod wildcard_tests;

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
	/// The path the host serves, `/api`; empty is the whole host.
	pub path_prefix: String,
	/// Whether the application sees the path without `path_prefix`.
	pub strip_prefix: bool,
	/// Served through the tunnel of the application's server: Cloudflare terminates TLS.
	pub via_tunnel: bool,
}

impl Domain {
	/// `host` or `host/prefix`, as people write it.
	#[must_use]
	pub fn address(&self) -> String {
		format!("{}{}", self.hostname, self.path_prefix)
	}
}

/// The columns of a [`Domain`], as a literal so that `concat!` can build the statements: sqlx
/// takes only static strings.
macro_rules! columns {
	() => {
		"id, application_id, hostname, dns_provider_id, wildcard, path_prefix, strip_prefix, via_tunnel"
	};
}

/// Unique constraint on `custom_domains (hostname, path_prefix)`.
pub const HOSTNAME_CONSTRAINT: &str = "custom_domains_host_path_key";

/// The most characters a prefix may have.
const PREFIX_MAX: usize = 128;

/// The stored form of a path prefix a user typed: slash-led segments without a trailing slash,
/// `/` and an empty string meaning the whole host.
///
/// # Errors
/// A segment that is empty, `.` or `..`, a character outside `A-Za-z0-9._~-`, or more than 128
/// characters. Those characters are what Traefik's rule can carry without escaping.
pub fn normalize_prefix(input: &str) -> Result<String, &'static str> {
	let trimmed = input.trim().trim_end_matches('/');
	if trimmed.is_empty() {
		return Ok(String::new());
	}
	let prefix = if trimmed.starts_with('/') {
		trimmed.to_owned()
	} else {
		format!("/{trimmed}")
	};
	let segments_ok = prefix[1..].split('/').all(|s| {
		!matches!(s, "" | "." | "..")
			&& s.chars()
				.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-'))
	});
	if !segments_ok {
		return Err("a path prefix is segments of letters, digits and . _ ~ - between slashes");
	}
	if prefix.len() > PREFIX_MAX {
		return Err("a path prefix is at most 128 characters");
	}
	Ok(prefix)
}

pub async fn insert(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
	hostname: &str,
	dns_provider_id: Option<DnsProviderId>,
	wildcard: Option<&str>,
	path: (&str, bool),
) -> Result<Domain, sqlx::Error> {
	insert_routed(
		db,
		application_id,
		hostname,
		dns_provider_id,
		wildcard,
		path,
		false,
	)
	.await
}

/// [`insert`], with whether the domain is served through the server's Cloudflare Tunnel.
pub async fn insert_routed(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
	hostname: &str,
	dns_provider_id: Option<DnsProviderId>,
	wildcard: Option<&str>,
	path: (&str, bool),
	via_tunnel: bool,
) -> Result<Domain, sqlx::Error> {
	sqlx::query_as(concat!(
		"INSERT INTO custom_domains
			(id, application_id, hostname, dns_provider_id, wildcard, path_prefix, strip_prefix,
			via_tunnel)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
		RETURNING ",
		columns!()
	))
	.bind(DomainId::generate())
	.bind(application_id)
	.bind(hostname)
	.bind(dns_provider_id)
	.bind(wildcard)
	.bind(path.0)
	.bind(path.1)
	.bind(via_tunnel)
	.fetch_one(db)
	.await
}

/// Every custom domain attached to an application, ordered by hostname.
pub async fn list(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
) -> Result<Vec<Domain>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM custom_domains WHERE application_id = $1 ORDER BY hostname, path_prefix"
	))
	.bind(application_id)
	.fetch_all(db)
	.await
}

/// What the proxy routes to `application_id`: its own domains, and the ones pointed at
/// another application that has not run with them yet.
pub async fn served(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
) -> Result<Vec<Domain>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM custom_domains WHERE application_id = $1 OR moved_from = $1
		ORDER BY hostname, path_prefix"
	))
	.bind(application_id)
	.fetch_all(db)
	.await
}

/// A deployment of `app` now runs with `routing`: the applications that still answered for a
/// domain it carries are redeployed without it, on the image they run.
pub(crate) async fn release_moved(
	state: &AppState,
	app: ApplicationId,
	routing: &proto::Routing,
) -> Result<(), sqlx::Error> {
	let carried = |host: &str, path: &str| {
		if path.is_empty() {
			routing.https_hosts.iter().any(|h| h == host)
				|| routing.dns_hosts.iter().any(|d| d.host == host)
				|| routing.tunnel_hosts.iter().any(|h| h == host)
		} else {
			routing
				.paths
				.iter()
				.any(|p| p.host == host && p.prefix == path)
		}
	};
	let moved: Vec<(DomainId, ApplicationId, String, String)> = sqlx::query_as(
		"SELECT id, moved_from, hostname::TEXT, path_prefix::TEXT FROM custom_domains
		WHERE application_id = $1 AND moved_from IS NOT NULL",
	)
	.bind(app)
	.fetch_all(&state.db)
	.await?;
	let mut left: Vec<ApplicationId> = Vec::new();
	for (id, from, host, path) in moved {
		if !carried(&host, &path) {
			continue;
		}
		// Cleared first, so the deploy queued below no longer routes it.
		sqlx::query("UPDATE custom_domains SET moved_from = NULL WHERE id = $1")
			.bind(id)
			.execute(&state.db)
			.await?;
		if !left.contains(&from) {
			left.push(from);
		}
	}
	for from in left {
		let Some(old) = crate::applications::find_by_id(&state.db, from).await? else {
			continue;
		};
		let Some(running) = crate::deployments::latest_running(&state.db, from).await? else {
			continue;
		};
		if let Err(e) =
			crate::deployments::queue_as(state, &old, None, Some(&running), "domain-move").await
		{
			tracing::warn!(
				application = from.0,
				"could not redeploy without the moved domain, its next deploy drops it: {e}"
			);
		}
	}
	Ok(())
}

/// The names a `redirect_www` rule may take over for its application's HTTP-01 `hosts`:
/// the other spelling of each ([`proto::access::counterpart`]), unless some route already holds
/// it (any application's, or a wildcard that covers it, or the wildcard of a preview setting). A
/// router on a name someone else serves would take their traffic, and a certificate for it would
/// be ordered by someone who does not own it.
///
/// # Errors
/// The database failed.
pub async fn free_counterparts(
	db: impl sqlx::PgExecutor<'_> + Copy,
	hosts: &[String],
) -> Result<Vec<proto::WwwRedirect>, sqlx::Error> {
	let others: Vec<String> = hosts
		.iter()
		.map(|h| proto::access::counterpart(h))
		.collect();
	let held: Vec<String> = sqlx::query_scalar(
		"SELECT hostname FROM custom_domains WHERE hostname = ANY($1) OR hostname LIKE '*.%'
		UNION ALL
		SELECT '*.' || wildcard_domain FROM preview_settings WHERE wildcard_domain IS NOT NULL
		UNION ALL
		SELECT domain FROM stack_services WHERE domain = ANY($1)
		UNION ALL
		SELECT d FROM buckets, unnest(ARRAY[domain, former_domain]) d WHERE d = ANY($1)",
	)
	.bind(&others)
	.fetch_all(db)
	.await?;
	let covered = |name: &str| {
		held.iter().any(|h| match h.strip_prefix("*.") {
			Some(base) => under_wildcard(base, name),
			None => h == name,
		})
	};
	Ok(hosts
		.iter()
		.zip(&others)
		.filter(|(host, other)| {
			!hosts.contains(other) && !covered(other) && !host.starts_with("*.")
		})
		.map(|(host, other)| proto::WwwRedirect {
			from: other.clone(),
			to: host.clone(),
		})
		.collect())
}

/// Whether `name` is one label under `base`: what the certificate and the router of `*.base` take.
fn under_wildcard(base: &str, name: &str) -> bool {
	name.strip_suffix(base)
		.and_then(|label| label.strip_suffix('.'))
		.is_some_and(|label| !label.is_empty() && !label.contains('.'))
}

/// What is asking for a hostname.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Claimant {
	/// Applications of one team share a host, each under its own path prefix.
	Application(ApplicationId),
	StackService(StackServiceId),
	Bucket(BucketId),
}

/// Makes the claims of `host` wait for each other until the transaction ends.
pub(crate) async fn lock_host(
	conn: &mut sqlx::PgConnection,
	host: &str,
) -> Result<(), sqlx::Error> {
	for key in [host, wildcard_lock_key(host)] {
		sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
			.bind(key)
			.execute(&mut *conn)
			.await?;
	}
	Ok(())
}

/// Whether another team, or another stack service or bucket, holds exactly `host`. A bucket
/// still holds the domain it was moved or closed from until a deploy has taken its route down.
/// Applications of `team` do not count for an application: their paths are checked by the caller.
pub(crate) async fn host_in_use(
	db: impl sqlx::PgExecutor<'_>,
	host: &str,
	team: TeamId,
	claimant: Claimant,
) -> Result<bool, sqlx::Error> {
	let (own_team, service, bucket) = match claimant {
		Claimant::Application(_) => (Some(team), None, None),
		Claimant::StackService(id) => (None, Some(id), None),
		Claimant::Bucket(id) => (None, None, Some(id)),
	};
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM custom_domains d
				JOIN applications a ON a.id = d.application_id
				JOIN projects p ON p.id = a.project_id
				WHERE d.hostname = $1 AND p.team_id IS DISTINCT FROM $2)
			OR EXISTS (SELECT 1 FROM stack_services WHERE domain = $1 AND id IS DISTINCT FROM $3)
			OR EXISTS (SELECT 1 FROM buckets
				WHERE (domain = $1 OR former_domain = $1) AND id IS DISTINCT FROM $4)",
	)
	.bind(host)
	.bind(own_team)
	.bind(service)
	.bind(bucket)
	.fetch_one(db)
	.await
}

/// Takes the locks of `host` in `tx` and refuses it unless `claimant` of `team` may serve it on
/// `server`. The claim is written in `tx`.
///
/// # Errors
/// `DomainTaken`, a wildcard of another team, or the database fails.
pub(crate) async fn claim_host(
	db: &sqlx::PgPool,
	tx: &mut sqlx::PgConnection,
	team: TeamId,
	server: ServerId,
	host: &str,
	claimant: Claimant,
) -> AppResult<()> {
	lock_host(tx, host).await?;
	check_host(db, tx, team, server, host, claimant).await
}

/// What [`claim_host`] refuses, without the locks: for a plan, which writes nothing.
///
/// # Errors
/// As [`claim_host`].
pub(crate) async fn check_host(
	db: &sqlx::PgPool,
	conn: &mut sqlx::PgConnection,
	team: TeamId,
	server: ServerId,
	host: &str,
	claimant: Claimant,
) -> AppResult<()> {
	check_other_teams_wildcards(db, team, server, host).await?;
	if host_in_use(&mut *conn, host, team, claimant).await? {
		return Err(ServerError::DomainTaken);
	}
	// The other spelling of a domain whose application redirects it: that name is spoken for.
	let app = match claimant {
		Claimant::Application(id) => id,
		_ => ApplicationId(0),
	};
	if !host.starts_with("*.") && is_taken_by_www_redirect(&mut *conn, app, host).await? {
		return Err(ServerError::DomainTaken);
	}
	Ok(())
}

/// Refuses `host` (an exact name, or `*.base` for a wildcard) when another team on the same host
/// holds the other half of the pair: a wildcard (a domain, or the wildcard of previews) that
/// covers the exact name, or an exact name the wildcard would cover. A team on a lent server could
/// otherwise get a valid certificate and a router for a name under a wildcard it does not own,
/// where the exact router wins over the wildcard's. Teams that share the local server count as
/// one host. A team's own wildcard and hosts never conflict with each other.
///
/// Callers hold `pg_advisory_xact_lock(hashtext(`[`wildcard_lock_key`]`(host)))` so that a
/// wildcard and a host saved at the same time see each other.
///
/// # Errors
/// `Conflict` names the pair without naming the other team's host.
pub async fn check_other_teams_wildcards(
	db: &sqlx::PgPool,
	team: TeamId,
	server: ServerId,
	host: &str,
) -> AppResult<()> {
	let hosts: Vec<i64> = crate::servers::host_ids(db, server)
		.await?
		.into_iter()
		.map(|h| h.0)
		.collect();
	let held: Vec<String> = sqlx::query_scalar(
		"SELECT h.hostname FROM (
			SELECT d.hostname, a.server_id, p.team_id FROM custom_domains d
				JOIN applications a ON a.id = d.application_id
				JOIN projects p ON p.id = a.project_id
			UNION ALL
			SELECT '*.' || ps.wildcard_domain, a.server_id, p.team_id FROM preview_settings ps
				JOIN applications a ON a.id = ps.application_id
				JOIN projects p ON p.id = a.project_id
				WHERE ps.wildcard_domain IS NOT NULL
			UNION ALL
			SELECT ss.domain, k.server_id, p.team_id FROM stack_services ss
				JOIN stacks k ON k.id = ss.stack_id
				JOIN projects p ON p.id = k.project_id
				WHERE ss.domain IS NOT NULL
			UNION ALL
			SELECT d, b.server_id, p.team_id FROM buckets b
				CROSS JOIN LATERAL unnest(ARRAY[b.domain, b.former_domain]) d
				JOIN environments e ON e.id = b.environment_id
				JOIN projects p ON p.id = e.project_id
				WHERE d IS NOT NULL
		) h
		WHERE h.team_id <> $2 AND h.server_id = ANY($1)",
	)
	.bind(&hosts)
	.bind(team)
	.fetch_all(db)
	.await?;
	match host.strip_prefix("*.") {
		Some(base) => {
			if held.iter().any(|h| under_wildcard(base, h)) {
				return Err(ServerError::Conflict(format!(
					"another team already serves a host on this server that {host} would cover"
				)));
			}
		}
		None => {
			if held.iter().any(|h| {
				h.strip_prefix("*.")
					.is_some_and(|b| under_wildcard(b, host))
			}) {
				return Err(ServerError::Conflict(format!(
					"{host} is under a wildcard that another team holds on this server"
				)));
			}
		}
	}
	Ok(())
}

/// The text a wildcard and the hosts it covers lock on: the wildcard's base domain.
#[must_use]
pub fn wildcard_lock_key(host: &str) -> &str {
	host.strip_prefix("*.")
		.or_else(|| host.split_once('.').map(|(_, parent)| parent))
		.unwrap_or(host)
}

/// Whether `host` is the other spelling that another application's `redirect_www` rule takes
/// over: that application serves a root HTTP-01 route on its counterpart.
///
/// # Errors
/// The database failed.
pub async fn is_taken_by_www_redirect(
	db: impl sqlx::PgExecutor<'_>,
	application_id: ApplicationId,
	host: &str,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (
			SELECT 1 FROM custom_domains d
			JOIN access_rules r ON r.application_id = d.application_id
			WHERE d.hostname = $1 AND d.path_prefix = '' AND d.dns_provider_id IS NULL
				AND r.redirect_www AND d.application_id <> $2
		)",
	)
	.bind(proto::access::counterpart(host))
	.bind(application_id)
	.fetch_one(db)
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

#[cfg(test)]
mod tests {
	use super::normalize_prefix;

	#[test]
	fn a_path_prefix_is_stored_slash_led_without_a_trailing_slash() {
		for (typed, stored) in [
			("", ""),
			("/", ""),
			("  ", ""),
			("api", "/api"),
			("/api/", "/api"),
			("/api/v1", "/api/v1"),
			("/.well-known", "/.well-known"),
			("/a_b~c-d.e", "/a_b~c-d.e"),
		] {
			assert_eq!(normalize_prefix(typed).as_deref(), Ok(stored), "{typed:?}");
		}
	}

	#[test]
	fn a_path_prefix_that_traefik_would_read_differently_is_refused() {
		for typed in [
			"//api", "/a//b", "/a/./b", "/a/..", "/..", "/a b", "/a`b", "/a?b", "/a%2Fb", "/a|b",
		] {
			assert!(normalize_prefix(typed).is_err(), "{typed:?}");
		}
		assert!(normalize_prefix(&format!("/{}", "a".repeat(128))).is_err());
		assert!(normalize_prefix(&format!("/{}", "a".repeat(127))).is_ok());
	}
}
