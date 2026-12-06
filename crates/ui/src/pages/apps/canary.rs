//! Canary rollouts (`docs/canary.md`): roll a new release out beside the running one and promote
//! it only while podgate sees it stay healthy.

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
use podkit_core::canary::{Patch, Update, View};
use podkit_core::change::Change;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/canary",
		post(set),
	)
}

pub(super) fn card_for(base: &str, view: &View, can_update: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/canary"))
	);
	let shown = view.canary.unwrap_or(view.defaults);
	let signals = json!({
		"cn_on": view.canary.is_some(),
		"cn_step": shown.step_percent.to_string(),
		"cn_interval": shown.interval_secs.to_string(),
		"cn_limit": shown.max_error_permille.to_string(),
	})
	.to_string();
	card(&html! {
		(card_section(
			"Canary rollout",
			Some("Start a new release beside the running one and give it more of the traffic step by step. It is pulled back, and the running release keeps serving, when too many of its responses are server errors."),
			None,
		))
		(card_content(&html! {
			div class="flex flex-col gap-4" data-signals=(signals) {
				@if can_update {
					form class="flex flex-col gap-4" "data-on:submit"=(save) {
						label class="flex items-center gap-3 text-sm" {
							input type="checkbox" switch role="switch" class="ui-switch" "data-bind:cn_on";
							"Roll releases out as a canary"
						}
						div class="grid grid-cols-1 gap-4 sm:grid-cols-3" {
							label class=(LABEL) {
								"Step (percent of sessions)"
								input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*"
									autocomplete="off" "data-bind:cn_step";
								span class=(HELP) { "1 to 100. The first share, and what each interval adds." }
							}
							label class=(LABEL) {
								"Interval (seconds)"
								input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*"
									autocomplete="off" "data-bind:cn_interval";
								span class=(HELP) { "How long the canary is watched before the next step." }
							}
							label class=(LABEL) {
								"Error limit (per thousand)"
								input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*"
									autocomplete="off" "data-bind:cn_limit";
								span class=(HELP) { "1 to 1000 server errors per thousand responses." }
							}
						}
						(form_error())
						div class="flex justify-end" {
							button type="submit" class=(button_class(Variant::Default, Size::Md))
								"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Save canary settings" }
						}
					}
				} @else {
					p class="text-sm" {
						@if let Some(policy) = view.canary {
							"New releases roll out as a canary: " (policy.step_percent) "% of sessions to start, "
							"" (policy.step_percent) "% more every " (policy.interval_secs) " seconds, pulled back at "
							(policy.max_error_permille) " errors per thousand."
						} @else { "New releases replace the running one directly." }
					}
				}
				@if view.canary.is_none() && !view.refusals.is_empty() {
					div class="flex flex-col gap-1" {
						p class="text-sm font-medium" { "A canary cannot be turned on yet" }
						ul class="list-disc pl-5 text-sm text-muted-foreground" {
							@for why in &view.refusals { li { (why) } }
						}
					}
				}
				p class="text-xs text-muted-foreground" {
					"Applies from the next deploy. The deploy stays running while the canary ramps up"
					@if let Some(secs) = view.timeout_secs { " (at most " (secs) " seconds with these settings)" }
					". The first deploy of an application has nothing to roll out beside and goes out directly."
				}
			}
		}))
	})
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	#[serde(rename = "cn_on")]
	on: bool,
	#[serde(rename = "cn_step")]
	step: String,
	#[serde(rename = "cn_interval")]
	interval: String,
	#[serde(rename = "cn_limit")]
	limit: String,
}

fn number(raw: &str, what: &str) -> Result<u32, ServerError> {
	raw.trim()
		.parse()
		.map_err(|_| ServerError::Validation(format!("{what} must be a whole number")))
}

fn update(sig: &Signals) -> Result<Update, ServerError> {
	if !sig.on {
		return Ok(Update {
			canary: Change::Clear,
		});
	}
	Ok(Update {
		canary: Change::Set(Patch {
			step_percent: Some(number(&sig.step, "The step")?),
			interval_secs: Some(number(&sig.interval, "The interval")?),
			max_error_permille: Some(number(&sig.limit, "The error limit")?),
		}),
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
		podkit_core::canary::set(&s, ctx.user.id, ctx.team.id, project, app, change).await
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

	fn sig(on: bool, step: &str, interval: &str, limit: &str) -> Signals {
		Signals {
			on,
			step: step.to_owned(),
			interval: interval.to_owned(),
			limit: limit.to_owned(),
		}
	}

	#[test]
	fn the_switch_decides_whether_a_canary_is_set() {
		assert_eq!(
			update(&sig(false, "x", "", "")).unwrap().canary,
			Change::Clear
		);
		assert_eq!(
			update(&sig(true, " 25 ", "10", "30")).unwrap().canary,
			Change::Set(Patch {
				step_percent: Some(25),
				interval_secs: Some(10),
				max_error_permille: Some(30)
			})
		);
	}

	#[test]
	fn text_is_refused_with_the_name_of_the_field() {
		assert_eq!(
			update(&sig(true, "a lot", "10", "30"))
				.unwrap_err()
				.to_string(),
			"The step must be a whole number"
		);
		assert_eq!(
			update(&sig(true, "25", "10", "")).unwrap_err().to_string(),
			"The error limit must be a whole number"
		);
	}
}
