//! The reverse proxy a server runs, a section of the server's page: Traefik, podgate
//! (experimental), or the instance default (`INGRESS_PROXY`).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::detail_url;
use crate::components::{BUTTON, LABEL, SELECT};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::servers::{Server, service};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/servers/{server_id}/proxy", post(update))
}

/// The section for the server's page. Without `update server` it shows the choice and cannot
/// change it; a forged post is refused by the service anyway.
pub fn section(ctx: &TeamCtx, server: &Server, default: proto::Proxy) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/proxy", detail_url(ctx.team.id, server.id)))
	);
	let signals = json!({
		"ingress_proxy": server.proxy_choice().map_or("", proto::Proxy::as_str),
		"_proxy_error": "",
		"_proxy_busy": false,
	});
	html! {
		section class="ui-stack" aria-labelledby="proxy-title" data-signals=(signals) {
			h2 id="proxy-title" class="ui-sec-h" { "Reverse proxy" }
			p class="ui-lede" {
				"Routes web traffic to the applications on this server by hostname. Saving switches a running server "
				"at once: the old proxy is removed and the new one takes the ports, so routed apps may be briefly unreachable. "
				"After switching to podgate, redeploy every application on the server: until then it is not routed. Switching back to Traefik needs no redeploy, except for applications that use raw Traefik labels, which podgate does not read."
			}
			form class="flex max-w-md flex-col gap-4" "data-on:submit"=(post) {
				fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
					legend class="ui-visually-hidden" { "Reverse proxy" }
					label class=(LABEL) {
						"Proxy"
						select class=(SELECT) "data-bind:ingress_proxy" {
							button { selectedcontent {} }
							option value="" { "Instance default (" (default.label()) ")" }
							option value="traefik" { (proto::Proxy::Traefik.label()) }
							option value="podgate" { (proto::Proxy::Podgate.label()) " (experimental)" }
						}
					}
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_proxy_error" "data-text"="$_proxy_error" style="display: none" {}
				@if can_update {
					div {
						button type="submit" class=(BUTTON) "data-indicator:_proxy_busy" "data-attr:disabled"="$_proxy_busy" { "Save" }
					}
				} @else {
					p class="text-sm text-muted-foreground" { "Only people who can update servers may change this." }
				}
			}
		}
	}
}

#[derive(Deserialize)]
struct Signals {
	ingress_proxy: String,
}

async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let proxy = match sig.ingress_proxy.as_str() {
		"" => None,
		other => match other.parse::<proto::Proxy>() {
			Ok(proxy) => Some(proxy),
			Err(message) => return refuse(&message),
		},
	};
	match service::set_ingress_proxy(&s, ctx.user.id, ctx.team.id, id, proxy).await {
		Ok(switched) => sse::signals(&json!({ "_proxy_error": "" }))
			.and(sse::toast(if switched {
				"Reverse proxy switched."
			} else {
				"Saved. The server picks it up at its next deploy."
			}))
			.into_response(),
		Err(ServerError::ServerNotFound) => error::page(&ctx, &ServerError::ServerNotFound),
		Err(e) => refuse(&error::message(&e)),
	}
}

fn refuse(message: &str) -> Response {
	sse::signals(&json!({ "_proxy_error": message })).into_response()
}
