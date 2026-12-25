//! The Cloudflare Tunnel of a server, a section of the server's page: turn it on with one of the
//! team's Cloudflare accounts, or off. Domains are then served through it from the application's
//! Domains tab.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::field::SelectField;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{detail_url, settings_url};
use crate::components::signal_error;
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
	let options: Vec<(String, &str)> = accounts
		.iter()
		.map(|a| (a.id.0.to_string(), a.name.as_str()))
		.collect();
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
						(Button::new("Turn off")
							.attr("data-on:click", &off)
							.flag("data-indicator:_tunnel_busy")
							.attr("data-attr:disabled", "$_tunnel_busy"))
					}
				}
			} @else if accounts.is_empty() {
				p class="text-sm text-muted-foreground" {
					"Add a "
					a class="underline" href=(crate::pages::cloudflare::url(ctx.team.id)) { "Cloudflare account" }
					" first."
				}
			} @else if can_update {
				form class="flex max-w-md flex-col gap-4" method="post" "data-on:submit"=(on) {
					(options
						.iter()
						.fold(
							SelectField::new(Label("Cloudflare account"), "tunnel_account"),
							|select, (value, name)| select.option(value, name),
						)
						.flag("data-bind:tunnel_account"))
					div {
						(Button::new("Turn on")
							.submit()
							.flag("data-indicator:_tunnel_busy")
							.attr("data-attr:disabled", "$_tunnel_busy"))
					}
				}
			} @else {
				p class="text-sm text-muted-foreground" { "Only people who can update servers may change this." }
			}
			(signal_error("_tunnel_error"))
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
