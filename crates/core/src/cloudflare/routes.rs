//! `/api/v1/teams/{team}/cloudflare-accounts` and `/api/v1/teams/{team}/servers/{server}/tunnel`.
//! The use cases are in [`super::service`].

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::Account;
use super::service::{self, AccountInput, TunnelView};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{CloudflareAccountId, ServerId, TeamId};
use crate::state::AppState;

pub fn accounts_router() -> Router<AppState> {
	Router::new()
		.route("/", post(create).get(list))
		.route("/{id}", axum::routing::delete(remove))
}

pub fn tunnel_router() -> Router<AppState> {
	Router::new().route("/", axum::routing::get(show).put(enable).delete(disable))
}

#[derive(Deserialize)]
struct AccountBody {
	name: String,
	account_id: String,
	/// An API token with Account > Cloudflare Tunnel > Edit, Zone > DNS > Edit and Zone > Zone >
	/// Read. It goes in once and does not come back out.
	api_token: String,
}

/// No token.
#[derive(Serialize)]
struct AccountView {
	id: CloudflareAccountId,
	name: String,
	account_id: String,
	created_at: String,
}

impl From<&Account> for AccountView {
	fn from(a: &Account) -> Self {
		Self {
			id: a.id,
			name: a.name.clone(),
			account_id: a.account_id.clone(),
			created_at: a.created_at.to_string(),
		}
	}
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<AccountBody>,
) -> AppResult<Json<AccountView>> {
	let account = service::create_account(
		&s,
		user.id,
		team,
		AccountInput {
			name: body.name,
			account_id: body.account_id,
			api_token: body.api_token,
		},
	)
	.await?;
	Ok(Json(AccountView::from(&account)))
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<AccountView>>> {
	let accounts = service::list_accounts(&s, user.id, team).await?;
	Ok(Json(accounts.iter().map(AccountView::from).collect()))
}

#[derive(Serialize)]
struct Removed {
	id: CloudflareAccountId,
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, CloudflareAccountId)>,
) -> AppResult<Json<Removed>> {
	service::delete_account(&s, user.id, team, id).await?;
	Ok(Json(Removed { id }))
}

#[derive(Serialize)]
struct TunnelResponse {
	enabled: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	tunnel_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	account: Option<AccountView>,
	/// After turning it off while the agent did not answer.
	#[serde(skip_serializing_if = "Option::is_none")]
	note: Option<String>,
}

impl From<Option<TunnelView>> for TunnelResponse {
	fn from(view: Option<TunnelView>) -> Self {
		Self {
			enabled: view.is_some(),
			tunnel_id: view.as_ref().map(|v| v.tunnel_id.clone()),
			account: view.as_ref().map(|v| AccountView::from(&v.account)),
			note: None,
		}
	}
}

async fn show(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
) -> AppResult<Json<TunnelResponse>> {
	Ok(Json(
		service::tunnel(&s, user.id, team, server).await?.into(),
	))
}

#[derive(Deserialize)]
struct EnableBody {
	cloudflare_account_id: CloudflareAccountId,
}

async fn enable(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
	Json(body): Json<EnableBody>,
) -> AppResult<Json<TunnelResponse>> {
	let view = service::enable(&s, user.id, team, server, body.cloudflare_account_id).await?;
	Ok(Json(Some(view).into()))
}

async fn disable(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
) -> AppResult<Json<TunnelResponse>> {
	let asked = service::disable(&s, user.id, team, server).await?;
	let mut answer = TunnelResponse::from(None);
	if !asked {
		answer.note = Some(
			"The server's agent did not answer, so cloudflared was not stopped on the host; the tunnel is deleted at Cloudflare."
				.to_owned(),
		);
	}
	Ok(Json(answer))
}
