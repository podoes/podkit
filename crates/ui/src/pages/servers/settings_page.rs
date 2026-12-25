//! A server's Settings tab: everything about it that is changed rather than watched, ending
//! with the actions that cannot be undone.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use chadcn::{Attributes, Id};
use chadcn_components::button::{Button, Variant};
use chadcn_components::icon as chad;
use maud::{Markup, html};

use super::ServerTab;
use super::detail::{DELETE_DIALOG, Frame, RESET_DIALOG, delete_dialog, reset_dialog};
use super::kit::while_busy;
use crate::components::glyph;
use crate::act;
use crate::error;
use crate::extract::TeamCtx;
use crate::pages::security;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::infrastructure::service as infrastructure_service;
use podkit_core::servers::health;
use podkit_core::servers::service;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/servers/{server_id}/settings", get(page))
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let frame = Frame::load(&s, &ctx, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let server = frame.server();
	let can_update = ctx.perms.can(Action::Update, Resource::Server) && !server.is_local;
	let can_delete = ctx.perms.can(Action::Delete, Resource::Server) && !server.is_local;
	let scan_settings = if security::can_see(&ctx) {
		podkit_core::scanning::service::settings(&s.db, ctx.user.id, ctx.team.id, id)
			.await
			.ok()
	} else {
		None
	};
	let history = health::history(&s.db, ctx.team.id, id, super::availability::HISTORY)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let switching = podkit_core::servers::proxy_switch(&s.db, id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let lent = podkit_core::placement::grants::list(&s.db, ctx.user.id, ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let tunnel = podkit_core::cloudflare::service::tunnel(&s, ctx.user.id, ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let accounts = podkit_core::cloudflare::service::list_accounts(&s, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	// Deleting names what is on the server, so the decision is made knowing it.
	let tenants = infrastructure_service::tenants(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let here: Vec<&str> = tenants
		.iter()
		.filter(|t| t.server_id == id)
		.map(|t| t.name.as_str())
		.collect();
	// Read again through the service so a server that vanished answers as not found.
	service::get(&s.db, ctx.user.id, ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;

	let bootstrap = act::post(&format!(
		"{}/bootstrap",
		super::detail_url(ctx.team.id, id)
	));
	let content = html! {
		div class="ui-srv-set" {
			(super::proxy::section(&ctx, server, s.config.ingress_proxy, switching.as_ref()))
			(super::tunnel::section(&ctx, server, tunnel.as_ref(), &accounts))
			(super::availability::section(&ctx, server, &frame.availability, &history))
			@if server.is_local {
				(super::address::section(&ctx, server))
			}
			(super::grants::section(&ctx, server, &lent))
			@if let Some(settings) = scan_settings {
				(security::settings_card(&ctx, id, settings))
			}
			@if can_update || can_delete {
				section class="ui-stack ui-srv-danger" aria-labelledby="danger-title" {
					h2 id="danger-title" class="ui-sec-h" { "Connection and removal" }
					@if can_update {
						p class="ui-lede" { "Re-running the bootstrap reinstalls the agent and refreshes its service unit over SSH. Reset the host key only if you changed the host." }
					}
					div class="ui-row-actions" {
						@if can_update {
							(while_busy(Button::new("Re-run bootstrap").icon(glyph("refresh-cw")).attr("data-on:click", &bootstrap)))
							(Button::new("Reset host key").opens(Id::new(RESET_DIALOG)))
						}
						@if can_delete {
							(Button::new("Delete server")
								.variant(Variant::Danger)
								.icon(chad::TRASH)
								.opens(Id::new(DELETE_DIALOG)))
						}
					}
				}
			}
		}
		@if can_update { (reset_dialog(&ctx, server)) }
		@if can_delete { (delete_dialog(&ctx, server, &here)) }
	};
	Ok(frame.render(&ctx, ServerTab::Settings, Some("Settings"), &content))
}
