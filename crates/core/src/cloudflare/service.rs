//! Cloudflare use cases shared by the JSON API and the web UI: authorize, then validate, then
//! call Cloudflare, then touch the database, then tell the server.
//!
//! An account is a domain concern (a tunnel exists to serve domains), so its rights are those of
//! domains; a server's tunnel is a setting of the server, which needs `update server`.

use axum::http::Method;
use sqlx::PgExecutor;

use super::api::Client;
use super::{Account, ServerTunnel, find_account, tunnel_hosts, tunnel_of};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{CloudflareAccountId, ServerId, TeamId, UserId};
use crate::scope;
use crate::servers::{Server, ServerStatus};
use crate::state::AppState;

/// Unique constraint on `cloudflare_accounts (team_id, name)`.
const NAME_CONSTRAINT: &str = "cloudflare_accounts_team_id_name_key";
const MAX_TOKEN: usize = 256;

/// The tunnel is named after its server, so a person looking at the Cloudflare dashboard knows
/// whose it is.
fn tunnel_name(server: &Server) -> String {
	format!("podkit-{}-{}", server.name, server.id)
}

/// What an account is made from. The token is sealed before it is stored and never read back.
pub struct AccountInput {
	pub name: String,
	pub account_id: String,
	pub api_token: String,
}

fn client<'a>(s: &'a AppState, token: &'a str) -> Client<'a> {
	Client {
		outbound: &s.outbound,
		base: s.config.cloudflare_api.trim_end_matches('/'),
		token,
	}
}

/// Checks that `token` is an active Cloudflare API token and seals it.
async fn verified_seal(s: &AppState, token: &str, account_id: &str) -> AppResult<Vec<u8>> {
	if token.is_empty() || token.len() > MAX_TOKEN || !token.bytes().all(|b| b.is_ascii_graphic()) {
		return Err(ServerError::Validation("invalid API token".to_owned()));
	}
	client(s, token).verify(account_id).await?;
	s.secrets.encrypt(token).map_err(|e| {
		tracing::error!("cannot encrypt a Cloudflare API token: {e}");
		ServerError::Internal
	})
}

/// Saves an account after Cloudflare confirms the token is active; needs `create domain`.
///
/// # Errors
/// `Forbidden`, `Validation`, `Conflict` for a name the team uses, `Cloudflare` when it refuses.
pub async fn create_account(
	s: &AppState,
	user: UserId,
	team: TeamId,
	input: AccountInput,
) -> AppResult<Account> {
	authorize(&s.db, user, team, Action::Create, Resource::Domain).await?;
	let name = input.name.trim().to_owned();
	if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
		return Err(ServerError::Validation("invalid name".to_owned()));
	}
	let account_id = input.account_id.trim().to_ascii_lowercase();
	if account_id.len() != 32 || !account_id.bytes().all(|b| b.is_ascii_hexdigit()) {
		return Err(ServerError::Validation(
			"The account id is 32 hexadecimal characters; it is in the Cloudflare dashboard's URL."
				.to_owned(),
		));
	}
	let token = input.api_token.trim();
	let sealed = verified_seal(s, token, &account_id).await?;
	let account: Account = sqlx::query_as(
		"INSERT INTO cloudflare_accounts (id, team_id, name, account_id, api_token)
		VALUES ($1, $2, $3, $4, $5)
		RETURNING id, team_id, name, account_id, api_token, created_at",
	)
	.bind(CloudflareAccountId::generate())
	.bind(team)
	.bind(&name)
	.bind(&account_id)
	.bind(sealed)
	.fetch_one(&s.db)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_CONSTRAINT) {
			ServerError::Conflict("a Cloudflare account with that name exists".to_owned())
		} else {
			e.into()
		}
	})?;
	audit::log(
		&s.db,
		user,
		team,
		"cloudflare_account.create",
		Target::new("cloudflare_account", account.id.0).named(&account.name),
		Diff::new()
			.set("name", account.name.clone())
			.set("account_id", account.account_id.clone())
			.secret("api_token"),
	)
	.await;
	Ok(account)
}

