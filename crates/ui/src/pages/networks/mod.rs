//! Networks in the web UI: a server's Networks tab (every network on it, who is on each,
//! create, import and delete, and the one-shot migration of running containers) and the
//! Networks panel that the application, database, model and stack pages embed
//! (see [`panel`]).
//!
//! Every action calls `networks::service`, which authorizes and scopes; nothing here
//! reads the database or decides who may do what.

pub mod panel;
pub mod policy;
#[cfg(test)]
mod tests;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Variant};
use chadcn_components::choice::Switch;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::Input;
use chadcn_components::icon as chad;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use super::servers::kit::{region_card, while_busy};
use super::servers::{ServerTab, header as server_header};
use crate::act;
use crate::components::{Confirm, Tone, badge, empty_state, glyph, table};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse;
use crate::{error, pages::servers as server_pages};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{NetworkId, ServerId, TeamId};
use podkit_core::networks::service::{self, NetworkView};
use podkit_core::networks::{Member, ResourceKind};
use podkit_core::servers::service as servers;
use podkit_core::state::AppState;

const NEW_DIALOG: Id<'static> = Id::new("new-network");
const IMPORT_DIALOG: Id<'static> = Id::new("import-network");
const MIGRATE_DIALOG: Id<'static> = Id::new("migrate-networks");
const SUGGESTIONS: &str = "importable-networks";

pub fn router() -> Router<AppState> {
	const S: &str = "/teams/{team_id}/servers/{server_id}/networks";
	Router::new()
		.route(S, get(page).post(create))
		.route(&format!("{S}/import"), post(import))
		.route(&format!("{S}/migrate"), post(migrate))
		.route(&format!("{S}/{{network_id}}/delete"), post(delete))
		.merge(panel::router())
}

fn networks_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}/networks")
}

/// Where a member's own page is.
fn member_url(team: TeamId, member: &Member) -> Option<String> {
	let (project, id) = (member.project_id, member.resource_id);
	let base = format!("/teams/{team}/projects/{project}");
	Some(match member.kind()? {
		ResourceKind::Application => format!("{base}/apps/{id}"),
		ResourceKind::Database => format!("{base}/databases/{id}"),
		ResourceKind::Model => format!("{base}/models/{id}"),
		ResourceKind::Stack => format!("{base}/stacks/{id}"),
	})
}

fn kind_tag(view: &NetworkView) -> Markup {
	let n = &view.network;
	let (tone, label) = if n.is_environment() {
		(Tone::Progress, "Environment")
	} else if n.imported {
		(Tone::Neutral, "Imported")
	} else {
		(Tone::Neutral, "User")
	};
	badge(tone, label)
}

fn egress_tag(internal: bool) -> Markup {
	if internal {
		badge(Tone::Warning, "No outbound")
	} else {
		badge(Tone::Neutral, "Outbound")
	}
}

fn members_cell(team: TeamId, view: &NetworkView) -> Markup {
	html! {
		@if view.members.is_empty() {
			span class="text-muted-foreground" { "Nobody yet" }
		} @else {
			ul class="flex flex-wrap gap-x-3 gap-y-1" aria-label={ "On " (view.network.name) } {
				@for m in &view.members {
					li {
						@if let Some(url) = member_url(team, m) {
							a class="hover:underline" href=(url) { (m.name) }
						} @else {
							(m.name)
						}
					}
				}
			}
		}
	}
}

fn delete_dialog_id(network: NetworkId) -> String {
	format!("delete-network-{network}")
}

fn delete_dialog(base: &str, view: &NetworkView) -> Markup {
	let n = &view.network;
	let id = delete_dialog_id(n.id);
	let title = format!("Delete {}?", n.name);
	let post = act::post(&format!("{base}/{}/delete", n.id));
	Confirm::new(&id, &title, "Delete network", post)
		.keep("Cancel")
		.quiet()
		.busy("_busy")
		.stacked()
		.body(html! {
			@if view.members.is_empty() {
				p {
					@if n.imported {
						"podkit forgets this network. The network itself stays on the server."
					} @else {
						"The network is removed from the server."
					}
				}
			} @else {
				p { "Detach the resources on it first: " (view.members.len()) " still " @if view.members.len() == 1 { "is" } @else { "are" } " on this network." }
			}
		})
		.error("_error")
		.render()
}

