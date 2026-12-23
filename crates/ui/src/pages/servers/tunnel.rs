//! The Cloudflare Tunnel of a server, a section of the server's page: turn it on with one of the
//! team's Cloudflare accounts, or off. Domains are then served through it from the application's
//! Domains tab.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{detail_url, settings_url};
use crate::components::{BUTTON_OUTLINE, LABEL, SELECT};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::cloudflare::Account;
use podkit_core::cloudflare::service::{self, TunnelView};
use podkit_core::error::ServerError;
use podkit_core::ids::{CloudflareAccountId, ServerId, TeamId};
use podkit_core::servers::Server;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/servers/{server_id}/tunnel", post(enable))
		.route(
			"/teams/{team_id}/servers/{server_id}/tunnel/off",
			post(disable),
		)
}

/// The section for the server's page. Without `update server` it shows the state and cannot
/// change it; a forged post is refused by the service anyway.
pub fn section(
	ctx: &TeamCtx,
	server: &Server,
	tunnel: Option<&TunnelView>,
	accounts: &[Account],
) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	let base = format!("{}/tunnel", detail_url(ctx.team.id, server.id));
	let on = format!("evt.preventDefault(); @post({})", js_string(&base));
	let off = format!("@post({})", js_string(&format!("{base}/off")));
	let signals = json!({
		"tunnel_account": accounts.first().map_or(String::new(), |a| a.id.0.to_string()),
		"_tunnel_error": "",
		"_tunnel_busy": false,
	});
	html! {
		section class="ui-stack" aria-labelledby="tunnel-title" data-signals=(signals) {
			h2 id="tunnel-title" class="ui-sec-h" { "Cloudflare Tunnel" }
			p class="ui-lede" {
				"Reaches this server's domains through a tunnel that cloudflared holds open to Cloudflare, so the server needs no open ports. Cloudflare serves the HTTPS. Needs Traefik on this server."
			}
			@if let Some(tunnel) = tunnel {
				p class="text-sm" {
					"On, with the account " strong { (tunnel.account.name) } ". Tunnel " span class="ui-mono" { (tunnel.tunnel_id) } "."
				}
				@if can_update {
					div {
						button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(off) "data-indicator:_tunnel_busy" "data-attr:disabled"="$_tunnel_busy" { "Turn off" }
					}
				}
			} @else if accounts.is_empty() {
				p class="text-sm text-muted-foreground" {
					"Add a "
					a class="underline" href=(crate::pages::cloudflare::url(ctx.team.id)) { "Cloudflare account" }
					" first."
				}
			} @else if can_update {
				form class="flex max-w-md flex-col gap-4" "data-on:submit"=(on) {
					label class=(LABEL) {
						"Cloudflare account"
						select class=(SELECT) "data-bind:tunnel_account" {
							button { selectedcontent {} }
							@for a in accounts { option value=(a.id.0) { (a.name) } }
						}
					}
					div {
						button type="submit" class=(BUTTON_OUTLINE) "data-indicator:_tunnel_busy" "data-attr:disabled"="$_tunnel_busy" { "Turn on" }
					}
				}
			} @else {
				p class="text-sm text-muted-foreground" { "Only people who can update servers may change this." }
			}
			p class="text-sm text-destructive" role="alert" "data-show"="$_tunnel_error" "data-text"="$_tunnel_error" style="display: none" {}
		}
	}
}

#[derive(Deserialize)]
struct Signals {
	tunnel_account: String,
}

async fn enable(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Ok(account) = sig.tunnel_account.parse::<i64>() else {
		return refuse("Pick a Cloudflare account.");
	};
	match service::enable(
		&s,
		ctx.user.id,
		ctx.team.id,
		id,
		CloudflareAccountId(account),
	)
	.await
	{
		Ok(_) => sse::redirect(&settings_url(ctx.team.id, id)).into_response(),
		Err(ServerError::ServerNotFound) => error::page(&ctx, &ServerError::ServerNotFound),
		Err(e) => refuse(&error::message(&e)),
	}
}

async fn disable(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::disable(&s, ctx.user.id, ctx.team.id, id, None).await {
		Ok(_) => sse::redirect(&settings_url(ctx.team.id, id)).into_response(),
		Err(ServerError::ServerNotFound) => error::page(&ctx, &ServerError::ServerNotFound),
		Err(e) => refuse(&error::message(&e)),
	}
}

fn refuse(message: &str) -> Response {
	sse::signals(&json!({ "_tunnel_error": message })).into_response()
}