/// Replaces the API token of an account, after Cloudflare confirms the new one is active for the
/// account: the way out of an expired or revoked token, with the tunnels made with the account
/// kept. Needs `update domain`.
///
/// # Errors
/// `Forbidden`, `NotFound`, `Validation`, `Cloudflare` when it refuses the token.
pub async fn replace_token(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: CloudflareAccountId,
	api_token: &str,
) -> AppResult<Account> {
	authorize(&s.db, user, team, Action::Update, Resource::Domain).await?;
	let account = find_account(&s.db, team, id)
		.await?
		.ok_or(ServerError::NotFound)?;
	let sealed = verified_seal(s, api_token.trim(), &account.account_id).await?;
	let account: Account = sqlx::query_as(
		"UPDATE cloudflare_accounts SET api_token = $3 WHERE id = $1 AND team_id = $2
		RETURNING id, team_id, name, account_id, api_token, created_at",
	)
	.bind(id)
	.bind(team)
	.bind(sealed)
	.fetch_optional(&s.db)
	.await?
	.ok_or(ServerError::NotFound)?;
	audit::log(
		&s.db,
		user,
		team,
		"cloudflare_account.token_replace",
		Target::new("cloudflare_account", account.id.0).named(&account.name),
		Diff::new()
			.set("name", account.name.clone())
			.secret("api_token"),
	)
	.await;
	Ok(account)
}

/// Deletes an account no server's tunnel needs; needs `delete domain`.
///
/// # Errors
/// `Forbidden`, `NotFound`, `Conflict` while a tunnel uses it.
pub async fn delete_account(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: CloudflareAccountId,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Delete, Resource::Domain).await?;
	let account = find_account(&s.db, team, id)
		.await?
		.ok_or(ServerError::NotFound)?;
	let servers: Vec<String> = sqlx::query_scalar(
		"SELECT s.name FROM server_tunnels t JOIN servers s ON s.id = t.server_id
		WHERE t.cloudflare_account_id = $1 ORDER BY s.name LIMIT 3",
	)
	.bind(id)
	.fetch_all(&s.db)
	.await?;
	if !servers.is_empty() {
		return Err(ServerError::Conflict(format!(
			"servers still have a tunnel made with this account ({}): turn their tunnels off first",
			servers.join(", ")
		)));
	}
	sqlx::query("DELETE FROM cloudflare_accounts WHERE id = $1 AND team_id = $2")
		.bind(id)
		.bind(team)
		.execute(&s.db)
		.await?;
	audit::log(
		&s.db,
		user,
		team,
		"cloudflare_account.delete",
		Target::new("cloudflare_account", account.id.0).named(&account.name),
		Diff::new().set("name", account.name.clone()),
	)
	.await;
	Ok(())
}

/// The team's accounts; needs `read domain`.
///
/// # Errors
/// `Forbidden`.
pub async fn list_accounts(s: &AppState, user: UserId, team: TeamId) -> AppResult<Vec<Account>> {
	authorize(&s.db, user, team, Action::Read, Resource::Domain).await?;
	Ok(super::list_accounts(&s.db, team).await?)
}

/// A server's tunnel, for its settings page.
#[derive(Debug, Clone)]
pub struct TunnelView {
	pub tunnel_id: String,
	pub account: Account,
}

/// The tunnel `server` has, if any; needs `read server`.
///
/// # Errors
/// `Forbidden`, `ServerNotFound`.
pub async fn tunnel(
	s: &AppState,
	user: UserId,
	team: TeamId,
	server: ServerId,
) -> AppResult<Option<TunnelView>> {
	authorize(&s.db, user, team, Action::Read, Resource::Server).await?;
	let server = scope::server(&s.db, team, server).await?;
	Ok(tunnel_of(&s.db, server.id)
		.await?
		.map(|(tunnel, account)| TunnelView {
			tunnel_id: tunnel.tunnel_id,
			account,
		}))
}

/// Has a running Traefik take or drop its `tunnel` entrypoint now, rather than at the next
/// deploy. Best effort: a server with no proxy yet starts it with its first routed deploy.
async fn refresh_proxy(s: &AppState, server: &Server) {
	let result: AppResult<()> = async {
		let client = s.agents.client(s, server).await?;
		let containers: Vec<proto::ContainerInfo> = client
			.json(Method::GET, "/v1/containers", None::<&()>)
			.await?;
		if containers
			.iter()
			.any(|c| c.name == proto::TRAEFIK_CONTAINER)
		{
			client
				.ensure_ingress(
					&crate::dns_providers::ingress_for(s, server).await?,
					crate::agents::IngressCall::BestEffort,
				)
				.await?;
		}
		Ok(())
	}
	.await;
	if let Err(e) = result {
		tracing::warn!(server = %server.id, "the proxy did not pick up the tunnel: {e}");
	}
}