fn delete_button(view: &NetworkView) -> Markup {
	let id = delete_dialog_id(view.network.id);
	let label = format!("Delete {}", view.network.name);
	IconButton::new(Label(&label), chad::TRASH)
		.variant(Variant::Ghost)
		.opens(Id::new(&id))
		.render()
}

fn list(ctx: &TeamCtx, base: &str, views: &[NetworkView], can_update: bool) -> Markup {
	let team = ctx.team.id;
	let rows: Vec<Vec<Markup>> = views
		.iter()
		.map(|v| {
			let n = &v.network;
			vec![
				html! {
					span class="flex flex-col" {
						span class="font-medium" { (n.name) }
						code class="font-mono text-xs text-muted-foreground" { (n.podman_name) }
					}
				},
				kind_tag(v),
				egress_tag(n.internal),
				members_cell(team, v),
				html! { @if can_update && n.is_user() { (delete_button(v)) } },
			]
		})
		.collect();
	let body = if views.is_empty() {
		empty_state(
			"network",
			"No networks on this server yet.",
			Some(
				"A network appears here with the first deploy of an environment, or when you create one.",
			),
			None,
		)
	} else {
		table(
			"networks-table",
			"Networks on this server",
			&["Network", "Kind", "Outbound", "Used by", ""],
			&rows,
		)
	};
	html! {
		div id="network-list" {
			(region_card("Networks").body(body))
			@if can_update {
				@for v in views.iter().filter(|v| v.network.is_user()) { (delete_dialog(base, v)) }
			}
		}
	}
}

fn new_dialog(base: &str) -> Markup {
	let create = act::submit(base);
	Dialog::new(NEW_DIALOG, "New network")
		.description("Resources you attach to it reach each other by name, across environments.")
		.body(html! {
			form id="new-network-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(create) {
				(Input::new(Label("Name"), "net_name")
					.id("net-name")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:net_name"))
				(Switch::new(Label("No outbound access"), "net_internal")
					.id("net-internal")
					.help("Containers on it can reach each other and nothing outside the server.")
					.flag("data-bind:net_internal"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(NEW_DIALOG))
			(while_busy(Button::new("Create network")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "new-network-form")))
		})
		.render()
}

fn import_dialog(base: &str, suggestions: &[String]) -> Markup {
	let import = act::submit(&format!("{base}/import"));
	let mut name = Input::new(Label("Podman network name"), "import_name")
		.id("import-name")
		.required()
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("list", SUGGESTIONS)
		.flag("autofocus")
		.flag("data-bind:import_name");
	if suggestions.is_empty() {
		name = name.help("No unmanaged networks were found. Type a name to check one.");
	}
	Dialog::new(IMPORT_DIALOG, "Import a network")
		.description(
			"Use a Podman network that already exists on this server. podkit never removes it.",
		)
		.body(html! {
			form id="import-network-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(import) {
				(name)
				datalist id=(SUGGESTIONS) {
					@for name in suggestions { option value=(name) {} }
				}
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(IMPORT_DIALOG))
			(while_busy(Button::new("Import network")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "import-network-form")))
		})
		.render()
}

