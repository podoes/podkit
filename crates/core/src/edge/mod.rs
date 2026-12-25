//! An application served by the proxy of another server (#247, `docs/remote-routing.md`).
//!
//! Its custom domains point at one server, the edge. The edge's proxy holds their certificates
//! and access rules, and sends each request to the application's own server over that server's
//! private address, to a proxy entrypoint that is bound to nothing else. The application keeps
//! its rolling deploys, replicas and retries on its own server; the edge only needs to know
//! where the application is, so its table changes when domains or placement do.

mod routes;

pub use routes::router;

#[cfg(test)]
mod tests;

use axum::http::Method;
use std::net::{IpAddr, SocketAddr};

use proto::{PRIVATE_ENTRY_PORT, PrivateEntry, RemoteRoute, RemoteRoutes, Routing};
use sqlx::PgPool;

use crate::applications::{self, Application};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::deployments;
use crate::deployments::routing::custom_routing;
use crate::dns_providers;
use crate::error::{AppResult, ServerError};
use crate::health_gate;
use crate::ids::{ApplicationId, ProjectId, ServerId, TeamId, UserId};
use crate::scope;
use crate::servers::{self, Server, ServerStatus, health};
use crate::state::AppState;

/// The edge the application was given, if any (it may be the application's own server).
///
/// # Errors
/// The query fails.
pub async fn edge_of(
	db: impl sqlx::PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Option<ServerId>, sqlx::Error> {
	sqlx::query_scalar("SELECT edge_server_id FROM applications WHERE id = $1")
		.bind(app)
		.fetch_one(db)
		.await
}

/// The edge server of an application served from another one, or `None` when its own server
/// answers.
///
/// # Errors
/// The query fails.
pub async fn edge_server(
	db: &PgPool,
	application: &Application,
) -> Result<Option<Server>, sqlx::Error> {
	match edge_of(db, application.id).await? {
		Some(edge) if edge != application.server_id => servers::find(db, edge).await,
		_ => Ok(None),
	}
}

async fn private_address(db: &PgPool, server: ServerId) -> Result<Option<IpAddr>, sqlx::Error> {
	Ok(health::get(db, server)
		.await?
		.and_then(|a| a.private_address))
}

/// The entrypoint `server`'s proxy offers to edges: only when it has a private address and
/// runs an application some other server is the edge of, so the proxy of every other server
/// keeps its configuration.
///
/// # Errors
/// The query fails.
pub async fn private_entry(
	db: &PgPool,
	server: &Server,
) -> Result<Option<PrivateEntry>, sqlx::Error> {
	let host = servers::host_ids(db, server.id).await?;
	let has_remote_apps: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM applications
			WHERE server_id = ANY($1) AND edge_server_id IS NOT NULL AND edge_server_id <> server_id)",
	)
	.bind(&host)
	.fetch_one(db)
	.await?;
	if !has_remote_apps {
		return Ok(None);
	}
	// One proxy has one private listener, whichever row's push sets it up: the address is that
	// of a row whose applications edges serve.
	let ip = sqlx::query_scalar::<_, String>(
		"SELECT s.private_address FROM servers s
		WHERE s.id = ANY($1) AND s.private_address IS NOT NULL
		ORDER BY EXISTS (SELECT 1 FROM applications a WHERE a.server_id = s.id
			AND a.edge_server_id IS NOT NULL AND a.edge_server_id <> a.server_id) DESC, s.id
		LIMIT 1",
	)
	.bind(&host)
	.fetch_optional(db)
	.await?
	.and_then(|a| a.parse::<IpAddr>().ok());
	let Some(ip) = ip else {
		return Ok(None);
	};
	Ok(Some(PrivateEntry {
		host_ip: ip.to_string(),
		port: PRIVATE_ENTRY_PORT,
	}))
}

