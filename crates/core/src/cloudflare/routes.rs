//! `/api/v1/teams/{team}/cloudflare-accounts` and `/api/v1/teams/{team}/servers/{server}/tunnel`.
//! The use cases are in [`super::service`].

use axum::extract::{Path, Query, State};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::Account;
use super::service::{self, AccountInput, TunnelView};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{CloudflareAccountId, ServerId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn accounts_router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route("/{id}", axum::routing::delete(api!(remove)))
		.route("/{id}/token", axum::routing::put(api!(replace_token)))
}

pub fn tunnel_router() -> Router<AppState> {
	Router::new().route(
		"/",
		axum::routing::get(api!(show))
			.put(api!(enable))
			.delete(api!(disable)),
	)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AccountBody {
	name: String,
	account_id: String,
	/// An API token with Account > Cloudflare Tunnel > Edit, Zone > DNS > Edit and Zone > Zone >
	/// Read. It goes in once and does not come back out.
	api_token: String,
}

/// No token.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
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

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct TokenBody {
	/// The new token, checked with Cloudflare for the account before it replaces the old one.
	api_token: String,
}

async fn replace_token(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, CloudflareAccountId)>,
	Json(body): Json<TokenBody>,
) -> AppResult<Json<AccountView>> {
	let account = service::replace_token(&s, user.id, team, id, &body.api_token).await?;
	Ok(Json(AccountView::from(&account)))
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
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
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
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
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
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

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct DisableQuery {
	/// Forget the tunnel although Cloudflare or the agent refuses.
	#[serde(default)]
	force: bool,
	/// With `force`: the server's name.
	#[serde(default)]
	confirm: String,
}

async fn disable(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, server)): Path<(TeamId, ServerId)>,
	Query(query): Query<DisableQuery>,
) -> AppResult<Json<TunnelResponse>> {
	let force = query.force.then_some(query.confirm.as_str());
	let done = service::disable(&s, user.id, team, server, force).await?;
	let mut answer = TunnelResponse::from(None);
	let mut notes = Vec::new();
	if !done.asked {
		notes.push(
			"The server's agent did not answer, so cloudflared was not stopped on the host; the tunnel is deleted at Cloudflare."
				.to_owned(),
		);
	}
	if let Some(why) = &done.left_at_cloudflare {
		notes = vec![format!(
			"Cloudflare did not delete the tunnel ({why}): it is forgotten here and still exists there, with the routes and DNS records of {} domain(s); remove them in the Cloudflare dashboard. cloudflared {} on the host.",
			done.domains_released.len(),
			if done.asked {
				"was stopped"
			} else {
				"may still run"
			},
		)];
	}
	if !notes.is_empty() {
		answer.note = Some(notes.join(" "));
	}
	Ok(Json(answer))
}
