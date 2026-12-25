//! The MCP part of the Models & MCP page: the MCP servers this application reaches through the gateway, and the dialog
//! that links another.
//!
//! A link has a key of its own; the application gets `MCP_<NAME>_URL`, `MCP_<NAME>_KEY` and
//! `PODKIT_MCP_SERVERS` on its next deploy. Nothing here ever shows a key.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Switch;
use chadcn_components::field::SelectField;
use datastar::axum::ReadSignals;
use maud::Render;
use maud::{Markup, html};
use serde::Deserialize;

use super::{AppPath, app_url, bleed_card, moved_to};
use crate::components::{Tone, badge, dialog, empty_state, later_controls, soon_tag, table};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::mcp::{mcp_url, new_url};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::ApplicationView;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId};
use podkit_core::mcp_servers;
use podkit_core::mcp_servers::service::{self, AppLinks};
use podkit_core::state::AppState;

const DIALOG: Id<'static> = Id::new("mcp-link-dialog");

pub fn router() -> Router<AppState> {
	const A: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}/mcp";
	Router::new()
		.route(A, get(moved))
		.route(&format!("{A}/link"), post(link))
		.route(&format!("{A}/unlink"), post(unlink))
}

fn links_region(ctx: &TeamCtx, project: ProjectId, app: ApplicationId, links: &AppLinks) -> Markup {
	let base = format!("{}/mcp", app_url(ctx.team.id, project, app));
	let can_link = ctx.perms.can(Action::Update, Resource::Application);
	let unlink = |server: ApplicationId| {
		format!(
			"@post({})",
			js_string(&format!("{base}/unlink?server={server}"))
		)
	};
	let post_link = format!("@post({})", js_string(&format!("{base}/link")));
	let create = ctx
		.perms
		.can(Action::Create, Resource::Application)
		.then(|| new_url(ctx.team.id, project));
	let open = html! {
		@if can_link && !links.linkable.is_empty() {
			(Button::new("Link an MCP server").variant(Variant::Primary).opens(DIALOG))
		}
	};
	let rows: Vec<Vec<Markup>> = links
		.linked
		.iter()
		.map(|link| {
			let env = mcp_servers::env_name(&link.slug);
			vec![
				html! { a class="hover:underline" href=(mcp_url(ctx.team.id, link.project_id, link.mcp_application_id)) { (link.name) } },
				html! { code class="font-mono break-all" { (env) "_URL, " (env) "_KEY" } },
				badge(Tone::Neutral, link.transport.as_str()),
				html! {
					@if can_link {
						(Button::new("Unlink").size(Size::Small).attr("data-on:click", unlink(link.mcp_application_id)))
					}
				},
			]
		})
		.collect();
	html! {
		div id="mcp-links" {
			(bleed_card("MCP servers", html! {
				@if links.linked.is_empty() {
					(empty_state(
						"plug",
						"No MCP server is linked to this application.",
						Some("Link one that runs on the same server, or make one first. A template is the quickest way."),
						create.as_ref().map(|href| Button::link("New MCP server", href).render()).as_ref(),
					))
				} @else {
					div class="ui-card-table" { (table("mcp-table", "Linked MCP servers", &["Server", "Variables", "Transport", ""], &rows)) }
				}
			})
			.description("A linked server is reached through the gateway with a key of its own for this application. Changes apply on the next deploy.")
			.action(open))
			@if can_link && !links.linkable.is_empty() {
				(dialog(
					DIALOG.as_str(),
					"Link an MCP server",
					Some("The application gets the server's gateway URL and a key made for this link."),
					&html! {
						div class="flex flex-col gap-3" {
							(server_select(links))
							p class="text-sm text-muted-foreground" {
								"Only servers on this application's own server are listed: the gateway reaches no others."
							}
							(form_error())
						}
					},
					&html! {
						(Button::new("Cancel").closes(DIALOG))
						(Button::new("Link")
							.variant(Variant::Primary)
							.disabled(true)
							.attr("data-on:click", &post_link)
							.flag("data-indicator:_busy")
							.attr("data-attr:disabled", "$_busy || !$mcpServer"))
					},
				))
			}
		}
	}
}

