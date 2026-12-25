//! The project canvas: a live map of a project's resources, environments, networks and links,
//! where a person wires things together. An Operate surface (see `design/canvas/README.md`),
//! so there is no hero: a toolbar, the map, and a list of the same facts.
//!
//! The graph, its layout and every wiring rule live in `projects::graph`; this module only
//! draws them and turns a Datastar request into a call of that service. Nothing here touches
//! the database or decides who may do what.

mod batch;
mod new_domain;
mod popover;
#[cfg(test)]
mod tests;
mod view;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::icon as icons;
use chadcn_components::menu::{Item, Menu};
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};

use self::popover::Mode;
use self::view::{Cx, can_move, can_wire, panel, seen_of};
use crate::components::{empty_state, glyph, icon};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::pages::new_volume;
use crate::pages::projects::picker;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::environments::Environment;
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::graph::rules::{
	self, Change, ExternalInput, Intent, MAX_CHANGES, MountInput, Typed, VarPick, parse_changes,
};
use podkit_core::projects::graph::{
	self, Edge, EdgeKind, Graph, NodeKey, layout::layout, positions, wire,
};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::state::AppState;
use podkit_core::volumes::VolumeKind;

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
		.route(&format!("{P}/stage"), post(stage))
		.route(&format!("{P}/apply"), post(apply))
		.route(&format!("{P}/positions"), put(place).delete(tidy))
		.route(&format!("{P}/domains"), post(new_domain::create))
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
	/// The staged list, as JSON text: the server keeps none of it.
	#[serde(default, rename = "cvStaged")]
	staged: String,
	/// The change being staged, as JSON text.
	#[serde(default, rename = "cvAdd")]
	add: String,
	/// The place of a removed line, or -1.
	#[serde(default = "no_line", rename = "cvFocus")]
	focus: i64,
	/// The node being placed, and where in its environment's frame.
	#[serde(default, rename = "cvNode")]
	node: String,
	#[serde(default, rename = "cvX")]
	x: i32,
	#[serde(default, rename = "cvY")]
	y: i32,
	/// The path and the read-only box of a mount being made.
	#[serde(default, rename = "cvPath")]
	path: String,
	#[serde(default, rename = "cvRo")]
	read_only: bool,
	/// Whether a wire to a database takes its pooled URL.
	#[serde(default, rename = "cvPooled")]
	pooled: bool,
	/// The prefix of an external resource's variables, and how many rows it has.
	#[serde(default, rename = "cvPrefix")]
	prefix: String,
	#[serde(default, rename = "cvVars")]
	vars: usize,
	/// The rows: `cvKey0`, `cvUse0`, `cvAs0` and so on.
	#[serde(flatten)]
	rows: serde_json::Map<String, Value>,
}

impl Signals {
	/// What was picked of an external resource, when one end is one.
	fn external(&self, from: NodeKey, to: NodeKey) -> Option<ExternalInput> {
		if self.vars == 0 || ![from, to].iter().any(|k| k.kind.provides_variables()) {
			return None;
		}
		let text = |key: String| {
			self.rows
				.get(&key)
				.and_then(Value::as_str)
				.unwrap_or_default()
				.to_owned()
		};
		Some(ExternalInput {
			prefix: self.prefix.clone(),
			// One more than the rules take is enough for them to refuse the list.
			vars: (0..self.vars.min(MAX_EXTERNAL_ROWS))
				.filter(|i| {
					self.rows.get(&format!("cvUse{i}")).and_then(Value::as_bool) == Some(true)
				})
				.map(|i| VarPick {
					key: text(format!("cvKey{i}")),
					name: text(format!("cvAs{i}")),
				})
				.collect(),
		})
	}

	/// What was typed about a mount, when one end is a volume.
	fn mount(&self, from: NodeKey, to: NodeKey) -> Option<MountInput> {
		[from, to]
			.iter()
			.any(|k| k.kind == ResourceKind::Volume)
			.then(|| MountInput {
				path: self.path.clone(),
				read_only: self.read_only,
			})
	}
}

const MAX_EXTERNAL_ROWS: usize = 51;

