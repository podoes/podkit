//! The Failover page (`docs/failover.md`): off, or rescheduled onto the rest of the
//! environment's pool when the application's server is down.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{AppPath, Tab, app_url, forbid_unless_allowed, load, page, refusals, saved_slot};
use crate::components::{
	LABEL, SELECT, Size, Variant, card, card_content, card_section, later_controls, link_button,
	save_bar, save_bar_saved, soon_tag,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::failover::{Mode, View};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/failover",
		get(failover_page).post(set),
	)
}

/// `base` is the application's address, for the way to its volumes.
fn card_for(base: &str, view: &View, server: &str, can_update: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/failover"))
	);
	// Empty, not `off`: that is what an unchecked box with a value sends.
	let mode = if view.mode == Mode::Auto { "auto" } else { "" };
	let signals = json!({ "failover_mode": mode, "_error": "" }).to_string();
	let body = html! {
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				@if can_update {
					div class="ui-check-row" {
						input id="failover-on" type="checkbox" switch role="switch" class="ui-switch" value="auto" "data-bind:failover_mode";
						label for="failover-on" class="ui-check-title" { "Start it on another server if " (server) " goes down" }
					}
				} @else {
					p class="text-sm" {
						@if view.mode == Mode::Auto { "It starts on another server when its server is down." }
						@else { "Nothing moves it when its server is down." }
					}
				}
				(later_controls("standby", &html! {
					label class=(LABEL) {
						span class="flex items-center gap-2" { "Standby server" (soon_tag()) }
						select class=(SELECT) { option { "Any healthy server of the environment's pool" } }
					}
				}))
				@if view.mode == Mode::Off {
					(refusals("It cannot be turned on yet", &view.refusals))
					@if view.refusals.iter().any(|r| r.contains("volume")) {
						div { (link_button(Variant::Outline, Size::Sm, &format!("{base}/volumes"), &html! { "Volumes" })) }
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
	};
	let head = card_section(
		"Failover",
		Some(
			"Start the application on another server of the environment's pool when its server is down.",
		),
		None,
	);
	html! {
		@if can_update {
			form class="flex flex-col gap-6" data-signals=(signals) "data-on:submit"=(save) {
				(card(&html! { (head) (body) }))
				(save_bar(&["failover_mode"]))
			}
		} @else {
			(card(&html! { (head) (body) }))
		}
	}
}

async fn failover_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Failover)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let view = podkit_core::failover::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let content = html! {
		(saved_slot(&ctx, &base, false))
		(card_for(&base, &view, &app.server_name, ctx.perms.can(Action::Update, Resource::Application)))
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Failover, &content).await)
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
		Ok(_) => sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true))
			.and(sse::signals(&json!({ "_error": "" })))
			.and(save_bar_saved())
			.and(sse::toast("Settings saved"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}
