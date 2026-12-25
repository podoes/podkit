//! The address the local server is reached at from outside, a section of its page. The generated
//! `<app>.<address>.sslip.io` names use it; until it is set they point at loopback, which only
//! works on the machine itself.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::field::Input;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::detail_url;
use crate::components::signal_error;
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::external_ipv4;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::servers::{Server, service};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/servers/{server_id}/address", post(update))
}

/// The section, for the local server only; a remote server's address is its hostname. Without
/// `update server` it shows the value and cannot change it.
pub fn section(ctx: &TeamCtx, server: &Server) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	let set = external_ipv4(&server.hostname).map(|ip| ip.to_string());
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/address", detail_url(ctx.team.id, server.id)))
	);
	let signals = json!({
		"public_address": set.clone().unwrap_or_default(),
		"_addr_error": "",
		"_addr_busy": false,
	});
	html! {
		section class="ui-stack" aria-labelledby="address-title" data-signals=(signals) {
			h2 id="address-title" class="ui-sec-h" { "Public address" }
			p class="ui-lede" {
				"The address this machine is reached at from outside. Applications get a name built from it, "
				"such as " span class="font-mono" { "app." (set.as_deref().unwrap_or("203.0.113.7").replace('.', "-")) ".sslip.io" } ". "
				@if set.is_none() {
					"Until it is set those names point at this machine itself (127.0.0.1), so they cannot be reached "
					"from anywhere else and no uptime check is made for them."
				}
			}
			form class="flex max-w-md flex-col gap-4" method="post" "data-on:submit"=(post) {
				fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
					legend class="ui-visually-hidden" { "Public address" }
					(Input::new(Label("IPv4 address"), "public_address")
						.autocomplete("off")
						.placeholder("203.0.113.7")
						.class("font-mono")
						.attr("autocapitalize", "none")
						.attr("spellcheck", "false")
						.flag("data-bind:public_address"))
				}
				(signal_error("_addr_error"))
				@if can_update {
					div {
						(Button::new("Save")
							.submit()
							.flag("data-indicator:_addr_busy")
							.attr("data-attr:disabled", "$_addr_busy"))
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
	public_address: String,
}

async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	match service::set_local_address(&s, ctx.user.id, ctx.team.id, id, &sig.public_address).await {
		Ok(_) => sse::signals(&json!({ "_addr_error": "" }))
			.and(sse::toast("Saved."))
			.into_response(),
		Err(podkit_core::error::ServerError::ServerNotFound) => {
			error::page(&ctx, &podkit_core::error::ServerError::ServerNotFound)
		}
		Err(e) => sse::signals(&json!({ "_addr_error": error::message(&e) })).into_response(),
	}
}