/// Makes a tunnel with `account`, gives its token to the server's agent, which runs
/// `cloudflared`, and stores it; needs `update server`. Traefik gets the entrypoint the tunnel
/// forwards to with the next deploy of a tunneled domain.
///
/// # Errors
/// `Forbidden`, `ServerNotFound`, `NotFound` for an account that is not the team's, `Conflict`
/// when the server has a tunnel, `Validation` on podgate, `Cloudflare` when it refuses, and the
/// agent's error; a tunnel made and not delivered is deleted again.
pub async fn enable(
	s: &AppState,
	user: UserId,
	team: TeamId,
	server: ServerId,
	account: CloudflareAccountId,
) -> AppResult<TunnelView> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, server).await?;
	let account = find_account(&s.db, team, account)
		.await?
		.ok_or(ServerError::NotFound)?;
	// One agent runs one `cloudflared`: a tunnel of any row of the host takes its place.
	for row in crate::servers::host_ids(&s.db, server.id).await? {
		if tunnel_of(&s.db, row).await?.is_some() {
			return Err(ServerError::Conflict(
				"this server already has a Cloudflare Tunnel".to_owned(),
			));
		}
	}
	if s.config.ingress_for(&server).proxy != proto::Proxy::Traefik {
		return Err(ServerError::Validation(
			"Cloudflare Tunnel needs Traefik on this server for now.".to_owned(),
		));
	}
	if !server.is_local && server.status != ServerStatus::Active {
		return Err(ServerError::ServerNotReady);
	}
	let agent = s.agents.client(s, &server).await?;
	if !agent
		.health()
		.await?
		.features
		.iter()
		.any(|f| f == proto::FEATURE_TUNNEL)
	{
		return Err(ServerError::Validation(
			"the agent on this server cannot run a tunnel; update podkit-agent".to_owned(),
		));
	}

	let token = account.token(s)?;
	let cloudflare = client(s, &token);
	let tunnel_id = cloudflare
		.create_tunnel(&account.account_id, &tunnel_name(&server))
		.await?;
	let delivered = async {
		let run_token = cloudflare
			.tunnel_token(&account.account_id, &tunnel_id)
			.await?;
		let sealed = s.secrets.encrypt(&run_token).map_err(|e| {
			tracing::error!("cannot encrypt a tunnel token: {e}");
			ServerError::Internal
		})?;
		agent
			.put_tunnel(&proto::TunnelCredentials {
				token: proto::TunnelSecret::new(run_token),
			})
			.await?;
		Ok::<_, ServerError>(sealed)
	}
	.await;
	let sealed = match delivered {
		Ok(sealed) => sealed,
		Err(e) => {
			// Best effort: nothing connected to it yet.
			if let Err(cleanup) = cloudflare
				.delete_tunnel(&account.account_id, &tunnel_id)
				.await
			{
				tracing::warn!(server = %server.id, "cannot delete the unused tunnel: {cleanup}");
			}
			return Err(e);
		}
	};
	let stored: Result<ServerTunnel, sqlx::Error> = sqlx::query_as(
		"INSERT INTO server_tunnels (server_id, cloudflare_account_id, tunnel_id, tunnel_token)
		VALUES ($1, $2, $3, $4)
		RETURNING server_id, cloudflare_account_id, tunnel_id, tunnel_token, created_at",
	)
	.bind(server.id)
	.bind(account.id)
	.bind(&tunnel_id)
	.bind(sealed)
	.fetch_one(&s.db)
	.await;
	if let Err(e) = stored {
		let _ = agent.send(Method::DELETE, "/v1/tunnel").await;
		let _ = cloudflare
			.delete_tunnel(&account.account_id, &tunnel_id)
			.await;
		return Err(e.into());
	}
	refresh_proxy(s, &server).await;
	audit::log(
		&s.db,
		user,
		team,
		"server.tunnel_enable",
		Target::new("server", server.id).named(&server.name),
		Diff::new()
			.set("cloudflare_account", account.name.clone())
			.set("tunnel_id", tunnel_id.clone()),
	)
	.await;
	Ok(TunnelView { tunnel_id, account })
}

