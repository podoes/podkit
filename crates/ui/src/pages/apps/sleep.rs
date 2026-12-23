//! The Sleep page (`docs/sleep.md`): stop the application after a quiet spell, and start it on
//! the next request. podgate holds that request while the container starts.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::form::HELP;
use super::{AppPath, app_url, moved_to, refusals, saved_slot};
use crate::components::{
	INPUT, LABEL, SELECT, card, card_content, card_section, save_bar_in, save_bar_saved_in,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::ApplicationView;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::change::Change;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::sleep::{Update, View};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/sleep",
		get(moved).post(set),
	)
}

/// The idle times offered, in seconds. A stored time that is none of them stays an option.
const IDLE: &[(i32, &str)] = &[
	(300, "5 minutes"),
	(900, "15 minutes"),
	(1800, "30 minutes"),
	(3600, "1 hour"),
	(21_600, "6 hours"),
	(86_400, "24 hours"),
];

fn idle_field(current: Option<i32>) -> Markup {
	let other = current.filter(|c| IDLE.iter().all(|(s, _)| s != c));
	html! {
		label class=(LABEL) {
			"Idle for"
			select class=(SELECT) "data-bind:sl_idle" {
				button { selectedcontent {} }
				option value="" { "Never, it stays awake" }
				@if let Some(seconds) = other { option value=(seconds) { (seconds) " seconds" } }
				@for (seconds, label) in IDLE { option value=(seconds) { (label) } }
			}
		}
	}
}

fn card_for(base: &str, view: &View, can_update: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/sleep"))
	);
	let signals = json!({
		"sl_idle": view.settings.sleep_after_s.map(|s| s.to_string()).unwrap_or_default(),
		"sl_wake": view.settings.wake_timeout_s.to_string(),
		"_sleep_error": "",
	})
	.to_string();
	let body = html! {
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				@if can_update {
					// The switch writes the idle time: empty keeps the application awake.
					div class="ui-check-row" {
						input id="sleep-on" type="checkbox" switch role="switch" class="ui-switch"
							"data-effect"="el.checked = $sl_idle !== ''" "data-on:change"="$sl_idle = el.checked ? '3600' : ''";
						div class="min-w-0" {
							label for="sleep-on" class="ui-check-title" { "Sleep when idle" }
							small { "Stops the container when no request comes, and starts it on the next one. The visitor waits for it." }
						}
					}
					(idle_field(view.settings.sleep_after_s))
					p class="ui-hint" { "The first request after sleeping waits for the application to start." }
					details class="ui-disclosure" {
						summary { "How long a request waits" }
						label class={ (LABEL) " pt-4" } {
							"A request waits for it to start (seconds)"
							input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*"
								autocomplete="off" "data-bind:sl_wake";
							span class=(HELP) { "1 to 3600. After that the visitor gets a 503." }
						}
					}
				} @else {
					p class="text-sm" {
						@if let Some(idle) = view.settings.sleep_after_s {
							"It sleeps after " (idle) " seconds without a request."
						} @else { "It stays awake." }
					}
				}
				@if view.settings.sleep_after_s.is_none() {
					(refusals("Sleeping cannot be turned on yet", &view.refusals))
				}
				p class="text-xs text-muted-foreground" {
					"Applies from the next deploy. An uptime monitor on the application keeps it awake, \
					 and so does anything else that sends it a request."
				}
			}
		}))
	};
	let head = card_section("Sleep", None, None);
	html! {
		@if can_update {
			form class="flex flex-col gap-6" data-signals=(signals) "data-on:submit"=(save) {
				(card(&html! { (head) (body) }))
				(save_bar_in("sleep", &["sl_idle", "sl_wake"]))
			}
		} @else {
			(card(&html! { (head) (body) }))
		}
	}
}

/// The card and its form, for the page it shares.
pub(super) async fn section(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
) -> Result<Markup, Response> {
	let view = podkit_core::sleep::get(s, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Application);
	Ok(card_for(&base, &view, can_update))
}

/// Where this page's address leads now.
async fn moved(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Redirect, Response> {
	moved_to(&s, &ctx, project, app, "availability").await
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	sl_idle: String,
	sl_wake: String,
}

fn seconds(raw: &str, what: &str) -> Result<i32, ServerError> {
	raw.trim()
		.parse()
		.map_err(|_| ServerError::Validation(format!("{what} must be a whole number of seconds")))
}

fn update(sig: &Signals) -> Result<Update, ServerError> {
	Ok(Update {
		sleep_after_s: if sig.sl_idle.trim().is_empty() {
			Change::Clear
		} else {
			Change::Set(seconds(&sig.sl_idle, "The idle time")?)
		},
		wake_timeout_s: Some(seconds(&sig.sl_wake, "The wake timeout")?),
	})
}

async fn set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)> = path;
	let result = async {
		let change = update(&sig)?;
		podkit_core::sleep::set(&s, ctx.user.id, ctx.team.id, project, app, change).await
	}
	.await;
	match result {
		Ok(_) => sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true))
			.and(sse::signals(&json!({ "_sleep_error": "" })))
			.and(save_bar_saved_in("sleep"))
			.and(sse::toast("Settings saved"))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_sleep_error": error::message(&e) })).into_response(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sig(idle: &str, wake: &str) -> Signals {
		Signals {
			sl_idle: idle.to_owned(),
			sl_wake: wake.to_owned(),
		}
	}

	#[test]
	fn an_empty_idle_time_turns_sleeping_off_and_a_number_sets_it() {
		let off = update(&sig("", "30")).unwrap();
		assert_eq!(off.sleep_after_s, Change::Clear);
		assert_eq!(off.wake_timeout_s, Some(30));
		assert_eq!(
			update(&sig(" 300 ", "45")).unwrap().sleep_after_s,
			Change::Set(300)
		);
	}

	#[test]
	fn text_is_refused_with_the_name_of_the_field() {
		assert_eq!(
			update(&sig("soon", "30")).unwrap_err().to_string(),
			"The idle time must be a whole number of seconds"
		);
		assert_eq!(
			update(&sig("300", "")).unwrap_err().to_string(),
			"The wake timeout must be a whole number of seconds"
		);
	}
}
