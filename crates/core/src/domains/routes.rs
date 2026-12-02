use axum::extract::{Path, State};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{Domain, service};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{ApplicationId, DnsProviderId, DomainId, ProjectId, TeamId};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(create).get(list))
		.route("/{domain_id}", delete(remove))
}

#[derive(Deserialize)]
pub struct CreateDomainRequest {
	/// `*.example.com` is a wildcard, which needs `dns_provider_id`.
	pub hostname: String,
	/// The DNS provider that proves the certificate over DNS-01; absent is HTTP-01.
	#[serde(default)]
	pub dns_provider_id: Option<DnsProviderId>,
}

#[derive(Serialize)]
pub struct DomainResponse {
	pub id: DomainId,
	pub application_id: ApplicationId,
	pub hostname: String,
	pub dns_provider_id: Option<DnsProviderId>,
}

impl From<&Domain> for DomainResponse {
	fn from(d: &Domain) -> Self {
		Self {
			id: d.id,
			application_id: d.application_id,
			hostname: d.hostname.clone(),
			dns_provider_id: d.dns_provider_id,
		}
	}
}

#[derive(Serialize)]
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
		&s.db,
		user.id,
		team,
		project,
		app,
		&body.hostname,
		body.dns_provider_id,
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
	let id = service::remove(&s.db, user.id, team, project, app, id).await?;
	Ok(Json(DeleteDomainResponse { id }))
}