/// What the edge's proxy routes to other servers: every application that names a row of
/// `edge`'s host as its edge and runs elsewhere, with a private address to reach it on. The
/// proxy replaces its whole table, so one row's push names what every row's applications need. An application with no
/// custom domain, or reachable only from inside, has nothing to route.
///
/// # Errors
/// The database fails, or a route's rules cannot be loaded.
pub async fn table(state: &AppState, edge: &Server) -> Result<RemoteRoutes, ServerError> {
	let ingress = dns_providers::ingress_for(state, edge).await?;
	let rows: Vec<(ApplicationId, ServerId)> = sqlx::query_as(
		"SELECT id, server_id FROM applications
		WHERE edge_server_id = ANY($1) AND server_id <> edge_server_id ORDER BY id",
	)
	.bind(servers::host_ids(&state.db, edge.id).await?)
	.fetch_all(&state.db)
	.await?;
	let mut routes = Vec::new();
	for (id, backend_server) in rows {
		let Some(application) = applications::find_by_id(&state.db, id).await? else {
			continue;
		};
		let Some(ip) = private_address(&state.db, backend_server).await? else {
			tracing::warn!(
				application = id.0,
				server = %backend_server,
				"the server of an edge-served application has no private address, so it is not routed"
			);
			continue;
		};
		let custom = custom_routing(state, &application, edge)
			.await
			.map_err(|e| ServerError::Validation(format!("{e:?}")))?;
		if custom.internal_only || custom.hosts().is_empty() {
			continue;
		}
		let health_path = match health_gate::config(&state.db, id).await? {
			Some(config) if config.kind == health_gate::Kind::Http => config.path,
			_ => "/".to_owned(),
		};
		routes.push(RemoteRoute {
			service: format!("app-{id}"),
			routing: Routing {
				http_hosts: Vec::new(),
				https_hosts: custom.https_hosts,
				dns_hosts: custom.dns_hosts,
				paths: custom.paths,
				www: custom.www,
				https_port: Some(ingress.https_port).filter(|p| *p != 443),
				access: custom.access,
				edge_hosts: Vec::new(),
				tunnel_hosts: Vec::new(),
				request_log: false,
			},
			backend: SocketAddr::new(ip, PRIVATE_ENTRY_PORT).to_string(),
			health_path,
		});
	}
	Ok(RemoteRoutes { ingress, routes })
}

/// Sends the edge its table; the proxy replaces what it had.
///
/// # Errors
/// The table cannot be built, or the server's agent does not take it.
pub async fn push(state: &AppState, edge: &Server) -> Result<(), ServerError> {
	let table = table(state, edge).await?;
	let client = state.agents.client(state, edge).await?;
	// The ordinary timeout: the agent finishes the setup on its own task, a push that gave up
	// is repeated by the next sweep, and the status sync must not wait for a stuck agent.
	client
		.send_json(Method::PUT, "/v1/ingress/remote-routes", &table)
		.await?;
	sqlx::query("UPDATE servers SET remote_routes_pushed = $2 WHERE id = $1")
		.bind(edge.id)
		.bind(!table.routes.is_empty())
		.execute(&state.db)
		.await?;
	Ok(())
}

/// [`push`], leaving a failure to the next sweep.
pub async fn refresh(state: &AppState, edge: &Server) {
	if let Err(e) = push(state, edge).await {
		tracing::warn!(server = %edge.id, error = %e, "the remote routes could not be pushed; the next sweep repeats it");
	}
}

/// Pushes the table of every edge that has an application to serve, and of every server that
/// still holds routes from an earlier push, so a push that was lost (an agent that was down, a
/// restart, the last application gone) is repeated within one sweep.
pub async fn sweep(state: &AppState) {
	let edges: Vec<ServerId> = match sqlx::query_scalar(
		"SELECT edge_server_id FROM applications
			WHERE edge_server_id IS NOT NULL AND edge_server_id <> server_id
		UNION SELECT id FROM servers WHERE remote_routes_pushed",
	)
	.fetch_all(&state.db)
	.await
	{
		Ok(edges) => edges,
		Err(e) => {
			tracing::warn!(error = %e, "the edge sweep could not list the edges");
			return;
		}
	};
	for id in edges {
		let Ok(Some(edge)) = servers::find(&state.db, id).await else {
			continue;
		};
		if edge.status != ServerStatus::Active {
			continue;
		}
		refresh(state, &edge).await;
	}
}

/// Refuses a server an edge-served application cannot be reached on: it needs a private
/// address, and its proxy must be Traefik.
///
/// # Errors
/// `Validation` with the way out.
pub async fn check_backend(
	state: &AppState,
	edge: &Server,
	backend: &Server,
) -> Result<(), ServerError> {
	if state.config.ingress_for(backend).proxy != proto::Proxy::Traefik
		|| state.config.ingress_for(edge).proxy != proto::Proxy::Traefik
	{
		return Err(ServerError::Validation(
			"Serving an application from another server needs Traefik on both servers.".to_owned(),
		));
	}
	if private_address(&state.db, backend.id).await?.is_none() {
		return Err(ServerError::Validation(format!(
			"{} has no private address, so {} cannot reach it. Give it one on its page, or serve the application from its own server.",
			backend.name, edge.name
		)));
	}
	Ok(())
}

