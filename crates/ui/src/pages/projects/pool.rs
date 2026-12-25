//! The environment's pool of servers, a section under its resources: the servers Auto
//! placement picks among when something is created in the environment. No pool, no Auto.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::choice::Checkbox;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::components::signal_error;
use crate::extract::TeamCtx;
use crate::pages::server_pick::Picks;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::servers_for_create;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{EnvironmentId, ProjectId, ServerId, TeamId};
use podkit_core::placement::{DEFAULT_CPU, DEFAULT_MEMORY_MB, pool};
use podkit_core::servers::Server;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/environments/{environment_id}/servers",
		post(save),
	)
}

fn url(team: TeamId, project: ProjectId, environment: EnvironmentId) -> String {
	format!("/teams/{team}/projects/{project}/environments/{environment}/servers")
}

fn signal(server: ServerId) -> String {
	format!("pool_{}", server.0)
}

/// The section for an environment's page. Someone who may update the project gets the
/// checkboxes; anyone else reads which servers the pool holds.
pub(super) async fn section(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	environment: EnvironmentId,
) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Project);
	// The placeable servers are listed under `create application`; without it the pool is
	// shown but cannot be edited from here.
	let servers = if can_update {
		servers_for_create(&s.db, ctx.user.id, ctx.team.id)
			.await
			.unwrap_or_default()
	} else {
		Vec::new()
	};
	let editable = !servers.is_empty();
	let Ok(picks) = Picks::load(s, ctx, project, Some(environment.0), servers).await else {
		return html! {};
	};
	let mut signals: serde_json::Map<String, Value> = picks
		.servers()
		.iter()
		.map(|x| {
			(
				signal(x.id),
				json!(picks.pool().iter().any(|p| p.id == x.id)),
			)
		})
		.collect();
	signals.insert("_pool_error".to_owned(), json!(""));
	signals.insert("_pool_busy".to_owned(), json!(false));
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&url(ctx.team.id, project, environment))
	);
	html! {
		section class="ui-stack" aria-labelledby="pool-title" data-signals=(Value::Object(signals).to_string()) {
			h2 id="pool-title" class="ui-sec-h" { "Servers" }
			p class="ui-lede" {
				"Auto placement picks among these servers when you create an application, database or stack here. "
				"With none ticked there is no Auto, and you pick a server each time."
			}
			p class="cn-help" {
				"A server's room is what its resources reserve through their limits. A resource without limits counts as "
				(DEFAULT_MEMORY_MB) " MB and " (DEFAULT_CPU) " core."
			}
			@if editable {
				form class="flex max-w-md flex-col gap-3" method="post" "data-on:submit"=(post) {
					@for server in picks.servers() { (server_box(&picks, server)) }
					(signal_error("_pool_error"))
					div {
						(Button::new("Save servers")
							.submit()
							.attr("data-busy-label", "Saving\u{2026}")
							.flag("data-indicator:_pool_busy")
							.attr("data-attr:disabled", "$_pool_busy"))
					}
				}
			} @else if picks.pool().is_empty() {
				p class="text-sm text-muted-foreground" { "No servers: Auto placement is off here." }
			} @else {
				ul class="ui-stack" aria-label="Servers of the pool" {
					@for server in picks.pool() {
						li class="text-sm" { (server.name) @if !server.owned { " (lent)" } }
					}
				}
			}
		}
	}
}

/// A server's checkbox; a lent one says whose it is after its name.
fn server_box(picks: &Picks, server: &Server) -> Markup {
	let (id, signal) = (format!("pool-{}", server.id.0), signal(server.id));
	let label = format!("{}{}", server.name, picks.lent_note(server));
	Checkbox::new(Label(&label), &signal)
		.id(&id)
		.attr("data-bind", &signal)
		.render()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	/// `pool_<server id>` booleans.
	#[serde(flatten)]
	rest: BTreeMap<String, Value>,
}

impl Signals {
	fn servers(&self) -> Vec<ServerId> {
		self.rest
			.iter()
			.filter(|(_, ticked)| **ticked == Value::Bool(true))
			.filter_map(|(key, _)| key.strip_prefix("pool_")?.parse::<i64>().ok())
			.map(ServerId)
			.collect()
	}
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, environment)): Path<(TeamId, ProjectId, EnvironmentId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	match pool::set(
		&s,
		ctx.user.id,
		ctx.team.id,
		project,
		environment,
		&sig.servers(),
	)
	.await
	{
		Ok(_) => sse::signals(&json!({ "_pool_error": "" }))
			.and(sse::toast("Servers saved."))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_pool_error": error::message(&e) })).into_response(),
	}
}
