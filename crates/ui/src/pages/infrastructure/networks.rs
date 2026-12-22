//! Every network of every server in one table: who is on it and whether it can reach the
//! outside. Making, importing and deleting networks stays on a server's own Networks tab,
//! where the agent is; this page is where Infrastructure → Networks leads.

use axum::extract::State;
use axum::response::Response;
use maud::{Markup, html};

use super::{Tab, crumbs, tabs};
use crate::components::{Size, Tone, Variant, badge, empty_state, link_button, table};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::pages::servers::detail_url;
use podkit_core::networks::service::{self as network_service, NetworkView};
use podkit_core::servers::Server;
use podkit_core::servers::service as server_service;
use podkit_core::state::AppState;

/// The kind, with whether the network can reach outside when it cannot.
fn kind_tag(view: &NetworkView) -> Markup {
	let n = &view.network;
	let (tone, kind) = if n.is_environment() {
		(Tone::Progress, "Environment")
	} else if n.imported {
		(Tone::Neutral, "Imported")
	} else {
		(Tone::Neutral, "User")
	};
	if n.internal {
		badge(Tone::Warning, &format!("{kind} · No outbound"))
	} else {
		badge(tone, kind)
	}
}

/// Every network of every server in one table; a server with none is named under it.
fn table_of(ctx: &TeamCtx, per_server: &[(Server, Vec<NetworkView>)]) -> Markup {
	let mut rows = Vec::new();
	for (server, views) in per_server {
		let base = format!("{}/networks", detail_url(ctx.team.id, server.id));
		for (i, v) in views.iter().enumerate() {
			let names: Vec<&str> = v.members.iter().map(|m| m.name.as_str()).collect();
			rows.push(vec![
				html! {
					span class="ui-mono" id=[(i == 0).then(|| format!("server-{}", server.id))] { (v.network.name) }
				},
				kind_tag(v),
				html! {
					@if names.is_empty() { span class="text-muted-foreground" { "Nobody yet" } }
					@else { (names.join(", ")) }
				},
				html! { a class="underline-offset-4 hover:underline" href=(detail_url(ctx.team.id, server.id)) { (server.name) } },
				link_button(
					Variant::Ghost,
					Size::Sm,
					&base,
					&html! { "Manage" span class="ui-visually-hidden" { " networks of " (server.name) } },
				),
			]);
		}
	}
	let empty = per_server.iter().filter(|(_, views)| views.is_empty());
	html! {
		section class="ui-card" aria-labelledby="networks-title" {
			div class="ui-card-h" { h2 id="networks-title" class="ui-card-title" { "Networks" } }
			div class="ui-card-b" {
				@if !rows.is_empty() {
					(table("team-networks", "Networks of every server", &["Network", "Kind", "Members", "Server", ""], &rows))
				}
				@for (server, _) in empty {
					p id={ "server-" (server.id) } class="ui-infra-note" {
						"No networks on " (server.name) " yet. One appears with the first deploy of an environment. "
						a class="underline underline-offset-4" href={ (detail_url(ctx.team.id, server.id)) "/networks" } { "Manage" }
					}
				}
			}
		}
	}
}

pub(super) async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let list = server_service::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let mut per_server = Vec::with_capacity(list.len());
	for server in list {
		let views = network_service::list(&s, ctx.user.id, ctx.team.id, server.id)
			.await
			.map_err(|e| error::page(&ctx, &e))?;
		per_server.push((server, views));
	}
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Networks" }
					p class="ui-lede" { "Resources on a network reach each other by name. Each environment has its own; add shared ones where two need to talk." }
				}
			}
			(tabs(ctx.team.id, Tab::Networks))
			@if per_server.is_empty() {
				(empty_state("server", "No servers yet", Some("Networks belong to a server. Add a server first."), None))
			} @else {
				(table_of(&ctx, &per_server))
			}
		}
	};
	let mut trail: Vec<Crumb<'_>> = crumbs(&ctx);
	trail.push(("Networks", None));
	Ok(app_page(&ctx, "Networks", &trail, &body))
}
