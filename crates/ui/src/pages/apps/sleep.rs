//! Sleeping when idle (`docs/sleep.md`): stop the application after a quiet spell, and start it
//! on the next request. podgate holds that request while the container starts.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::form::HELP;
use super::{AppPath, app_url, saved_slot};
use crate::components::{
	INPUT, LABEL, Size, Variant, button_class, card, card_content, card_section,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::change::Change;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::sleep::{Update, View};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/sleep",
		post(set),
	)
}

pub(super) fn card_for(base: &str, view: &View, can_update: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/sleep"))
	);
	let signals = json!({
		"sl_idle": view.settings.sleep_after_s.map(|s| s.to_string()).unwrap_or_default(),
		"sl_wake": view.settings.wake_timeout_s.to_string(),
	})
	.to_string();
	card(&html! {
		(card_section(
			"Sleep when idle",
			Some("Stop the application after a quiet spell and start it on the next request. The visitor waits for it to start."),
			None,
		))
		(card_content(&html! {
			div class="flex flex-col gap-4" data-signals=(signals) {
				@if can_update {
					form class="flex flex-col gap-4" "data-on:submit"=(save) {
						div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
							label class=(LABEL) {
								"Sleep after (seconds without a request)"
								input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*"
									autocomplete="off" placeholder="Off" "data-bind:sl_idle";
								span class=(HELP) { "60 to 86400. Empty keeps it awake." }
							}
							label class=(LABEL) {
								"A request waits for it to start (seconds)"
								input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*"
									autocomplete="off" "data-bind:sl_wake";
								span class=(HELP) { "1 to 3600. After that the visitor gets a 503." }
							}
						}
						(form_error())
						div class="flex justify-end" {
							button type="submit" class=(button_class(Variant::Default, Size::Md))
								"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Save sleep settings" }
						}
					}
				} @else {
					p class="text-sm" {
						@if let Some(idle) = view.settings.sleep_after_s {
							"It sleeps after " (idle) " seconds without a request."
						} @else { "It stays awake." }
					}
				}
				@if view.settings.sleep_after_s.is_none() && !view.refusals.is_empty() {
					div class="flex flex-col gap-1" {
						p class="text-sm font-medium" { "Sleeping cannot be turned on yet" }
						ul class="list-disc pl-5 text-sm text-muted-foreground" {
							@for why in &view.refusals { li { (why) } }
						}
					}
				}
				p class="text-xs text-muted-foreground" {
					"Applies from the next deploy. An uptime monitor on the application keeps it awake, \
					 and so does anything else that sends it a request."
				}
			}
		}))
	})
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
		Ok(_) => {
			sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true)).into_response()
		}
		Err(e) => error::action(&e),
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
