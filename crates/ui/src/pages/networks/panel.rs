//! The Networks panel of a resource page: the networks the resource is on (its environment's
//! first), the names it answers to there, who else is on them, and attaching or detaching one. The
//! application, database, model and stack pages put [`content`] in their own frame; the two
//! actions here are shared by all four.
//!
//! A change is saved at once and applies on the next deploy, so a saved change offers to
//! redeploy right away, like every other setting of a resource.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, SelectField};
use chadcn_components::icon as chad;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use crate::act;
use crate::components::{BannerKind, Tone, badge, banner, empty_state, table};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::servers::kit::while_busy;
use crate::sse;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{NetworkId, ProjectId, TeamId};
use podkit_core::networks::service::{self, ResourceNetworks};
use podkit_core::networks::{Network, ResourceKind};
use podkit_core::state::AppState;

const PANEL: &str = "resource-networks";

pub fn router() -> Router<AppState> {
	const R: &str = "/teams/{team_id}/projects/{project_id}/networks/{kind}/{resource_id}";
	Router::new()
		.route(&format!("{R}/attach"), post(attach))
		.route(&format!("{R}/detach/{{network_id}}"), post(detach))
}

/// What a person must be allowed to change a resource's networks.
fn can_change(ctx: &TeamCtx, kind: ResourceKind) -> bool {
	ctx.perms.can(Action::Update, kind.permission())
}

/// The action that deploys the resource again, and who may start it.
fn redeploy(ctx: &TeamCtx, project: ProjectId, kind: ResourceKind, id: i64) -> Option<String> {
	let base = format!("/teams/{}/projects/{project}", ctx.team.id);
	let (path, allowed) = match kind {
		ResourceKind::Application => (
			format!("{base}/apps/{id}/deploy"),
			ctx.perms.can(Action::Create, Resource::Deployment),
		),
		ResourceKind::Stack => (
			format!("{base}/stacks/{id}/deploy"),
			ctx.perms.can(Action::Update, Resource::Stack),
		),
		ResourceKind::Database => (
			format!("{base}/databases/{id}/restart"),
			ctx.perms.can(Action::Update, Resource::Database),
		),
		ResourceKind::Model => (
			format!("{base}/models/{id}/restart"),
			ctx.perms.can(Action::Update, Resource::Model),
		),
	};
	allowed.then_some(path)
}

fn kind_tag(network: &Network) -> Markup {
	if network.is_environment() {
		badge(Tone::Progress, "Environment")
	} else if network.imported {
		badge(Tone::Neutral, "Imported")
	} else {
		badge(Tone::Neutral, "User")
	}
}

fn saved_slot(redeploy: Option<&str>, saved: bool) -> Markup {
	let action = redeploy.map(|url| {
		Button::new("Redeploy now")
			.size(Size::Small)
			.attr("data-on:click", act::post(url))
			.render()
	});
	html! {
		div id="networks-saved" {
			@if saved {
				div role="status" {
					(banner(BannerKind::Success, None, "Saved. Changes apply on the next deploy.", action.as_ref()))
				}
			}
		}
	}
}

/// The attach dialog's id.
const ATTACH: &str = "network-attach";

/// The other resources on each joined network, in the order of `view.joined`; `None` when the
/// reader may not see a network's members (they need `read server`).
async fn others(s: &AppState, ctx: &TeamCtx, view: &ResourceNetworks) -> Option<Vec<String>> {
	let mut all = Vec::with_capacity(view.joined.len());
	for (network, _) in &view.joined {
		let found = service::get(s, ctx.user.id, ctx.team.id, network.id)
			.await
			.ok()?;
		let names: Vec<&str> = found
			.members
			.iter()
			.filter(|m| m.resource_kind != view.kind.as_str() || m.resource_id != view.resource.id)
			.map(|m| m.name.as_str())
			.collect();
		all.push(names.join(", "));
	}
	Some(all)
}

