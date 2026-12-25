//! Every network of every server in one table: who is on it and whether it can reach the
//! outside. Making, importing and deleting networks stays on a server's own Networks tab,
//! where the agent is; this page is where Infrastructure → Networks leads.

use axum::extract::State;
use axum::response::Response;
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::icon;
use chadcn_components::menu::{Item, Menu};
use maud::{Markup, Render, html};

use super::{Tab, crumbs, tabs};
use crate::components::{Tone, badge, empty_state, later_notice, later_table, table};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::pages::servers::detail_url;
use crate::pages::servers::kit::region_card;
use podkit_core::auth::permission::{Action, Resource};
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
				Button::link("Manage", &base)
					.variant(Variant::Ghost)
					.size(Size::Small)
					.trailing(html! { span class="ui-visually-hidden" { " networks of " (server.name) } })
					.render(),
			]);
		}
	}
	let empty = per_server.iter().filter(|(_, views)| views.is_empty());
	let body = html! {
		@if !rows.is_empty() {
			(table("team-networks", "Networks of every server", &["Network", "Kind", "Members", "Server", ""], &rows))
		}
		@for (server, _) in empty {
			p id={ "server-" (server.id) } class="ui-infra-note" {
				"No networks on " (server.name) " yet. One appears with the first deploy of an environment. "
				a class="underline underline-offset-4" href={ (detail_url(ctx.team.id, server.id)) "/networks" } { "Manage" }
			}
		}
	};
	region_card("Networks").body(body).render()
}

/// A network is made on one server, so the page's button asks which when there are several.
fn new_network(ctx: &TeamCtx, per_server: &[(Server, Vec<NetworkView>)]) -> Markup {
	let url = |server: &Server| format!("{}/networks", detail_url(ctx.team.id, server.id));
	match per_server {
		[(only, _)] => Button::link("New network", &url(only))
			.variant(Variant::Primary)
			.icon(icon::PLUS)
			.render(),
		_ => {
			let choices: Vec<(String, String)> = per_server
				.iter()
				.map(|(server, _)| (format!("On {}", server.name), url(server)))
				.collect();
			choices
				.iter()
				.fold(
					Menu::new(Id::new("team-new-network"), Label("New network"))
						.class("cn-button-primary"),
					|menu, (text, href)| menu.item(Item::link(text, href)),
				)
				.render()
		}
	}
}

/// The private network between servers, designed and not built.
fn mesh() -> Markup {
	let body = html! {
		(later_notice("WireGuard between servers, so one network can span them.", None))
		(later_table("Server mesh", &["Server", "Mesh address", "Latency", "Tunnel"], "No mesh between servers yet."))
	};
	region_card("Server mesh").body(body).render()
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
				@if ctx.perms.can(Action::Update, Resource::Server) && !per_server.is_empty() {
					div class="ui-page-actions" { (new_network(&ctx, &per_server)) }
				}
			}
			(tabs(ctx.team.id, Tab::Networks))
			@if per_server.is_empty() {
				(empty_state("server", "No servers yet", Some("Networks belong to a server. Add a server first."), None))
			} @else {
				(table_of(&ctx, &per_server))
				(mesh())
			}
		}
	};
	let mut trail: Vec<Crumb<'_>> = crumbs(&ctx);
	trail.push(("Networks", None));
	Ok(app_page(&ctx, "Networks", &trail, &body))
}