fn migrate_dialog(base: &str) -> Markup {
	let post = act::post(&format!("{base}/migrate"));
	Dialog::new(MIGRATE_DIALOG, "Migrate this server's networks?")
		.body(html! {
			div class="flex flex-col gap-3" {
				p { "Moves every running app, database and model from the shared " code { "podkit" } " network onto its environment's own network, without restarting it. Compose stacks move on their next deploy." }
				p class="text-sm text-muted-foreground" { "Do this once after upgrading. Anything left behind moves on its next deploy anyway." }
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(MIGRATE_DIALOG).flag("autofocus"))
			(while_busy(Button::new("Migrate networks")
				.variant(Variant::Primary)
				.attr("data-on:click", &post)))
		})
		.render()
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let found = servers::get(&s.db, ctx.user.id, ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let server = &found.server;
	let views = service::list(&s, ctx.user.id, ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	let suggestions: Vec<String> = if can_update {
		tokio::time::timeout(
			std::time::Duration::from_secs(3),
			service::scan(&s, ctx.user.id, ctx.team.id, id),
		)
		.await
		.ok()
		.and_then(Result::ok)
		.unwrap_or_default()
		.into_iter()
		.map(|n| n.name)
		.collect()
	} else {
		Vec::new()
	};
	let base = networks_url(ctx.team.id, id);
	let policy = podkit_core::access_rules::policy::build(&s.db, ctx.team.id, id, views.clone())
		.await
		.map_err(|e| error::page(&ctx, &podkit_core::error::ServerError::from(e)))?;

	let actions = html! {
		@if can_update {
			(Button::new("Migrate").icon(glyph("refresh-cw")).opens(MIGRATE_DIALOG))
			(Button::new("Import").icon(glyph("download")).opens(IMPORT_DIALOG))
			(Button::new("New network").variant(Variant::Primary).icon(chad::PLUS).opens(NEW_DIALOG))
		}
	};
	let mut crumbs = server_pages::crumbs(&ctx);
	crumbs.push((
		server.name.as_str(),
		Some(server_pages::detail_url(ctx.team.id, id)),
	));
	crumbs.push(("Networks", None));
	let signals = json!({
		"net_name": "", "net_internal": false, "import_name": "", "_busy": false, "_error": "",
	});
	let body = html! {
		div class="ui-page-body" data-signals=(signals.to_string()) {
			(server_header(ctx.team.id, server, ServerTab::Networks, &actions))
			div class="ui-stack" {
				p class="ui-lede" {
					"Every environment gets a private network, so production and staging cannot reach each other. Create a network to connect resources on purpose."
				}
				(policy::warnings(ctx.team.id, &policy.warnings))
				(list(&ctx, &base, &views, can_update))
			}
			(policy::section(ctx.team.id, &policy))
			@if can_update {
				(new_dialog(&base))
				(import_dialog(&base, &suggestions))
				(migrate_dialog(&base))
			}
		}
	};
	Ok(app_page(
		&ctx,
		&format!("{} · Networks", server.name),
		&crumbs,
		&body,
	))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct NewSignals {
	net_name: String,
	net_internal: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ImportSignals {
	import_name: String,
}

/// The list after a change, and the dialogs closed with their fields cleared.
async fn refreshed(s: &AppState, ctx: &TeamCtx, server: ServerId) -> Result<sse::Events, Response> {
	let base = networks_url(ctx.team.id, server);
	let views = service::list(s, ctx.user.id, ctx.team.id, server)
		.await
		.map_err(|e| error::action(&e))?;
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	Ok(sse::patch(&list(ctx, &base, &views, can_update))
		.and(sse::signals(&json!({
			"net_name": "", "net_internal": false, "import_name": "", "_error": "",
		})))
		.and(sse::script(
			"document.querySelectorAll('dialog[open]').forEach((d) => d.close())",
		)))
}

fn finish(done: Result<sse::Events, Response>) -> Response {
	match done {
		Ok(events) => events.into_response(),
		Err(response) => response,
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<NewSignals>,
) -> Response {
	match service::create(
		&s,
		ctx.user.id,
		ctx.team.id,
		server,
		&sig.net_name,
		sig.net_internal,
	)
	.await
	{
		Ok(_) => finish(refreshed(&s, &ctx, server).await),
		Err(e) => error::action(&e),
	}
}

async fn import(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<ImportSignals>,
) -> Response {
	match service::import(&s, ctx.user.id, ctx.team.id, server, &sig.import_name, None).await {
		Ok(_) => finish(refreshed(&s, &ctx, server).await),
		Err(e) => error::action(&e),
	}
}

async fn delete(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server, id)): Path<(TeamId, ServerId, NetworkId)>,
) -> Response {
	match service::delete(&s, ctx.user.id, ctx.team.id, id).await {
		Ok(()) => finish(refreshed(&s, &ctx, server).await),
		Err(e) => error::action(&e),
	}
}

async fn migrate(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
) -> Response {
	match podkit_core::networks::migrate::run(&s, ctx.user.id, ctx.team.id, server).await {
		Ok(report) => {
			let message = if report.redeploy.is_empty() {
				format!("Moved {} containers.", report.moved.len())
			} else {
				format!(
					"Moved {} containers; {} move on their next deploy.",
					report.moved.len(),
					report.redeploy.len()
				)
			};
			finish(
				refreshed(&s, &ctx, server)
					.await
					.map(|events| events.and(sse::toast(&message))),
			)
		}
		Err(e) => error::action(&e),
	}
}