const fn no_line() -> i64 {
	-1
}

#[derive(Debug, Default, Deserialize)]
struct PreviewQuery {
	/// The mount fields are the person's: without it they are prefilled.
	#[serde(default)]
	edited: bool,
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
	let label = format!("Environment: {name}. Switch");
	let mut entries: Vec<(&str, &str)> = environments
		.iter()
		.map(|e| (e.slug.as_str(), e.name.as_str()))
		.collect();
	let every = environments.len() > 1;
	if every {
		entries.push((ALL, "All environments"));
	}
	let hrefs: Vec<String> = entries
		.iter()
		.map(|(slug, _)| format!("{url}?env={slug}"))
		.collect();
	// The button draws the label it is given; its accessible name says what it does.
	let mut menu = Menu::new(Id::new("canvas-env-menu"), Label(name))
		.attr("aria-label", label)
		.heading("Environments");
	for (i, ((slug, text), href)) in entries.iter().zip(&hrefs).enumerate() {
		if every && i == environments.len() {
			menu = menu.separator();
		}
		let mut item = Item::link(text, href);
		if *slug == shown {
			item = item.icon(icons::CHECK).attr("aria-current", "page");
		}
		menu = menu.item(item);
	}
	menu.render()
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
			read_only: false,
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

fn body(
	ctx: &TeamCtx,
	full: Graph,
	want: &str,
	volume_dialog: &Markup,
	add_domain: &Markup,
) -> Markup {
	let environments = full.environments.clone();
	let (graph, shown) = scoped(full, want);
	let graph = &graph;
	let lay = layout(graph);
	let c = Cx {
		team: ctx.team.id,
		graph,
		layout: &lay,
		can_wire: can_wire(ctx),
		can_move: can_move(ctx),
		batch: None,
	};
	let mut signals = json!({
		"cvFrom": "", "cvTo": "", "cvKind": "", "cvLabel": "", "cvPick": false,
		"cvEnv": shown, "cvStaged": "", "cvAdd": "", "cvFocus": -1,
		"cvNode": "", "cvX": 0, "cvY": 0, "cvPath": "", "cvRo": false, "cvPooled": false, "cvPrefix": "", "cvVars": 0,
		"seen": seen_of(graph), "_error": "", "_busy": false,
	});
	let new_volume = ctx.perms.can(Action::Create, Resource::Volume);
	let can_add_domain = !add_domain.0.is_empty();
	if can_add_domain
		&& let (Some(all), Value::Object(more)) = (signals.as_object_mut(), new_domain::signals())
	{
		all.extend(more);
	}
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
					@if new_volume {
						(Button::new("New volume")
							.icon(glyph("hard-drive"))
							.opens(Id::new(new_volume::ID)))
					}
					@if can_add_domain {
						(Button::new("Add domain")
							.icon(glyph("globe"))
							.opens(Id::new(crate::pages::apps::domains::ADD)))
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
						(Button::link("Create resource", &format!("{back}/create"))
							.variant(Variant::Primary)
							.icon(icons::PLUS))
					}),
				))
			} @else {
				(panel(&c))
				script defer src=(crate::assets::CANVAS_JS_HREF.as_str()) {}
			}
			(volume_dialog)
			(add_domain)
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
	let volume_dialog = if ctx.perms.can(Action::Create, Resource::Volume) {
		let (project, environments) = (graph.project.id, &graph.environments);
		let first = environments.first().map(|e| e.id);
		new_volume::markup(&s, &ctx, project, environments, first, true)
			.await
			.map_err(|e| error::page(&ctx, &e))?
	} else {
		html! {}
	};
	let add_domain = if ctx.perms.can(Action::Create, Resource::Domain) {
		let post = format!(
			"/teams/{}/projects/{}/canvas/domains",
			ctx.team.id, graph.project.id
		);
		new_domain::markup(&s, &ctx, &scoped(graph.clone(), &q.env).0, &post)
			.await
			.map_err(|e| error::page(&ctx, &e))?
	} else {
		html! {}
	};
	let markup = body(&ctx, graph.clone(), &q.env, &volume_dialog, &add_domain);
	Ok(app_page(&ctx, &title, &crumbs_for(&ctx, &graph), &markup))
}

