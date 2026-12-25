//! The Edge page: what the proxy does in front of an application (`access::proxy_section`) and
//! which server's proxy answers its custom domains (`docs/remote-routing.md`).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Label};
use chadcn_components::field::SelectField;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{AppPath, Tab, access, app_url, forbid_unless_allowed, load, page, saved_slot, titled};
use crate::components::{save_bar_in, save_bar_saved};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::edge::EdgeView;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, ServerId, TeamId};
use podkit_core::servers::{Server, ServerStatus};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/edge",
		get(edge_page).post(set),
	)
}

async fn edge_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Edge)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let edge = podkit_core::edge::get(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let rules = podkit_core::access_rules::service::get(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		project.id,
		app.id,
	)
	.await
	.map_err(|e| error::page(&ctx, &e))?;
	let servers = podkit_core::servers::service::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	let base = app_url(ctx.team.id, project.id, app.id);
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(json!({ "edge_server": signal(&edge), "_edge_error": "" }).to_string()) {
			(saved_slot(&ctx, &base, false))
			(access::proxy_section(&ctx, &base, &rules))
			(card_for(&base, &edge, &servers, &app.server_name, ctx.perms.can(Action::Update, Resource::Application)))
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Edge, &content).await)
}

/// The signal of the edge select: a server id, or empty for the application's own server.
fn signal(view: &EdgeView) -> String {
	view.edge_server_id
		.map_or_else(String::new, |id| id.0.to_string())
}

fn card_for(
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
	let own = format!("{own_name} (where it runs)");
	let options: Vec<(String, &str)> = candidates
		.iter()
		.map(|server| (server.id.0.to_string(), server.name.as_str()))
		.collect();
	let picker = options.iter().fold(
		SelectField::new(Label("Served from"), "edge_server")
			.option("", &own)
			.flag("data-bind:edge_server"),
		|select, (id, name)| select.option(id, name),
	);
	titled(
		"Edge server",
		Some("The server whose proxy answers the custom domains. Point their DNS at it."),
		html! {
			@if can_update {
				form class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
					(picker)
					p class="text-xs text-muted-foreground" {
						"Another server needs Traefik on both and a private address on " (own_name)
						": the edge sends requests to it over that address, to a port bound to nothing else. "
						"Saving redeploys the application."
					}
					(save_bar_in("edge", &["edge_server"]))
				}
			} @else {
				p class="text-sm" {
					"Custom domains are answered by "
					strong { (current.unwrap_or(own_name)) }
					"."
				}
			}
		},
	)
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
		Ok(_) => sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true))
			.and(sse::signals(&json!({ "_edge_error": "" })))
			.and(sse::toast(
				"Edge server saved. The application is redeploying.",
			))
			.and(save_bar_saved())
			.into_response(),
		Err(e) => sse::signals(&json!({ "_edge_error": error::message(&e) })).into_response(),
	}
}
