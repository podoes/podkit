//! The project canvas: a live map of a project's resources, environments, networks and links,
//! where a person wires things together. An Operate surface (see `design/canvas/README.md`),
//! so there is no hero: a toolbar, the map, and a list of the same facts.
//!
//! The graph, its layout and every wiring rule live in `projects::graph`; this module only
//! draws them and turns a Datastar request into a call of that service. Nothing here touches
//! the database or decides who may do what.

mod popover;
#[cfg(test)]
mod tests;
mod view;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use self::popover::Mode;
use self::view::{Cx, can_wire, panel, seen_of};
use crate::components::{
	MENU_ITEM, Size, Variant, button_class, dropdown_menu, empty_state, icon, menu_label,
	menu_separator,
};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::pages::projects::picker;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::environments::Environment;
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::graph::{self, Edge, EdgeKind, Graph, NodeKey, layout::layout, wire};
use podkit_core::state::AppState;

/// The value of the environment choice that draws every environment at once.
const ALL: &str = "all";

pub fn router() -> Router<AppState> {
	const P: &str = "/teams/{team_id}/projects/{project_id}/canvas";
	Router::new()
		.route(P, get(page))
		.route(&format!("{P}/status"), get(status))
		.route(&format!("{P}/wire/preview"), get(wire_preview))
		.route(&format!("{P}/wire"), post(wire_apply))
		.route(&format!("{P}/unlink/preview"), get(unlink_preview))
		.route(&format!("{P}/unlink"), post(unlink_apply))
}

/// What the page and the canvas send back: the two ends, and for an unlink the link's kind and
/// label. `seen` is what the page last showed of each node.
#[derive(Debug, Default, Deserialize)]
struct Signals {
	#[serde(default, rename = "cvFrom")]
	from: String,
	#[serde(default, rename = "cvTo")]
	to: String,
	#[serde(default, rename = "cvKind")]
	kind: String,
	#[serde(default, rename = "cvLabel")]
	label: String,
	#[serde(default, rename = "cvPick")]
	pick: bool,
	#[serde(default)]
	seen: String,
	/// The environment in view, so a redraw shows what the page showed.
	#[serde(default, rename = "cvEnv")]
	env: String,
}

#[derive(Debug, Default, Deserialize)]
struct PageQuery {
	#[serde(default)]
	env: String,
}

/// Cuts the graph down to the environment `want` names: a slug, or [`ALL`]. Anything else is
/// the project's first environment, as on the list view. Also gives the choice it made.
fn scoped(graph: Graph, want: &str) -> (Graph, String) {
	let named = graph.environments.iter().find(|e| e.slug == want);
	if named.is_none() && want == ALL {
		return (graph, ALL.to_owned());
	}
	match named.or_else(|| graph.environments.first()) {
		Some(e) => {
			let (id, slug) = (e.id, e.slug.clone());
			(graph.only(id), slug)
		}
		None => (graph, String::new()),
	}
}

/// The environment beside the project's name, as on the list view: a menu that switches what
/// the canvas draws.
fn env_menu(
	ctx: &TeamCtx,
	project: ProjectId,
	environments: &[Environment],
	shown: &str,
) -> Markup {
	let url = format!("/teams/{}/projects/{project}/canvas", ctx.team.id);
	let name = environments
		.iter()
		.find(|e| e.slug == shown)
		.map_or("All environments", |e| e.name.as_str());
	let item = |slug: &str, label: &str| {
		let current = slug == shown;
		html! {
			a href={ (url) "?env=" (slug) } class=(MENU_ITEM) aria-current=[current.then_some("page")] {
				span class="ui-menu-grow" { (label) }
				@if current { (icon("check")) }
			}
		}
	};
	dropdown_menu(
		"canvas-env-menu",
		&button_class(Variant::Outline, Size::Md),
		&format!("Environment: {name}. Switch"),
		&html! {
			span { (name) }
			(icon("chevron-down"))
		},
		&html! {
			(menu_label("Environments"))
			@for e in environments { (item(&e.slug, &e.name)) }
			@if environments.len() > 1 {
				(menu_separator())
				(item(ALL, "All environments"))
			}
		},
	)
}

impl Signals {
	fn ends(&self) -> Result<(NodeKey, Option<NodeKey>), ServerError> {
		let from = NodeKey::parse(&self.from).ok_or(ServerError::NotFound)?;
		Ok((from, NodeKey::parse(&self.to)))
	}

