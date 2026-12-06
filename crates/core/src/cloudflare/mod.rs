//! Cloudflare Tunnel ingress: a server with no open ports is reached through a tunnel that
//! `cloudflared` holds open to Cloudflare, which terminates TLS. podkit makes and removes the
//! tunnel, its routes and the DNS records through the Cloudflare API with a token the team
//! saved ([`Account`]). Routes are in [`routes`], the use cases in [`service`], the API calls in
//! [`api`].
//!
//! The account's API token and a tunnel's run token are sealed in the database and never read
//! back. The run token travels once, in its own agent call (`PUT /v1/tunnel`); a deploy's
//! `proto::Routing` names only the hosts (`tunnel_hosts`).

pub mod api;
pub mod routes;
pub mod service;

#[cfg(test)]
mod tests;

use sqlx::{PgExecutor, PgPool};
use time::OffsetDateTime;

use crate::error::ServerError;
use crate::ids::{CloudflareAccountId, ServerId, TeamId};
use crate::state::AppState;

/// A team's Cloudflare API token and the account it works in.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Account {
	pub id: CloudflareAccountId,
	pub team_id: TeamId,
	pub name: String,
	/// Cloudflare's account id, 32 hexadecimal characters.
	pub account_id: String,
	/// The sealed API token.
	pub api_token: Vec<u8>,
	pub created_at: OffsetDateTime,
}

/// The tunnel of one server.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ServerTunnel {
	pub server_id: ServerId,
	pub cloudflare_account_id: CloudflareAccountId,
	pub tunnel_id: String,
	/// The sealed run token.
	pub tunnel_token: Vec<u8>,
	pub created_at: OffsetDateTime,
}

macro_rules! account_columns {
	() => {
		"id, team_id, name, account_id, api_token, created_at"
	};
}

pub async fn find_account(
	db: impl PgExecutor<'_>,
	team: TeamId,
	id: CloudflareAccountId,
) -> Result<Option<Account>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		account_columns!(),
		" FROM cloudflare_accounts WHERE id = $1 AND team_id = $2"
	))
	.bind(id)
	.bind(team)
	.fetch_optional(db)
	.await
}

pub async fn list_accounts(db: &PgPool, team: TeamId) -> Result<Vec<Account>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		account_columns!(),
		" FROM cloudflare_accounts WHERE team_id = $1 ORDER BY name"
	))
	.bind(team)
	.fetch_all(db)
	.await
}

/// The tunnel `server` has, with the account it was made with.
pub async fn tunnel_of(
	db: impl PgExecutor<'_>,
	server: ServerId,
) -> Result<Option<(ServerTunnel, Account)>, sqlx::Error> {
	let row: Option<(ServerTunnel, Account)> = sqlx::query_as::<_, TunnelRow>(
		"SELECT t.server_id, t.cloudflare_account_id, t.tunnel_id, t.tunnel_token,
			t.created_at AS tunnel_created_at, a.id, a.team_id, a.name, a.account_id, a.api_token,
			a.created_at
		FROM server_tunnels t JOIN cloudflare_accounts a ON a.id = t.cloudflare_account_id
		WHERE t.server_id = $1",
	)
	.bind(server)
	.fetch_optional(db)
	.await?
	.map(Into::into);
	Ok(row)
}

#[derive(sqlx::FromRow)]
struct TunnelRow {
	server_id: ServerId,
	cloudflare_account_id: CloudflareAccountId,
	tunnel_id: String,
	tunnel_token: Vec<u8>,
	tunnel_created_at: OffsetDateTime,
	id: CloudflareAccountId,
	team_id: TeamId,
	name: String,
	account_id: String,
	api_token: Vec<u8>,
	created_at: OffsetDateTime,
}

impl From<TunnelRow> for (ServerTunnel, Account) {
	fn from(r: TunnelRow) -> Self {
		(
			ServerTunnel {
				server_id: r.server_id,
				cloudflare_account_id: r.cloudflare_account_id,
				tunnel_id: r.tunnel_id,
				tunnel_token: r.tunnel_token,
				created_at: r.tunnel_created_at,
			},
			Account {
				id: r.id,
				team_id: r.team_id,
				name: r.name,
				account_id: r.account_id,
				api_token: r.api_token,
				created_at: r.created_at,
			},
		)
	}
}

impl Account {
	/// The unsealed API token.
	///
	/// # Errors
	/// `Internal` when it does not open with the instance's key.
	pub fn token(&self, state: &AppState) -> Result<String, ServerError> {
		state.secrets.decrypt(&self.api_token).map_err(|e| {
			tracing::error!(
				cloudflare_account = self.id.0,
				"cannot decrypt a Cloudflare API token: {e}"
			);
			ServerError::Internal
		})
	}
}

/// The hostnames served through the tunnel of `server`: the domains of its applications that
/// ask for it. Sorted, so the same set is the same configuration.
pub async fn tunnel_hosts(
	db: impl PgExecutor<'_>,
	server: ServerId,
) -> Result<Vec<String>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT d.hostname FROM custom_domains d
		JOIN applications a ON a.id = d.application_id
		WHERE a.server_id = $1 AND d.via_tunnel ORDER BY d.hostname",
	)
	.bind(server)
	.fetch_all(db)
	.await
}

/// The hostnames of `application` served through its server's tunnel.
pub async fn application_tunnel_hosts(
	db: impl PgExecutor<'_>,
	application: crate::ids::ApplicationId,
) -> Result<Vec<String>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT hostname FROM custom_domains WHERE application_id = $1 AND via_tunnel
		ORDER BY hostname",
	)
	.bind(application)
	.fetch_all(db)
	.await
}

/// The message for address-keyed access rules on a tunneled domain: Traefik sees the address of
/// `cloudflared`, not of the caller.
pub const ADDRESS_RULES_REFUSED: &str =
	"Access rules keyed on the caller's address do not work through the tunnel yet.";

pub use routes::{accounts_router, tunnel_router};
