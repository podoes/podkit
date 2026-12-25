//! The reverse proxy a server runs, a section of the server's page: Traefik, podgate
//! (experimental), or the instance default (`INGRESS_PROXY`).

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

use super::detail_url;
use crate::components::signal_error;
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::servers::service::{self, ProxySwitch};
use podkit_core::servers::{ProxySwitchState, Server};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/servers/{server_id}/proxy", post(update))
}

/// The section for the server's page. Without `update server` it shows the choice and cannot
/// change it; a forged post is refused by the service anyway. `switching` is a switch that has
/// not ended: the proxy is being replaced, or podkit will finish the switch at its next status
/// check, unless it has given up after failing a few times in a row.
pub fn section(
	ctx: &TeamCtx,
	server: &Server,
	default: proto::Proxy,
	switching: Option<&ProxySwitchState>,
) -> Markup {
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
	let instance = format!("Instance default ({})", default.label());
	let podgate = format!("{} (experimental)", proto::Proxy::Podgate.label());
	let proxy_label = proto::Proxy::Traefik.label();
	html! {
		section class="ui-stack" aria-labelledby="proxy-title" data-signals=(signals) {
			h2 id="proxy-title" class="ui-sec-h" { "Reverse proxy" }
			p class="ui-lede" {
				"Routes web traffic to the applications on this server by hostname. Saving switches a running server "
				"at once: the old proxy is removed and the new one takes the ports, so routed apps and a dashboard served by this proxy "
				"are unreachable until the new one is up. "
				"With an agent from 0.1.7 on the switch runs to its end even if this page loses its connection: reload it once the proxy is back. An older agent stops it with the connection, and podkit finishes it at its next status check. "
				"After switching to podgate, redeploy every application on the server: until then it is not routed. Switching back to Traefik needs no redeploy, except for applications that use raw Traefik labels, which podgate does not read."
			}
			@if let Some(state) = switching {
				p class="text-sm font-medium" role="status" {
					"Switching to " (server.proxy_choice().unwrap_or(default).label()) ": the proxy is being replaced. "
					@if state.gave_up() {
						"podkit stopped trying after " (state.failures) " failed attempts. Save the choice again to try again."
					} @else {
						"If this does not clear within a minute or two, the agent could not finish; podkit tries again every 30 seconds."
					}
				}
				@if let Some(error) = &state.error {
					p class="text-sm text-destructive" role="alert" {
						"The last attempt failed"
						@if let Some(at) = state.failed_at { " (" (at.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()) ")" }
						": " (error)
					}
				}
			}
			form class="flex max-w-md flex-col gap-4" method="post" "data-on:submit"=(post) {
				fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
					legend class="ui-visually-hidden" { "Reverse proxy" }
					(SelectField::new(Label("Proxy"), "ingress_proxy")
						.option("", &instance)
						.option("traefik", proxy_label)
						.option("podgate", &podgate)
						.flag("data-bind:ingress_proxy"))
				}
				(signal_error("_proxy_error"))
				@if can_update {
					div {
						(Button::new("Save")
							.submit()
							.flag("data-indicator:_proxy_busy")
							.attr("data-attr:disabled", "$_proxy_busy"))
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
		Ok(outcome) => {
			let reason = match outcome {
				ProxySwitch::Switching => podkit_core::servers::proxy_switch(&s.db, id)
					.await
					.ok()
					.flatten()
					.and_then(|state| state.error)
					.map(|e| format!("The switch has not finished: {e}"))
					.unwrap_or_default(),
				_ => String::new(),
			};
			sse::signals(&json!({ "_proxy_error": reason }))
				.and(sse::toast(match outcome {
				ProxySwitch::Switched => "Reverse proxy switched.",
				ProxySwitch::Switching => {
					"Saved. The switch has not finished; podkit tries again every 30 seconds, and the reason is on this page."
				}
				ProxySwitch::NextDeploy => "Saved. The server picks it up at its next deploy.",
			}))
			.into_response()
		}
		Err(ServerError::ServerNotFound) => error::page(&ctx, &ServerError::ServerNotFound),
		Err(e) => refuse(&error::message(&e)),
	}
}

fn refuse(message: &str) -> Response {
	sse::signals(&json!({ "_proxy_error": message })).into_response()
}