	/// The link an unlink names, as the graph will know it.
	fn edge(&self) -> Result<Edge, ServerError> {
		let (from, to) = self.ends()?;
		Ok(Edge {
			from,
			to: to.ok_or(ServerError::NotFound)?,
			kind: EdgeKind::from_slug(&self.kind).ok_or(ServerError::NotFound)?,
			label: self.label.clone(),
			network: None,
		})
	}
}

fn crumbs(graph: &Graph) -> Vec<Crumb<'_>> {
	vec![
		("Projects", None),
		(graph.project.name.as_str(), None),
		("Canvas", None),
	]
}

fn resources_url(team: TeamId, project: ProjectId, graph: &Graph) -> String {
	let slug = graph.environments.first().map_or("", |e| e.slug.as_str());
	format!("/teams/{team}/projects/{project}/{slug}")
}

fn body(ctx: &TeamCtx, full: Graph, want: &str) -> Markup {
	let environments = full.environments.clone();
	let (graph, shown) = scoped(full, want);
	let graph = &graph;
	let lay = layout(graph);
	let c = Cx {
		team: ctx.team.id,
		graph,
		layout: &lay,
		can_wire: can_wire(ctx),
	};
	let signals = json!({
		"cvFrom": "", "cvTo": "", "cvKind": "", "cvLabel": "", "cvPick": false,
		"cvEnv": shown, "seen": seen_of(graph), "_error": "", "_busy": false,
	});
	let back = resources_url(ctx.team.id, graph.project.id, graph);
	html! {
		div class="ui-wide ui-cv-page" data-signals=(signals.to_string()) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					div class="ui-res-titlebar" {
						h1 { (graph.project.name) }
						(env_menu(ctx, graph.project.id, &environments, &shown))
					}
				}
				div class="ui-page-actions" {
					nav class="ui-range" aria-label="View" {
						a class="ui-range-link" href=(back) { (icon("file-text")) "List" }
						a class="ui-range-link" href=(c.url("")) aria-current="true" { (icon("network")) "Canvas" }
					}
					// The empty state has its own create button: one main action per view.
					@if !graph.nodes.is_empty() && picker::can_create_any(ctx) {
						(picker::open_button(&format!("{back}/create")))
					}
				}
			}
			@if graph.nodes.is_empty() {
				(empty_state(
					"network",
					"Nothing to connect yet",
					Some("Resources in this environment show up here as a map. Drag from one to another to wire them together and inject the connection variables."),
					Some(&html! {
						a class=(button_class(Variant::Default, Size::Md)) href={ (back) "/create" } { (icon("plus")) span { "Create resource" } }
					}),
				))
			} @else {
				(panel(&c))
				script defer src=(crate::assets::CANVAS_JS_HREF.as_str()) {}
			}
		}
	}
}

async fn load(s: &AppState, ctx: &TeamCtx, project: ProjectId) -> Result<Graph, ServerError> {
	graph::build(s, ctx.user.id, ctx.team.id, project).await
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<PageQuery>,
) -> Result<Markup, Response> {
	let graph = load(&s, &ctx, project)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let title = format!("{} canvas", graph.project.name);
	let markup = body(&ctx, graph.clone(), &q.env);
	Ok(app_page(&ctx, &title, &crumbs_for(&ctx, &graph), &markup))
}

fn crumbs_for<'a>(ctx: &TeamCtx, graph: &'a Graph) -> Vec<Crumb<'a>> {
	let mut crumbs = crumbs(graph);
	crumbs[0].1 = Some(format!("/teams/{}/projects", ctx.team.id));
	crumbs[1].1 = Some(resources_url(ctx.team.id, graph.project.id, graph));
	crumbs
}

/// The live status: the nodes whose status moved since the page last drew them, the
/// environment summaries, and whether to keep polling.
async fn status(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Option<Signals>>,
) -> Response {
	let sig = sig.unwrap_or_default();
	let graph = match load(&s, &ctx, project).await {
		Ok(g) => scoped(g, &sig.env).0,
		// A real 404: a poll that lost its project stops.
		Err(e) => return error::page(&ctx, &e),
	};
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(&ctx),
	};
	let moved = view::changed(&graph, &sig.seen);
	let mut out = sse::patch(&view::poll(&c));
	for key in &moved {
		if let Some(n) = graph.node(*key) {
			out = out.and(sse::patch(&view::node(&c, n, true)));
			out = out.and(sse::patch(&view::inspector_status(n, true)));
		}
	}
	if !moved.is_empty() {
		for summary in view::summaries(&graph) {
			out = out.and(sse::patch(&summary));
		}
	}
	out.and(sse::signals(&json!({ "seen": seen_of(&graph) })))
		.into_response()
}