fn crumbs_for<'a>(ctx: &TeamCtx, graph: &'a Graph) -> Vec<Crumb<'a>> {
	let mut crumbs = crumbs(graph);
	crumbs[0].1 = Some(format!("/teams/{}/projects", ctx.team.id));
	crumbs[1].1 = Some(resources_url(ctx.team.id, graph.project.id, graph));
	crumbs
}

/// The staged list a request carries; a list that cannot be read counts as none.
fn staged_of(sig: &Signals) -> Vec<Change> {
	parse_changes(&sig.staged).unwrap_or_default()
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
	let full = match load(&s, &ctx, project).await {
		Ok(g) => g,
		// A real 404: a poll that lost its project stops.
		Err(e) => return error::page(&ctx, &e),
	};
	let batch = rules::batch(&full, &staged_of(&sig));
	let graph = scoped(full, &sig.env).0;
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(&ctx),
		can_move: can_move(&ctx),
		batch: Some(&batch),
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

/// The map alone, as the places now stand, with the staged changes drawn over it.
async fn map(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	sig: &Signals,
) -> Result<sse::Events, ServerError> {
	let full = load(s, ctx, project).await?;
	let batch = rules::batch(&full, &staged_of(sig));
	let graph = scoped(full, &sig.env).0;
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(ctx),
		can_move: can_move(ctx),
		batch: Some(&batch),
	};
	Ok(sse::patch(&view::world(&c, &[])))
}

/// Saves where a node was put and answers with the map's final geometry. A refusal says why
/// and puts the node back.
async fn place(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Some(node) = NodeKey::parse(&sig.node) else {
		return failure(&ctx, &ServerError::NotFound);
	};
	let saved = positions::save(&s, ctx.user.id, ctx.team.id, project, node, sig.x, sig.y).await;
	let patch = match map(&s, &ctx, project, &sig).await {
		Ok(patch) => patch,
		Err(e) => return failure(&ctx, &e),
	};
	// Before the patch: the page stops holding its own place for the node, then takes ours.
	let settled = sse::script(&format!(
		"document.getElementById('cv')?.dispatchEvent(new CustomEvent('cv-moved', {{ detail: {{ node: '{node}', x: {}, y: {} }} }}))",
		sig.x, sig.y
	));
	let out = settled.and(patch);
	match saved {
		Ok(_) => out,
		Err(e) => out.and(sse::toast_error(&error::message(&e))),
	}
	.into_response()
}

/// Forgets the places of the environments in view.
async fn tidy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let full = match load(&s, &ctx, project).await {
		Ok(g) => g,
		Err(e) => return failure(&ctx, &e),
	};
	let (graph, shown) = scoped(full, &sig.env);
	let environment = (shown != ALL)
		.then(|| graph.environments.first().map(|e| e.id))
		.flatten();
	if let Err(e) = positions::tidy(&s, ctx.user.id, ctx.team.id, project, environment).await {
		return failure(&ctx, &e);
	}
	match map(&s, &ctx, project, &sig).await {
		Ok(patch) => patch
			.and(announce("Canvas tidied: back to the computed layout."))
			.into_response(),
		Err(e) => failure(&ctx, &e),
	}
}

/// A refusal reads as a toast; a missing page or resource is a real 404, like the page.
fn failure(ctx: &TeamCtx, e: &ServerError) -> Response {
	match e {
		ServerError::ProjectNotFound | ServerError::NotFound => error::page(ctx, e),
		_ => sse::toast_error(&error::message(e)).into_response(),
	}
}

fn stale(at: usize, e: &ServerError) -> ServerError {
	ServerError::Validation(format!(
		"Staged change {} no longer applies: {}. Remove it first.",
		at + 1,
		error::message(e)
	))
}

const SHOW: &str =
	"(p => p.matches(':popover-open') || p.showPopover())(document.getElementById('cv-pop'))";
const HIDE: &str = "document.getElementById('cv-pop')?.hidePopover()";

