//! Automatic failover of an application (`docs/failover.md`): off, or rescheduled onto the rest
//! of its environment's pool when its server is down.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{AppPath, app_url, saved_slot};
use crate::components::{
	LABEL, SELECT, Size, Variant, button_class, card, card_content, card_section,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::failover::{Mode, View};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/failover",
		post(set),
	)
}

pub(super) fn card_for(base: &str, view: &View, can_update: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/failover"))
	);
	let signals = json!({ "failover_mode": view.mode.as_str() }).to_string();
	card(&html! {
		(card_section(
			"Failover",
			Some("Start the application on another server of the environment's pool when its server is down."),
			None,
		))
		(card_content(&html! {
			div class="flex flex-col gap-4" data-signals=(signals) {
				@if can_update {
					form class="flex flex-col gap-4" "data-on:submit"=(save) {
						label class=(LABEL) {
							"When its server is down"
							select class=(SELECT) "data-bind:failover_mode" {
								option value="off" { "Leave it" }
								option value="auto" { "Start it on another server" }
							}
						}
						(form_error())
						div class="flex justify-end" {
							button type="submit" class=(button_class(Variant::Default, Size::Md))
								"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Save failover" }
						}
					}
				} @else {
					p class="text-sm" {
						@if view.mode == Mode::Auto { "It starts on another server when its server is down." }
						@else { "Nothing moves it when its server is down." }
					}
				}
				@if view.mode == Mode::Off && !view.refusals.is_empty() {
					div class="flex flex-col gap-1" {
						p class="text-sm font-medium" { "It cannot be turned on yet" }
						ul class="list-disc pl-5 text-sm text-muted-foreground" {
							@for why in &view.refusals { li { (why) } }
						}
					}
				}
				@if let Some(attempt) = &view.attempt {
					p class="text-xs text-muted-foreground" {
						@if attempt.outcome == "moving" {
							"Last outage: it was moved to another server."
						} @else {
							"Last outage: it could not move yet. " (attempt.detail)
						}
					}
				}
				p class="text-xs text-muted-foreground" {
					"A stopped server's copy stops itself after two minutes without the control plane, so \
					 an outage of podkit itself that long stops every application with failover on. \
					 Databases and applications with volumes are never moved."
				}
			}
		}))
	})
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	failover_mode: String,
}

async fn set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)> = path;
	let mode = if sig.failover_mode == "auto" {
		Mode::Auto
	} else {
		Mode::Off
	};
	match podkit_core::failover::set(&s, ctx.user.id, ctx.team.id, project, app, mode).await {
		Ok(_) => {
			sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true)).into_response()
		}
		Err(e) => error::action(&e),
	}
}
