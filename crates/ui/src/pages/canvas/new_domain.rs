//! "Add domain" on the canvas: the application's own dialog, with the application to pick first.

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use chadcn::{Attributes, Label};
use chadcn_components::field::SelectField;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::extract::TeamCtx;
use crate::pages::apps::domains::{DomainSignals, add_domain_dialog, create_from};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, ServerId, TeamId};
use podkit_core::projects::graph::{Graph, Node};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::state::AppState;
use podkit_core::{cloudflare, dns_providers};

/// The signals of the dialog, to declare on the page.
pub fn signals() -> Value {
	json!({
		"domain_app": "", "domain_hostname": "", "domain_provider": "", "domain_path": "",
		"domain_strip": false, "domain_tunnel": false, "_close": "",
	})
}

fn apps(graph: &Graph) -> impl Iterator<Item = &Node> {
	graph
		.nodes
		.iter()
		.filter(|n| n.key.kind == ResourceKind::Application)
}

/// The dialog, or nothing while the project has no application to add a domain to. `post` is
/// the action of the form.
pub async fn markup(
	s: &AppState,
	ctx: &TeamCtx,
	graph: &Graph,
	post: &str,
) -> Result<Markup, ServerError> {
	if apps(graph).next().is_none() {
		return Ok(html! {});
	}
	let providers = dns_providers::list(&s.db, ctx.team.id).await?;
	let mut servers: Vec<ServerId> = apps(graph).filter_map(|n| n.server).collect();
	servers.sort_unstable_by_key(|s| s.0);
	servers.dedup();
	// Offered when any of them has a tunnel; the service says when the picked one has none.
	let mut tunnel = false;
	for server in servers {
		tunnel = tunnel || cloudflare::tunnel_of(&s.db, server).await?.is_some();
	}
	let add = format!("evt.preventDefault(); @post({})", js_string(post));
	let choices: Vec<(String, &str)> = apps(graph)
		.map(|n| (n.key.id.to_string(), n.name.as_str()))
		.collect();
	let first = choices
		.iter()
		.fold(
			SelectField::new(Label("Application"), "domain_app")
				.required()
				.option("", "Choose an application")
				.flag("data-bind:domain_app"),
			|select, (value, name)| select.option(value, name),
		)
		.render();
	Ok(add_domain_dialog(
		ctx.team.id,
		&providers,
		tunnel,
		&add,
		&first,
	))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Signals {
	domain_app: String,
	#[serde(flatten)]
	domain: DomainSignals,
}

pub async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Ok(app) = sig.domain_app.parse().map(ApplicationId) else {
		return error::action(&ServerError::Validation("Pick an application.".to_owned()));
	};
	match create_from(&s, &ctx, project, app, &sig.domain).await {
		// The staged list survives the reload.
		Ok(()) => sse::toast("Domain added")
			.and(sse::script("location.reload()"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}