/// Refuses a move of `application` to `to` that its edge could not reach.
///
/// # Errors
/// `Validation` with the way out.
pub async fn check_move(
	state: &AppState,
	application: &Application,
	to: &Server,
) -> Result<(), ServerError> {
	let Some(edge) = edge_of(&state.db, application.id).await? else {
		return Ok(());
	};
	if edge == to.id {
		return Ok(());
	}
	let Some(edge) = servers::find(&state.db, edge).await? else {
		return Ok(());
	};
	check_backend(state, &edge, to).await
}

/// Where an application is served from, for its page and the API.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct EdgeView {
	/// The server that runs it.
	pub server_id: ServerId,
	/// The edge, when another server answers its custom domains.
	pub edge_server_id: Option<ServerId>,
}

/// Where the application is served from.
///
/// # Errors
/// `Forbidden` without `read application`; the application is not the team's.
pub async fn get(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<EdgeView> {
	authorize(db, user, team, Action::Read, Resource::Application).await?;
	let application = scope::application(db, team, project, app).await?;
	let edge = edge_of(db, application.id)
		.await?
		.filter(|e| *e != application.server_id);
	Ok(EdgeView {
		server_id: application.server_id,
		edge_server_id: edge,
	})
}

/// Serves the application's custom domains from `edge`, or from its own server again with
/// `None`. The application is redeployed, so its server answers the edge on the private
/// entrypoint (or stops), and both the new and the old edge get their table.
///
/// # Errors
/// `Forbidden` without `update application`; `ServerNotFound` for a server the team may not use;
/// `Validation` when the edge or the application's server cannot do it.
pub async fn set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	edge: Option<ServerId>,
) -> AppResult<EdgeView> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let before = edge_of(&s.db, application.id)
		.await?
		.filter(|e| *e != application.server_id);
	let edge = edge.filter(|e| *e != application.server_id);
	if edge.is_some()
		&& !crate::cloudflare::application_tunnel_hosts(&s.db, application.id)
			.await?
			.is_empty()
	{
		return Err(ServerError::Validation(
			"Its domains are served through its server's Cloudflare Tunnel: turn that off for them before another server answers for it."
				.to_owned(),
		));
	}
	let edge_server = match edge {
		Some(id) => {
			let edge_server = scope::placeable_server(&s.db, team, id).await?;
			if edge_server.status != ServerStatus::Active {
				return Err(ServerError::Validation(format!(
					"{} is not active, so it cannot answer for the application.",
					edge_server.name
				)));
			}
			let backend = scope::resource_server(&s.db, team, application.server_id).await?;
			check_backend(s, &edge_server, &backend).await?;
			Some(edge_server)
		}
		None => None,
	};
	sqlx::query("UPDATE applications SET edge_server_id = $2 WHERE id = $1")
		.bind(application.id)
		.bind(edge)
		.execute(&s.db)
		.await?;
	let name = |id: Option<ServerId>, found: Option<&Server>| {
		found.map_or_else(
			|| id.map_or_else(|| "its own server".to_owned(), |i| i.to_string()),
			|s| s.name.clone(),
		)
	};
	let old_server = match before {
		Some(id) => servers::find(&s.db, id).await?,
		None => None,
	};
	audit::log(
		&s.db,
		user,
		team,
		"app.edge",
		Target::new("application", application.id)
			.named(&application.slug)
			.in_project(project),
		Diff::new().changed(
			"edge",
			name(before, old_server.as_ref()).as_str(),
			name(edge, edge_server.as_ref()).as_str(),
		),
	)
	.await;
	if deployments::latest_running(&s.db, application.id)
		.await?
		.is_some()
	{
		deployments::queue(s, &application, Some(user), None).await?;
	}
	for server in edge_server.iter().chain(old_server.iter()) {
		refresh(s, server).await;
	}
	Ok(EdgeView {
		server_id: application.server_id,
		edge_server_id: edge,
	})
}