/// What turning a tunnel off did.
#[derive(Debug, Clone, Default)]
pub struct Disabled {
	/// The agent was asked to stop `cloudflared`.
	pub asked: bool,
	/// For a forced one: why Cloudflare did not delete the tunnel, which is then still there.
	pub left_at_cloudflare: Option<String>,
	/// For a forced one: the domains taken off the tunnel in podkit alone. Their routes and
	/// records at Cloudflare stay.
	pub domains_released: Vec<String>,
}

/// Stops `cloudflared`, deletes the tunnel at Cloudflare and forgets it; needs `update server`.
///
/// With `force`, the server's name typed exactly, the tunnel is forgotten whatever Cloudflare and
/// the agent say: the way out of a token that expired or was revoked, where Cloudflare refuses
/// the delete and every other step that needs the tunnel gone refuses with it. Cloudflare and
/// the agent are still tried, and what they refused is in the answer. Domains served through the
/// tunnel are turned off in podkit (their routes and records at Cloudflare are not touched),
/// where without `force` they refuse the delete.
///
/// # Errors
/// `Forbidden`, `ServerNotFound`, `NotFound` when there is none, `Validation` for a `force`
/// that is not the server's name, `Conflict` while a domain is served through it, `Cloudflare`
/// when it refuses (the tunnel may still have connections: try again in a minute).
///
/// The agent is asked once, at this moment: one that does not answer (the host is gone) is left
/// alone, so that a tunnel, and with it the server, can still be removed. `asked` says whether it
/// was; when not, `cloudflared` is still running on the host, if the host is.
pub async fn disable(
	s: &AppState,
	user: UserId,
	team: TeamId,
	server: ServerId,
	force: Option<&str>,
) -> AppResult<Disabled> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, server).await?;
	if let Some(typed) = force
		&& typed != server.name
	{
		return Err(ServerError::Validation(
			"force must be the server's name, typed exactly.".to_owned(),
		));
	}
	let forced = force.is_some();
	let (tunnel, account) = tunnel_of(&s.db, server.id)
		.await?
		.ok_or(ServerError::NotFound)?;
	let hosts = tunnel_hosts(&s.db, server.id).await?;
	if !hosts.is_empty() && !forced {
		return Err(ServerError::Conflict(format!(
			"domains are still served through this tunnel ({}): turn that off for them first",
			hosts.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
		)));
	}
	let mut done = Disabled::default();
	if let Some(agent) = s.agents.answering(s, &server).await {
		match agent.send(Method::DELETE, "/v1/tunnel").await {
			Ok(()) => done.asked = true,
			Err(e) if forced => {
				tracing::warn!(server = %server.id, "the agent did not stop cloudflared: {e}");
			}
			Err(e) => return Err(e.into()),
		}
	} else {
		tracing::warn!(server = %server.id, "the agent does not answer; its tunnel is removed at Cloudflare only");
	}
	let deleted = match account.token(s) {
		Ok(token) => {
			client(s, &token)
				.delete_tunnel(&account.account_id, &tunnel.tunnel_id)
				.await
		}
		Err(e) => Err(e),
	};
	match deleted {
		Ok(()) => {}
		Err(e) if forced => done.left_at_cloudflare = Some(e.to_string()),
		Err(e) => return Err(e),
	}
	let mut tx = s.db.begin().await?;
	sqlx::query("DELETE FROM server_tunnels WHERE server_id = $1")
		.bind(server.id)
		.execute(&mut *tx)
		.await?;
	if forced {
		sqlx::query(
			"UPDATE custom_domains SET via_tunnel = FALSE
			WHERE via_tunnel AND application_id IN (SELECT id FROM applications WHERE server_id = $1)",
		)
		.bind(server.id)
		.execute(&mut *tx)
		.await?;
	}
	tx.commit().await?;
	done.domains_released = hosts;
	// Not asked of an agent that just did not answer: it would cost its whole timeout again.
	if done.asked {
		refresh_proxy(s, &server).await;
	}
	let mut diff = Diff::new()
		.set("tunnel_id", tunnel.tunnel_id.clone())
		.set("agent_asked", done.asked);
	if forced {
		diff = diff
			.set("forced", true)
			.set("deleted_at_cloudflare", done.left_at_cloudflare.is_none())
			.set("domains_released", done.domains_released.clone());
	}
	audit::log(
		&s.db,
		user,
		team,
		"server.tunnel_disable",
		Target::new("server", server.id).named(&server.name),
		diff,
	)
	.await;
	Ok(done)
}

/// What a domain change needs of Cloudflare, loaded once.
pub(crate) struct Route {
	account: String,
	tunnel: String,
	token: String,
}