fn announce(message: &str) -> sse::Events {
	sse::script(&format!(
		"document.getElementById('cv-live').textContent = {}",
		js_string(message)
	))
}

/// Redraws everything a change to the project or to the staged list touches, and keeps the
/// browser's copy of the list in step.
fn redraw(
	ctx: &TeamCtx,
	staging: &wire::Staging,
	env: &str,
	report: Option<&batch::Report>,
) -> sse::Events {
	let graph = scoped(staging.graph.clone(), env).0;
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(ctx),
		can_move: can_move(ctx),
		batch: Some(&staging.batch),
	};
	let refused = staging
		.refused
		.as_ref()
		.map(|(at, e)| (*at, error::message(e)));
	let staged = if staging.batch.changes.is_empty() {
		String::new()
	} else {
		serde_json::to_string(&staging.batch.changes).unwrap_or_default()
	};
	let key = js_string(&batch::storage_key(graph.project.id));
	let keep = if staged.is_empty() {
		format!("sessionStorage.removeItem({key})")
	} else {
		format!("sessionStorage.setItem({key}, {})", js_string(&staged))
	};
	sse::patch(&view::world(&c, &[]))
		.and(sse::patch(&view::list(&c, &[])))
		.and(sse::patch(&view::inspector(&c)))
		.and(sse::patch(&view::poll(&c)))
		.and(sse::patch(&batch::bar(
			&c,
			refused.as_ref().map(|(at, why)| (*at, why.as_str())),
			report,
		)))
		.and(sse::signals(&json!({
			"seen": seen_of(&graph), "cvStaged": staged, "cvAdd": "", "cvFocus": -1, "_error": "",
		})))
		.and(sse::script(&keep))
}

/// The fields a wire from `from` to `to` asks for, prefilled unless the person has `typed`
/// them; `None` for a wire that asks nothing.
fn fields_of(
	before: &rules::Batch,
	from: NodeKey,
	to: NodeKey,
	typed: Option<&Signals>,
) -> Option<popover::Fields> {
	let graph = &before.graph;
	match rules::check(graph, graph.node(from)?, graph.node(to)?) {
		Ok(Intent::Mount {
			volume,
			path,
			read_only,
			..
		}) => {
			let (path, read_only) =
				typed.map_or((path, read_only), |t| (t.path.clone(), t.read_only));
			Some(popover::Fields::Mount(popover::MountForm {
				path,
				read_only,
				data: graph
					.node(volume)
					.and_then(|n| n.volume.as_ref())
					.is_some_and(|v| v.kind == VolumeKind::Data),
				error: None,
			}))
		}
		Ok(Intent::External { vars, .. }) => {
			let typed = typed.and_then(|t| Some((t, t.external(from, to)?)));
			let rows = vars
				.into_iter()
				.map(|(key, name)| match &typed {
					Some((_, input)) => {
						let pick = input.vars.iter().find(|p| p.key == key);
						popover::ExternalRow {
							picked: pick.is_some(),
							name: pick.map_or(name, |p| p.name.clone()),
							key,
						}
					}
					None => popover::ExternalRow {
						key,
						name,
						picked: true,
					},
				})
				.collect();
			Some(popover::Fields::External(popover::ExternalForm {
				prefix: typed.map(|(t, _)| t.prefix.clone()).unwrap_or_default(),
				rows,
				error: None,
			}))
		}
		Ok(Intent::Variable { provider, .. }) if graph.node(provider)?.pooled => {
			Some(popover::Fields::Pooled(typed.is_some_and(|t| t.pooled)))
		}
		_ => None,
	}
}