/// A refusal reads as a toast; a missing page or resource is a real 404, like the page.
fn failure(ctx: &TeamCtx, e: &ServerError) -> Response {
	match e {
		ServerError::ProjectNotFound | ServerError::NotFound => error::page(ctx, e),
		_ => sse::toast_error(&error::message(e)).into_response(),
	}
}

const SHOW: &str =
	"(p => p.matches(':popover-open') || p.showPopover())(document.getElementById('cv-pop'))";

/// The confirm popover for a wire: the exact changes, or the reason there are none. With
/// `cvPick` (the list view) it carries a select of the valid targets.
async fn wire_preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let (from, to) = match sig.ends() {
		Ok(ends) => ends,
		Err(e) => return failure(&ctx, &e),
	};
	let graph = match load(&s, &ctx, project).await {
		Ok(g) => g,
		Err(e) => return failure(&ctx, &e),
	};
	let Some(source) = graph.node(from) else {
		return failure(&ctx, &ServerError::NotFound);
	};
	// The list view starts on the first valid target.
	let to = to.filter(|t| graph.node(*t).is_some()).or_else(|| {
		sig.pick
			.then(|| graph::rules::targets(&graph, source).first().copied())
			.flatten()
	});
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(&ctx),
	};
	let plan = match to {
		Some(to) => match wire::preview(&s, ctx.user.id, ctx.team.id, project, from, to).await {
			Ok((_, plan)) => Some(plan),
			Err(e) if !sig.pick => return failure(&ctx, &e),
			Err(_) => None,
		},
		None if sig.pick => None,
		None => return failure(&ctx, &ServerError::NotFound),
	};
	sse::patch(&popover::popover(
		&c,
		&Mode::Wire,
		from,
		to,
		plan.as_ref(),
		sig.pick,
	))
	.and(sse::script(SHOW))
	.into_response()
}

/// Applies the wire: re-validates on the server, runs the plan, and patches the world.
async fn wire_apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let (from, Some(to)) = (match sig.ends() {
		Ok(ends) => ends,
		Err(e) => return error::action(&e),
	}) else {
		return error::action(&ServerError::NotFound);
	};
	match wire::wire(&s, ctx.user.id, ctx.team.id, project, from, to).await {
		Ok(done) => done_response(&s, &ctx, project, &sig.env, &done, false).await,
		Err(e) => error::action(&e),
	}
}

async fn unlink_preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let edge = match sig.edge() {
		Ok(e) => e,
		Err(e) => return failure(&ctx, &e),
	};
	let (graph, plan) = match wire::unpreview(&s, ctx.user.id, ctx.team.id, project, &edge).await {
		Ok(r) => r,
		Err(e) => return failure(&ctx, &e),
	};
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(&ctx),
	};
	sse::patch(&popover::popover(
		&c,
		&Mode::Unlink,
		edge.from,
		Some(edge.to),
		Some(&plan),
		false,
	))
	.and(sse::script(SHOW))
	.into_response()
}

async fn unlink_apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let edge = match sig.edge() {
		Ok(e) => e,
		Err(e) => return error::action(&e),
	};
	match wire::unwire(&s, ctx.user.id, ctx.team.id, project, &edge).await {
		Ok(done) => done_response(&s, &ctx, project, &sig.env, &done, true).await,
		Err(e) => error::action(&e),
	}
}

/// After a change: close the popover, redraw the world and the list, say what happened, and
/// start polling when something is deploying.
async fn done_response(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	env: &str,
	done: &wire::Applied,
	unlink: bool,
) -> Response {
	let graph = match load(s, ctx, project).await {
		Ok(g) => scoped(g, env).0,
		Err(e) => return error::action(&e),
	};
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(ctx),
	};
	let (from, to) = done.ends;
	let name = |k: NodeKey| graph.node(k).map_or("resource", |n| n.name.as_str());
	let mut message = if unlink {
		format!("{} unlinked from {}.", name(from), name(to))
	} else {
		format!("{} linked to {}.", name(from), name(to))
	};
	if !done.redeployed.is_empty() {
		message.push_str(" Redeploying.");
	}
	sse::script("document.getElementById('cv-pop')?.hidePopover()")
		.and(sse::patch(&view::world(&c, &[])))
		.and(sse::patch(&view::list(&c, &[])))
		.and(sse::patch(&view::inspector(&c)))
		.and(sse::patch(&view::poll(&c)))
		.and(sse::signals(
			&json!({ "seen": seen_of(&graph), "_error": "" }),
		))
		.and(sse::script(&format!(
			"document.getElementById('cv-live').textContent = {}",
			js_string(&message)
		)))
		.and(sse::toast(&message))
		.into_response()
}
