//! A server's availability, a section of its page: whether it answers (the state the status
//! sync keeps), the address other servers reach it at, and how long it may stay silent before
//! it counts as down. See `docs/server-health.md`.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::field::{Input, InputKind};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::detail_url;
use crate::components::signal_error;
use crate::extract::TeamCtx;
use crate::pages::projects::cards::relative_time;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::servers::health::{Availability, Transition};
use podkit_core::servers::{Server, service};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/servers/{server_id}/availability",
		post(update),
	)
}

/// How many state changes the section lists.
pub const HISTORY: i64 = 8;

/// The section for the server's page. Without `update server` it shows the values and cannot
/// change them; a forged post is refused by the service anyway.
pub fn section(
	ctx: &TeamCtx,
	server: &Server,
	availability: &Availability,
	history: &[Transition],
) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!(
			"{}/availability",
			detail_url(ctx.team.id, server.id)
		))
	);
	let signals = json!({
		"private_address": availability.private_address.map(|a| a.to_string()).unwrap_or_default(),
		"grace_min": availability.grace_s / 60,
		"_avail_error": "",
		"_avail_busy": false,
	});
	let now = OffsetDateTime::now_utc();
	html! {
		section class="ui-stack" aria-labelledby="availability-title" data-signals=(signals) {
			h2 id="availability-title" class="ui-sec-h" { "Availability" }
			p class="ui-lede" {
				"podkit checks this server every 30 seconds. One missed check makes it suspect; it is down once "
				"nothing has answered for the grace window. Other servers reach it at its private address."
			}
			form class="flex max-w-md flex-col gap-4" method="post" "data-on:submit"=(post) {
				fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
					legend class="ui-visually-hidden" { "Availability" }
					(Input::new(Label("Private address"), "private_address")
						.autocomplete("off")
						.placeholder("10.0.0.12")
						.class("font-mono")
						.attr("autocapitalize", "none")
						.attr("spellcheck", "false")
						.flag("data-bind:private_address"))
					(Input::new(Label("Grace window (minutes)"), "grace_min")
						.kind(InputKind::Number)
						.attr("min", 1)
						.attr("max", 30)
						.attr("step", 1)
						.flag("data-bind:grace_min"))
				}
				(signal_error("_avail_error"))
				@if can_update {
					div {
						(Button::new("Save")
							.submit()
							.flag("data-indicator:_avail_busy")
							.attr("data-attr:disabled", "$_avail_busy"))
					}
				} @else {
					p class="text-sm text-muted-foreground" { "Only people who can update servers may change this." }
				}
			}
			@if history.is_empty() {
				p class="ui-lede" { "No change of state yet." }
			} @else {
				ul class="ui-stack" aria-label="Recent changes of state" {
					@for t in history {
						li class="text-sm" {
							(t.from) " to " strong { (t.to) } " · " (relative_time(t.at, now))
						}
					}
				}
			}
		}
	}
}

/// A number or a numeric string: a number input's signal is one or the other depending on
/// whether the browser has parsed it yet.
fn minutes(value: &Value) -> Option<i32> {
	let whole = match value {
		Value::Number(n) => n.as_i64()?,
		Value::String(t) => t.trim().parse().ok()?,
		_ => return None,
	};
	i32::try_from(whole).ok()
}

#[derive(Deserialize)]
struct Signals {
	private_address: String,
	grace_min: Value,
}

async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Some(grace_s) = minutes(&sig.grace_min).and_then(|m| m.checked_mul(60)) else {
		return refuse("The grace window is a whole number of minutes.");
	};
	match service::set_availability(
		&s,
		ctx.user.id,
		ctx.team.id,
		id,
		Some(&sig.private_address),
		Some(grace_s),
	)
	.await
	{
		Ok(_) => sse::signals(&json!({ "_avail_error": "" }))
			.and(sse::toast("Saved."))
			.into_response(),
		Err(ServerError::ServerNotFound) => error::page(&ctx, &ServerError::ServerNotFound),
		Err(e) => refuse(&error::message(&e)),
	}
}

fn refuse(message: &str) -> Response {
	sse::signals(&json!({ "_avail_error": message })).into_response()
}