/// What the popover can confirm for a wire after the `staged` ones. `None` when there is
/// nothing to: a mount path to put right (the reason goes into `form`), or a picked source.
async fn offer_of(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	mut staged: Vec<Change>,
	(from, to): (NodeKey, NodeKey),
	form: Option<&mut popover::Fields>,
	pick: bool,
) -> Result<Option<popover::Offer>, ServerError> {
	let pooled = matches!(form.as_deref(), Some(popover::Fields::Pooled(true)));
	let (mount, vars) = match form.as_deref() {
		Some(popover::Fields::Mount(f)) => (
			Some(MountInput {
				path: f.path.clone(),
				read_only: f.read_only,
			}),
			None,
		),
		Some(popover::Fields::External(f)) => (None, Some(f.input())),
		Some(popover::Fields::Pooled(_)) | None => (None, None),
	};
	let change = Change::Wire {
		from,
		to,
		mount: mount.clone(),
		vars: vars.clone(),
		pooled,
	};
	staged.push(change.clone());
	let st = wire::stage(s, ctx.user.id, ctx.team.id, project, &staged).await?;
	if let Some((at, e)) = st.refused {
		let last = at + 1 == staged.len();
		return match (form, e) {
			// What is refused about a field is put right in the popover.
			(Some(form), e @ ServerError::Validation(_)) if last => {
				form.refuse(error::message(&e));
				Ok(None)
			}
			(_, e) if !pick => Err(if last { e } else { stale(at, &e) }),
			_ => Ok(None),
		};
	}
	let item = st.batch.items.last().ok_or(ServerError::NotFound)?;
	let now = staged.len() == 1
		|| wire::preview(
			s,
			ctx.user.id,
			ctx.team.id,
			project,
			from,
			to,
			Typed::of(mount.as_ref(), vars.as_ref(), pooled),
		)
		.await
		.is_ok_and(|(_, alone)| alone == item.plan);
	Ok(Some(popover::Offer {
		change,
		plan: item.plan.clone(),
		now,
	}))
}