/// The tunnel of `server`, ready to call; `None` when it has none.
pub(crate) async fn route(
	s: &AppState,
	db: impl PgExecutor<'_>,
	server: ServerId,
) -> AppResult<Option<Route>> {
	let Some((tunnel, account)) = tunnel_of(db, server).await? else {
		return Ok(None);
	};
	Ok(Some(Route {
		token: account.token(s)?,
		account: account.account_id,
		tunnel: tunnel.tunnel_id,
	}))
}

impl Route {
	fn client<'a>(&'a self, s: &'a AppState) -> Client<'a> {
		client(s, &self.token)
	}

	fn service() -> String {
		format!("http://{}:{}", proto::TRAEFIK_CONTAINER, proto::TUNNEL_PORT)
	}

	/// Sends `host` through the tunnel: its zone must exist in the account, the tunnel's routes
	/// become `hosts` (every host served through it, `host` included), and `host` is a proxied
	/// record that points at the tunnel.
	pub(crate) async fn add(&self, s: &AppState, host: &str, hosts: &[String]) -> AppResult<()> {
		let cloudflare = self.client(s);
		let zone = cloudflare.zone(host).await?;
		cloudflare
			.configure(&self.account, &self.tunnel, hosts, &Self::service())
			.await?;
		cloudflare.point(&zone, host, &self.tunnel).await
	}

	/// Takes `host` off the tunnel: its routes become `hosts` (what remains) and its record goes.
	pub(crate) async fn remove(&self, s: &AppState, host: &str, hosts: &[String]) -> AppResult<()> {
		let cloudflare = self.client(s);
		cloudflare
			.configure(&self.account, &self.tunnel, hosts, &Self::service())
			.await?;
		match cloudflare.zone(host).await {
			Ok(zone) => cloudflare.unpoint(&zone, host).await,
			// The zone left the account: there is no record of ours to remove.
			Err(ServerError::Validation(_)) => Ok(()),
			Err(e) => Err(e),
		}
	}
}

/// Takes the tunneled domains of an application off the tunnel before the application is
/// deleted, so Cloudflare holds no route or record for names nobody serves. A failure is
/// logged: the application is deleted either way, and what is left is harmless.
pub async fn before_app_removed(s: &AppState, app: &crate::applications::Application) {
	let result: AppResult<()> = async {
		let mine = super::application_tunnel_hosts(&s.db, app.id).await?;
		let Some(route) = route(s, &s.db, app.server_id).await? else {
			return Ok(());
		};
		let remaining: Vec<String> = tunnel_hosts(&s.db, app.server_id)
			.await?
			.into_iter()
			.filter(|h| !mine.contains(h))
			.collect();
		for host in &mine {
			route.remove(s, host, &remaining).await?;
		}
		Ok(())
	}
	.await;
	if let Err(e) = result {
		tracing::warn!(
			application = app.id.0,
			"Cloudflare still holds routes of a deleted application: {e}"
		);
	}
}

/// Sends a server its tunnel token again when it has a tunnel and the agent holds none (its data
/// directory was wiped, or the agent was reinstalled). Part of the status sync: one `GET` per
/// sweep for a server with a tunnel, nothing for the rest or for an agent that predates it.
pub async fn reconcile(
	s: &AppState,
	server: &Server,
	client: &crate::agents::AgentClient,
	health: &proto::Health,
) {
	if !health.features.iter().any(|f| f == proto::FEATURE_TUNNEL) {
		return;
	}
	let result: AppResult<()> = async {
		let Some((tunnel, _)) = tunnel_of(&s.db, server.id).await? else {
			return Ok(());
		};
		let held: proto::TunnelHeld = client.json(Method::GET, "/v1/tunnel", None::<&()>).await?;
		if held.held {
			return Ok(());
		}
		let token = s.secrets.decrypt(&tunnel.tunnel_token).map_err(|e| {
			tracing::error!(server = %server.id, "cannot decrypt a tunnel token: {e}");
			ServerError::Internal
		})?;
		client
			.put_tunnel(&proto::TunnelCredentials {
				token: proto::TunnelSecret::new(token),
			})
			.await?;
		tracing::info!(server = %server.id, "sent the tunnel token the server did not hold");
		Ok(())
	}
	.await;
	if let Err(e) = result {
		tracing::warn!(server = %server.id, "cannot send the tunnel token: {e}");
	}
}