fn joined_table(
	base: &str,
	view: &ResourceNetworks,
	others: Option<&[String]>,
	can_change: bool,
) -> Markup {
	let kind = view.kind;
	let rows: Vec<Vec<Markup>> = view
		.joined
		.iter()
		.enumerate()
		.map(|(i, (network, aliases))| {
			let removable = can_change
				&& (network.is_user() || (kind == ResourceKind::Stack && network.is_environment()));
			let mut row = vec![
				html! {
					span class="flex min-w-0 flex-col gap-1" {
						span class="break-all" { (network.name) }
						code class="font-mono text-xs font-normal break-all text-muted-foreground" { (network.podman_name) }
					}
				},
				html! {
					span class="flex flex-wrap items-center gap-2" {
						(kind_tag(network))
						@if network.internal { (badge(Tone::Warning, "No outbound")) }
					}
				},
				html! {
					@if !aliases.is_empty() {
						span class="flex flex-wrap items-center gap-x-2 gap-y-1" {
							@for alias in aliases { code class="font-mono" { (alias) } }
						}
					} @else if network.is_environment() && kind != ResourceKind::Stack {
						span class="text-muted-foreground" { "Names are set at the next deploy." }
					} @else {
						span class="text-muted-foreground" { "\u{2014}" }
					}
				},
			];
			if let Some(others) = others {
				row.push(html! {
					span class="break-words" {
						(others.get(i).filter(|o| !o.is_empty()).map_or("no one else", String::as_str))
					}
				});
			}
			let detach = format!("Detach {}", network.name);
			row.push(html! {
				@if removable {
					(Button::new("Detach")
						.variant(Variant::Ghost)
						.size(Size::Small)
						.attr("aria-label", &detach)
						.attr("data-on:click", act::post(&format!("{base}/detach/{}", network.id)))
						.attr("data-attr:disabled", "$_busy"))
				}
			});
			row
		})
		.collect();
	let headers: &[&str] = if others.is_some() {
		&["Network", "Kind", "Answers to", "Others on it", ""]
	} else {
		&["Network", "Kind", "Answers to", ""]
	};
	table(
		"networks-table",
		"Networks this resource is on",
		headers,
		&rows,
	)
}

fn attach_dialog(base: &str, view: &ResourceNetworks) -> Markup {
	let submit = act::submit(&format!("{base}/attach"));
	let close =
		format!("if ($_close === '{ATTACH}') {{ el.closest('dialog').close(); $_close = '' }}");
	let options: Vec<(String, &str)> = view
		.available
		.iter()
		.map(|n| (n.id.to_string(), n.name.as_str()))
		.collect();
	let network = options
		.iter()
		.fold(
			SelectField::new(Label("Network"), "net_id")
				.id("attach-network")
				.required()
				.option("", "Choose a network"),
			|select, (value, name)| select.option(value, name),
		)
		.flag("autofocus")
		.flag("data-bind:net_id");
	let dialog = Id::new(ATTACH);
	Dialog::new(dialog, "Attach a network")
		.description(
			"The resource answers to these names on it. Leave them empty to use the resource's own name.",
		)
		.body(html! {
			form id="network-attach-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(submit) {
				span hidden "data-effect"=(close) {}
				(network)
				(Input::new(Label("Names on this network"), "net_aliases")
					.id("attach-aliases")
					.autocomplete("off")
					.placeholder("api, backend")
					.help("Comma separated; lowercase letters, digits, dots, hyphens and underscores.")
					.attr("spellcheck", "false")
					.flag("data-bind:net_aliases"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(dialog))
			(while_busy(Button::new("Attach network")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "network-attach-form")))
		})
		.render()
}