/// The confirm popover for a wire: the exact changes, or the reason there are none. With
/// `cvPick` (the list view) it carries a select of the valid targets.
async fn wire_preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<PreviewQuery>,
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
	if graph.node(from).is_none() {
		return failure(&ctx, &ServerError::NotFound);
	}
	let staged = staged_of(&sig);
	let before = rules::batch(&graph, &staged);
	// The list view starts on the first valid target.
	let to = to.filter(|t| graph.node(*t).is_some()).or_else(|| {
		let source = before.graph.node(from)?;
		sig.pick
			.then(|| rules::targets(&before.graph, source).first().copied())
			.flatten()
	});
	let mut form = to.and_then(|to| fields_of(&before, from, to, q.edited.then_some(&sig)));
	let offer = match to {
		Some(to) => match offer_of(
			&s,
			&ctx,
			project,
			staged,
			(from, to),
			form.as_mut(),
			sig.pick,
		)
		.await
		{
			Ok(offer) => offer,
			Err(e) => return failure(&ctx, &e),
		},
		None if sig.pick => None,
		None => return failure(&ctx, &ServerError::NotFound),
	};
	let lay = layout(&graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &graph,
		layout: &lay,
		can_wire: can_wire(&ctx),
		can_move: can_move(&ctx),
		batch: Some(&before),
	};
	let patch = sse::patch(&popover::popover(
		&c,
		&Mode::Wire,
		from,
		to,
		offer.as_ref(),
		form.as_ref(),
		sig.pick,
	));
	// The fields take what the server prefilled; while the person types they are left alone.
	// The signals go first, so that the fields bind to them.
	let patch = match &form {
		Some(f) if !q.edited => sse::signals(&f.signals()).and(patch),
		_ => patch,
	};
	patch.and(sse::script(SHOW)).into_response()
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
	let (mount, vars) = (sig.mount(from, to), sig.external(from, to));
	match wire::wire(
		&s,
		ctx.user.id,
		ctx.team.id,
		project,
		from,
		to,
		Typed::of(mount.as_ref(), vars.as_ref(), sig.pooled),
	)
	.await
	{
		Ok(done) => done_response(&s, &ctx, project, &sig, &done, false).await,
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
	let mut staged = staged_of(&sig);
	let held = staged.len();
	let change = Change::Unwire {
		from: edge.from,
		to: edge.to,
		kind: edge.kind,
		label: edge.label.clone(),
	};
	staged.push(change.clone());
	let st = match wire::stage(&s, ctx.user.id, ctx.team.id, project, &staged).await {
		Ok(st) => st,
		Err(e) => return failure(&ctx, &e),
	};
	// The link was only staged: unlinking it takes it out of the batch.
	if st.batch.changes.len() < held {
		return redraw(&ctx, &st, &sig.env, None)
			.and(announce(&format!(
				"Removed from the batch. {}.",
				batch::count(st.batch.changes.len())
			)))
			.into_response();
	}
	if let Some((at, e)) = st.refused {
		let e = if at < held { stale(at, &e) } else { e };
		return failure(&ctx, &e);
	}
	let Some(item) = st.batch.items.last() else {
		return failure(&ctx, &ServerError::NotFound);
	};
	let now = held == 0
		|| wire::unpreview(&s, ctx.user.id, ctx.team.id, project, &edge)
			.await
			.is_ok_and(|(_, alone)| alone == item.plan);
	let offer = popover::Offer {
		change,
		plan: item.plan.clone(),
		now,
	};
	let before = rules::batch(&st.graph, &staged[..held]);
	let lay = layout(&st.graph);
	let c = Cx {
		team: ctx.team.id,
		graph: &st.graph,
		layout: &lay,
		can_wire: can_wire(&ctx),
		can_move: can_move(&ctx),
		batch: Some(&before),
	};
	sse::patch(&popover::popover(
		&c,
		&Mode::Unlink,
		edge.from,
		Some(edge.to),
		Some(&offer),
		None,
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
		Ok(done) => done_response(&s, &ctx, project, &sig, &done, true).await,
		Err(e) => error::action(&e),
	}
}

/// After a change: close the popover, redraw the world and the list, say what happened, and
/// start polling when something is deploying.
async fn done_response(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	sig: &Signals,
	done: &wire::Applied,
	unlink: bool,
) -> Response {
	let st = match wire::stage(s, ctx.user.id, ctx.team.id, project, &staged_of(sig)).await {
		Ok(st) => st,
		Err(e) => return error::action(&e),
	};
	let (from, to) = done.ends;
	let name = |k: NodeKey| st.graph.node(k).map_or("resource", |n| n.name.as_str());
	let mut message = if unlink {
		format!("{} unlinked from {}.", name(from), name(to))
	} else {
		format!("{} linked to {}.", name(from), name(to))
	};
	if !done.redeployed.is_empty() {
		message.push_str(" Redeploying.");
	}
	sse::script(HIDE)
		.and(redraw(ctx, &st, &sig.env, None))
		.and(announce(&message))
		.and(sse::toast(&message))
		.into_response()
}

/// A list that cannot be read is dropped, here and in the browser.
async fn drop_staged(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	env: &str,
	why: &str,
) -> Response {
	match wire::stage(s, ctx.user.id, ctx.team.id, project, &[]).await {
		Ok(st) => redraw(ctx, &st, env, None)
			.and(sse::toast_error(&format!("{why}. They were dropped.")))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

/// Works out the whole staged list, with `cvAdd` appended when a change is being staged. A
/// change that cannot join is refused and the list stays as it was. Nothing is applied.
async fn stage(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let mut list = match parse_changes(&sig.staged) {
		Ok(list) => list,
		Err(r) => return drop_staged(&s, &ctx, project, &sig.env, &r.0).await,
	};
	let held = list.len();
	let add = if sig.add.is_empty() {
		None
	} else {
		match serde_json::from_str::<Change>(&sig.add) {
			Ok(change) => Some(change),
			Err(_) => {
				return error::action(&ServerError::Validation(
					"That change could not be read".to_owned(),
				));
			}
		}
	};
	if let Some(change) = &add {
		if held >= MAX_CHANGES {
			return error::action(&ServerError::Validation(format!(
				"A batch holds at most {MAX_CHANGES} changes. Apply or discard these first."
			)));
		}
		list.push(change.clone());
	}
	let st = match wire::stage(&s, ctx.user.id, ctx.team.id, project, &list).await {
		Ok(st) => st,
		Err(e) => return error::action(&e),
	};
	let n = st.batch.changes.len();
	let mut message = format!("{}.", batch::count(n));
	if add.is_some() {
		if n < held {
			message = format!("Removed from the batch. {message}");
		} else if let Some((at, e)) = st.refused {
			return error::action(&if at < held { stale(at, &e) } else { e });
		} else if let Some(item) = st.batch.items.last() {
			let line = batch::line(&st.batch.graph, &item.change, Some(&item.plan));
			message = format!("Staged: {line}. {message}");
		}
	}
	let mut out = sse::script(HIDE)
		.and(redraw(&ctx, &st, &sig.env, None))
		.and(announce(&message));
	// What opened the popover may have been redrawn: focus goes back to where the wire began,
	// or to the bar when the map is not in view.
	if let Some(Change::Wire { from, .. } | Change::Unwire { from, .. }) = &add {
		out = out.and(sse::script(&format!(
			"(n => (n?.offsetParent ? n : document.getElementById('cv-batch-h'))?.focus({{ preventScroll: true }}))(document.querySelector('#n-{from} .ui-cv-open'))"
		)));
	}
	// A removed line takes the focus with it: give it to the next one.
	if sig.focus >= 0 {
		let at = usize::try_from(sig.focus)
			.unwrap_or(0)
			.min(n.saturating_sub(1));
		out = out.and(sse::script(&format!(
			"(document.querySelector('#cv-batch [data-i=\"{at}\"] button') || document.querySelector('#cv-view:not(:empty)'))?.focus()"
		)));
	}
	out.into_response()
}

/// Applies the staged list, then shows what is left of it.
async fn apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let list = match parse_changes(&sig.staged) {
		Ok(list) => list,
		Err(r) => return drop_staged(&s, &ctx, project, &sig.env, &r.0).await,
	};
	let done = match wire::apply_batch(&s, ctx.user.id, ctx.team.id, project, &list).await {
		Ok(done) => done,
		Err(e) => return error::action(&e),
	};
	if let Some((at, e)) = &done.staging.refused {
		let message = format!(
			"Nothing was applied. Change {} can't be applied: {}",
			at + 1,
			error::message(e)
		);
		return redraw(&ctx, &done.staging, &sig.env, None)
			.and(announce(&message))
			.and(sse::toast_error(&message))
			.into_response();
	}
	let graph = &done.staging.batch.graph;
	let lines: Vec<String> = done
		.staging
		.batch
		.items
		.iter()
		.map(|i| batch::line(graph, &i.change, Some(&i.plan)))
		.collect();
	let report = done.failed.as_ref().map(|e| batch::Report {
		applied: lines[..done.applied].to_vec(),
		failed: (lines[done.applied].clone(), error::message(e)),
		not_run: lines[done.applied + 1..].to_vec(),
	});
	let mut message = match &report {
		None => format!(
			"Applied {} {}.",
			done.applied,
			if done.applied == 1 {
				"change"
			} else {
				"changes"
			}
		),
		Some(r) => format!(
			"Applied {} of {}. {} failed: {}. {} not run.",
			done.applied,
			lines.len(),
			r.failed.0,
			r.failed.1,
			r.not_run.len()
		),
	};
	if !done.redeployed.is_empty() {
		message = format!("{message} Redeploying {}.", done.redeployed.join(", "));
	}
	let left = match wire::stage(&s, ctx.user.id, ctx.team.id, project, done.remaining()).await {
		Ok(st) => st,
		Err(e) => return error::action(&e),
	};
	let mut out = redraw(&ctx, &left, &sig.env, report.as_ref())
		.and(announce(&message))
		.and(if report.is_some() {
			sse::toast_error(&message)
		} else {
			sse::toast(&message)
		});
	for (name, e) in &done.redeploy_failed {
		out = out.and(sse::toast_error(&format!(
			"{name} did not redeploy: {}. Its changes are made; deploy it from its page.",
			error::message(e)
		)));
	}
	out.and(sse::script(if report.is_some() {
		"document.getElementById('cv-batch-h')?.focus()"
	} else {
		"document.getElementById('cv-view')?.focus()"
	}))
	.into_response()
}
