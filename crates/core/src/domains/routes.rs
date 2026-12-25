use axum::extract::{Path, State};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{Domain, service};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{ApplicationId, DnsProviderId, DomainId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route("/{domain_id}", delete(api!(remove)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateDomainRequest {
	/// `*.example.com` is a wildcard, which needs `dns_provider_id`.
	pub hostname: String,
	/// The DNS provider that proves the certificate over DNS-01; absent is HTTP-01.
	#[serde(default)]
	pub dns_provider_id: Option<DnsProviderId>,
	/// Serve only this path of the host (`/api`: the path itself and below), so applications can
	/// share a host. Absent is the whole host.
	#[serde(default)]
	pub path_prefix: String,
	/// The application sees the path without `path_prefix`.
	#[serde(default)]
	pub strip_prefix: bool,
	/// Serve the host through the Cloudflare Tunnel of the application's server.
	#[serde(default)]
	pub via_tunnel: bool,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DomainResponse {
	pub id: DomainId,
	pub application_id: ApplicationId,
	pub hostname: String,
	pub dns_provider_id: Option<DnsProviderId>,
	pub path_prefix: String,
	pub strip_prefix: bool,
	pub via_tunnel: bool,
}

impl From<&Domain> for DomainResponse {
	fn from(d: &Domain) -> Self {
		Self {
			id: d.id,
			application_id: d.application_id,
			hostname: d.hostname.clone(),
			dns_provider_id: d.dns_provider_id,
			path_prefix: d.path_prefix.clone(),
			strip_prefix: d.strip_prefix,
			via_tunnel: d.via_tunnel,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DeleteDomainResponse {
	pub id: DomainId,
}

/// Routes a custom hostname to an application. The user's own DNS must
/// point the hostname at the target server, podkit doesn't verify that
/// (it'll just be self-evident when it doesn't work). If `ACME_EMAIL` is
/// configured, this domain gets an automatic HTTPS router on the next
/// deploy; otherwise it's HTTP-only. Caller must hold `create domain` on
/// the team.
pub async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Json(body): Json<CreateDomainRequest>,
) -> AppResult<Json<DomainResponse>> {
	let domain = service::create(
		&s,
		user.id,
		team,
		project,
		app,
		&service::NewDomain {
			hostname: &body.hostname,
			dns_provider: body.dns_provider_id,
			path_prefix: &body.path_prefix,
			strip_prefix: body.strip_prefix,
			via_tunnel: body.via_tunnel,
		},
	)
	.await?;
	Ok(Json(DomainResponse::from(&domain)))
}

/// Lists an application's custom domains; caller must hold `read domain`
/// on the team.
pub async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> AppResult<Json<Vec<DomainResponse>>> {
	let list = service::list(&s.db, user.id, team, project, app).await?;
	Ok(Json(
		list.domains.iter().map(DomainResponse::from).collect(),
	))
}

/// Unroutes a custom domain; caller must hold `delete domain` on the team.
/// Must belong to the application named in the path.
pub async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, DomainId)>,
) -> AppResult<Json<DeleteDomainResponse>> {
	let id = service::remove(&s, user.id, team, project, app, id).await?;
	Ok(Json(DeleteDomainResponse { id }))
}
