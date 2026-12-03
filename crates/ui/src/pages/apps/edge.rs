//! The edge of an application: which server's proxy answers its custom domains
//! (`docs/remote-routing.md`).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;

use super::{AppPath, app_url, saved_slot};
use crate::components::{
	LABEL, SELECT, Size, Variant, button_class, card, card_content, card_section,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::edge::EdgeView;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, ServerId, TeamId};
use podkit_core::servers::{Server, ServerStatus};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/edge",
		post(set),
	)
}

/// The signal of the edge select: a server id, or empty for the application's own server.
pub(super) fn signal(view: &EdgeView) -> String {
	view.edge_server_id
		.map_or_else(String::new, |id| id.0.to_string())
}

pub(super) fn card_for(
	base: &str,
	view: &EdgeView,
	servers: &[Server],
	own_name: &str,
	can_update: bool,
) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/edge"))
	);
	let candidates: Vec<&Server> = servers
		.iter()
		.filter(|s| s.id != view.server_id && s.status == ServerStatus::Active)
		.collect();
	let current = servers
		.iter()
		.find(|s| Some(s.id) == view.edge_server_id)
		.map(|s| s.name.as_str());
	card(&html! {
		(card_section(
			"Edge server",
			Some("The server whose proxy answers the custom domains. Point their DNS at it."),
			None,
		))
		(card_content(&html! {
			@if can_update {
				form class="flex flex-col gap-4" "data-on:submit"=(save) {
					label class=(LABEL) {
						"Served from"
						select class=(SELECT) "data-bind:edge_server" {
							option value="" { (own_name) " (where it runs)" }
							@for server in &candidates {
								option value=(server.id.0) { (server.name) }
							}
						}
					}
					p class="text-xs text-muted-foreground" {
						"Another server needs Traefik on both and a private address on " (own_name)
						": the edge sends requests to it over that address, to a port bound to nothing else. "
						"Saving redeploys the application."
					}
					(form_error())
					div class="flex justify-end" {
						button type="submit" class=(button_class(Variant::Default, Size::Md))
							"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Save edge" }
					}
				}
			} @else {
				p class="text-sm" {
					"Custom domains are answered by "
					strong { (current.unwrap_or(own_name)) }
					"."
				}
			}
		}))
	})
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EdgeSignals {
	edge_server: String,
}

async fn set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<EdgeSignals>,
) -> Response {
	let Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)> = path;
	let result = async {
		let edge = match sig.edge_server.trim() {
			"" => None,
			raw => Some(ServerId(raw.parse::<i64>().map_err(|_| {
				ServerError::Validation("Unknown server.".to_owned())
			})?)),
		};
		podkit_core::edge::set(&s, ctx.user.id, ctx.team.id, project, app, edge).await
	}
	.await;
	match result {
		Ok(_) => {
			sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true)).into_response()
		}
		Err(e) => error::action(&e),
	}
}