fn server_select(links: &AppLinks) -> Markup {
	let options: Vec<(String, &str)> = links
		.linkable
		.iter()
		.map(|(id, name)| (id.0.to_string(), name.as_str()))
		.collect();
	options
		.iter()
		.fold(
			SelectField::new(Label("MCP server"), "mcpServer")
				.required()
				.option("", "Choose…")
				.attr("data-bind", "mcpServer")
				.flag("autofocus"),
			|select, (id, name)| select.option(id, name),
		)
		.render()
}

/// The other direction: clients calling this application's own tools. An application made as
/// an MCP server has a page for that already; turning any application into one is designed and
/// not built.
fn own_server(page: Option<&str>) -> Markup {
	if let Some(page) = page {
		return Card::new()
			.title("MCP server")
			.description(
				"This application is an MCP server. Its endpoint, tools and keys are on its own page.",
			)
			.action(
				Button::link("MCP server page", page)
					.size(Size::Small)
					.render(),
			)
			.render();
	}
	let body = later_controls(
		"mcp-own",
		&html! {
			(Switch::new(Label("Run an MCP server for this app"), "run_mcp_server")
				.help("Lets an AI client call this application's tools, with a token you hand out."))
		},
	);
	Card::new()
		.flush()
		.title("MCP server")
		.action(soon_tag())
		.body(body)
		.render()
}

async fn load_links(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Result<AppLinks, ServerError> {
	service::for_app(s, ctx.user.id, ctx.team.id, project, app).await
}

/// The MCP half of the page it shares with the models.
pub(super) async fn section(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
) -> Result<Markup, Response> {
	let links = load_links(s, ctx, app.project_id, app.id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let own = service::is_server(&s.db, app.id)
		.await
		.then(|| mcp_url(ctx.team.id, app.project_id, app.id));
	Ok(html! {
		div class="contents" data-signals="{mcpServer: '', _error: '', _busy: false}" {
			(links_region(ctx, app.project_id, app.id, &links))
		}
		(own_server(own.as_deref()))
	})
}

/// Where this page's address leads now.
async fn moved(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Redirect, Response> {
	moved_to(&s, &ctx, project, app, "models").await
}

#[derive(Deserialize)]
struct LinkSignals {
	#[serde(rename = "mcpServer")]
	server: String,
}

fn parse_server(s: &str) -> Result<ApplicationId, ServerError> {
	s.trim()
		.parse::<i64>()
		.map(ApplicationId)
		.map_err(|_| ServerError::Validation("Choose an MCP server.".to_owned()))
}

/// Re-renders the region after a change, and says what happened.
async fn region_response(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	toast: &str,
) -> Response {
	match load_links(s, ctx, project, app).await {
		Ok(links) => sse::patch(&links_region(ctx, project, app, &links))
			.and(sse::signals(
				&serde_json::json!({ "mcpServer": "", "_error": "" }),
			))
			.and(sse::toast(toast))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn link(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
	ReadSignals(sig): ReadSignals<LinkSignals>,
) -> Response {
	let result = async {
		let server = parse_server(&sig.server)?;
		service::link(&s, ctx.user.id, ctx.team.id, project, app, server).await
	}
	.await;
	match result {
		Ok(_) => {
			region_response(
				&s,
				&ctx,
				project,
				app,
				"Linked. Redeploy the application to give it the new variables.",
			)
			.await
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct ServerQuery {
	server: String,
}

async fn unlink(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
	Query(q): Query<ServerQuery>,
) -> Response {
	let result = async {
		let server = parse_server(&q.server)?;
		service::unlink(&s, ctx.user.id, ctx.team.id, project, app, server).await
	}
	.await;
	match result {
		Ok(()) => {
			region_response(
				&s,
				&ctx,
				project,
				app,
				"Unlinked. The running application keeps its variables until its next deploy.",
			)
			.await
		}
		Err(e) => error::action(&e),
	}
}