/// The panel: what the resource is on, and the way to attach more.
fn panel(
	ctx: &TeamCtx,
	project: ProjectId,
	view: &ResourceNetworks,
	others: Option<&[String]>,
	saved: bool,
) -> Markup {
	let kind = view.kind;
	let id = view.resource.id;
	let base = format!(
		"/teams/{}/projects/{project}/networks/{}/{id}",
		ctx.team.id,
		kind.as_str()
	);
	let can = can_change(ctx, kind);
	let attach = can && !view.available.is_empty();
	let redeploy = redeploy(ctx, project, kind, id);
	let join = attach.then(|| {
		Button::new("Join network")
			.size(Size::Small)
			.icon(chad::PLUS)
			.opens(Id::new(ATTACH))
			.render()
	});
	let body = html! {
		(form_error())
		@if view.joined.is_empty() {
			(empty_state("network", "Not on any network yet.", Some("It joins its environment's network with its first deploy."), None))
		} @else {
			(joined_table(&base, view, others, can))
		}
	};
	let mut card = Card::new().flush()
		.title("Networks")
		.description("Containers on the same network reach each other by name. A resource is always on its environment's network; attach others to connect it to resources elsewhere.")
		.body(body);
	if let Some(join) = join {
		card = card.action(join);
	}
	html! {
		div id=(PANEL) class="flex flex-col gap-6"
			data-signals=(json!({ "net_id": "", "net_aliases": "", "_error": "", "_busy": false, "_close": "" }).to_string()) {
			(saved_slot(redeploy.as_deref(), saved))
			(card)
			@if attach { (attach_dialog(&base, view)) }
		}
	}
}

/// The Networks tab of a resource page, ready to go inside its frame.
pub(crate) async fn content(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	kind: ResourceKind,
	id: i64,
) -> Result<Markup, Response> {
	let view = service::for_resource(s, ctx.user.id, ctx.team.id, kind, id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	if view.resource.project_id != project.0 {
		return Err(error::page(ctx, &kind.not_found()));
	}
	let others = others(s, ctx, &view).await;
	Ok(panel(ctx, project, &view, others.as_deref(), false))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AttachSignals {
	net_id: String,
	net_aliases: String,
}

fn parse_aliases(raw: &str) -> Vec<String> {
	raw.split([',', ' '])
		.map(str::trim)
		.filter(|a| !a.is_empty())
		.map(str::to_owned)
		.collect()
}

fn kind_of(raw: &str) -> Result<ResourceKind, ServerError> {
	ResourceKind::parse(raw).ok_or(ServerError::NotFound)
}

/// Runs `change`, then answers with the panel as it is now.
async fn respond(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	kind: ResourceKind,
	id: i64,
	change: impl std::future::Future<Output = Result<(), ServerError>>,
) -> Response {
	let result = async {
		change.await?;
		let view = service::for_resource(s, ctx.user.id, ctx.team.id, kind, id).await?;
		if view.resource.project_id != project.0 {
			return Err(kind.not_found());
		}
		Ok(view)
	}
	.await;
	match result {
		// The dialog closes before the panel is replaced: a morph must not remove an open one.
		Ok(view) => {
			let others = others(s, ctx, &view).await;
			sse::signals(&json!({ "_close": ATTACH }))
				.and(sse::patch(&panel(
					ctx,
					project,
					&view,
					others.as_deref(),
					true,
				)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn attach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, kind, id)): Path<(TeamId, ProjectId, String, i64)>,
	ReadSignals(sig): ReadSignals<AttachSignals>,
) -> Response {
	let Ok(kind) = kind_of(&kind) else {
		return error::action(&ServerError::NotFound);
	};
	let Ok(network) = sig.net_id.trim().parse::<i64>() else {
		return error::action(&ServerError::Validation("Choose a network.".to_owned()));
	};
	let aliases = parse_aliases(&sig.net_aliases);
	respond(
		&s,
		&ctx,
		project,
		kind,
		id,
		service::attach(
			&s,
			ctx.user.id,
			ctx.team.id,
			NetworkId(network),
			kind,
			id,
			&aliases,
		),
	)
	.await
}

async fn detach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, kind, id, network)): Path<(TeamId, ProjectId, String, i64, NetworkId)>,
) -> Response {
	let Ok(kind) = kind_of(&kind) else {
		return error::action(&ServerError::NotFound);
	};
	respond(
		&s,
		&ctx,
		project,
		kind,
		id,
		service::detach(&s, ctx.user.id, ctx.team.id, network, kind, id),
	)
	.await
}
