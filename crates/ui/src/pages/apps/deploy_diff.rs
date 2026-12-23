//! The Deploy confirmation: what deploying now changes compared with the last deployment that
//! succeeded (`docs/canary.md`). The header's button opens the dialog and asks for its body, so it
//! shows what is true now. Variable names only, never a value.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use maud::{Markup, html};

use super::header::{action_error, fail};
use crate::components::{Size, Variant, button_class, dialog, icon};
use crate::extract::TeamCtx;
use crate::sse;
use crate::sse::js_string;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments::diff::{self, DeployDiff, EnvChanges};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;

const APP: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}";

/// The id of the dialog, and of the element its body is patched into.
pub const DIALOG: &str = "deploy-dialog";
const BODY: &str = "deploy-body";

pub fn router() -> Router<AppState> {
	Router::new().route(&format!("{APP}/deploy-diff"), get(body))
}

/// What the Deploy button does: clear the error line, ask for a fresh body and open the dialog.
#[must_use]
pub fn open_action(base: &str) -> String {
	format!(
		"$_action_error = ''; @get({}); el.commandForElement || document.getElementById({}).showModal()",
		js_string(&format!("{base}/deploy-diff")),
		js_string(DIALOG)
	)
}

/// The dialog, with a placeholder body until the button asks for the real one.
pub fn dialog_for(ctx: &TeamCtx, base: &str) -> Markup {
	if !ctx.perms.can(Action::Create, Resource::Deployment) {
		return html! {};
	}
	let post = format!("@post({})", js_string(&format!("{base}/deploy")));
	dialog(
		DIALOG,
		"Deploy this application?",
		None,
		&html! {
			div id=(BODY) class="flex flex-col gap-3" {
				p class="text-sm text-muted-foreground" { "Loading\u{2026}" }
			}
			p class="text-sm text-destructive" role="alert" "data-show"="$_action_error" "data-text"="$_action_error" style="display: none" {}
		},
		&html! {
			form method="dialog" { button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Cancel" } }
			button type="button" class=(button_class(Variant::Default, Size::Md)) "data-on:click"=(post)
				"data-indicator:_acting" "data-attr:disabled"="$_acting" data-busy-label="Deploying\u{2026}" { (icon("rocket")) "Deploy" }
		},
	)
}

fn short(sha: &str) -> &str {
	sha.get(..7).unwrap_or(sha)
}

fn names(label: &str, list: &[String]) -> Markup {
	html! {
		@if !list.is_empty() {
			li {
				span class="font-medium" { (label) ": " }
				@for (i, name) in list.iter().enumerate() {
					@if i > 0 { ", " }
					code { (name) }
				}
			}
		}
	}
}

fn env_section(env: &EnvChanges) -> Markup {
	let none = env.added.is_empty() && env.removed.is_empty() && env.changed.is_empty();
	html! {
		div class="flex flex-col gap-1" {
			p class="text-sm font-medium" { "Environment variables" }
			@if none {
				p class="text-sm text-muted-foreground" { "Unchanged." }
			} @else {
				ul class="list-disc pl-5 text-sm" {
					(names("Added", &env.added))
					(names("Changed", &env.changed))
					(names("Removed", &env.removed))
				}
				p class="text-xs text-muted-foreground" { "Names only; values are never shown." }
			}
		}
	}
}

fn body_markup(diff: &DeployDiff) -> Markup {
	html! {
		div id=(BODY) class="flex flex-col gap-4" {
			@match &diff.previous {
				None => p class="text-sm text-muted-foreground" {
					"Nothing has been deployed successfully yet, so everything below is new."
				},
				Some(previous) => p class="text-sm text-muted-foreground" {
					"Compared with deployment #" (previous.deployment)
					@if let Some(sha) = &previous.commit_sha { " (commit " code { (short(sha)) } ")" }
					"."
				},
			}
			div class="flex flex-col gap-1" {
				p class="text-sm font-medium" { "Source" }
				p class="text-sm" {
					code class="break-all" { (diff.source) }
					@if let Some(was) = &diff.source_was {
						span class="text-muted-foreground" { " (was " code class="break-all" { (was) } ")" }
					}
				}
			}
			@if let Some(env) = &diff.env { (env_section(env)) }
			div class="flex flex-col gap-1" {
				p class="text-sm font-medium" { "Settings" }
				@if diff.settings.is_empty() {
					p class="text-sm text-muted-foreground" { "Unchanged." }
				} @else {
					ul class="list-disc pl-5 text-sm" {
						@for change in &diff.settings {
							li {
								span class="font-medium" { (change.name) ": " }
								@if let Some(from) = &change.from { (from) " \u{2192} " }
								(change.to)
							}
						}
					}
				}
			}
			@if let Some(canary) = diff.canary {
				p class="text-sm" {
					"This release rolls out as a canary: " (canary.step_percent) "% of sessions first, "
					(canary.step_percent) "% more every " (canary.interval_secs) " seconds, pulled back at "
					(canary.max_error_permille) " errors per thousand. The deploy waits for it."
				}
			}
		}
	}
}

/// The Deployments page's "What changes" card: the same comparison as the dialog, as a table of
/// what is live against what the next deploy would run. Nothing before a first successful
/// deploy, when there is nothing to compare with.
pub(super) fn changes_card(diff: &DeployDiff) -> Markup {
	let Some(previous) = &diff.previous else {
		return html! {};
	};
	let live = previous
		.commit_sha
		.as_deref()
		.map_or_else(|| format!("#{}", previous.deployment), |s| short(s).to_owned());
	let env = diff.env.as_ref().map(|env| {
		let parts = [
			("added", &env.added),
			("changed", &env.changed),
			("removed", &env.removed),
		]
		.into_iter()
		.filter(|(_, names)| !names.is_empty())
		.map(|(word, names)| format!("{word}: {}", names.join(", ")))
		.collect::<Vec<_>>();
		if parts.is_empty() {
			"unchanged".to_owned()
		} else {
			parts.join(" \u{b7} ")
		}
	});
	html! {
		section class="ui-box" aria-labelledby="changes-title" {
			div {
				h2 id="changes-title" class="ui-box-title" { "What changes" }
				p class="ui-box-sub" { "What deploying now would change compared with what last went live. Variable names only, never a value." }
			}
			table class="ui-app-changes" {
				thead {
					tr {
						th scope="col" { "Setting" }
						th scope="col" { "Live (" (live) ")" }
						th scope="col" { "Next deploy" }
					}
				}
				tbody {
					tr {
						th scope="row" { "Source" }
						td { code { (diff.source_was.as_ref().unwrap_or(&diff.source)) } }
						td data-changed[diff.source_was.is_some()] { code { (diff.source) } }
					}
					@if let Some(env) = &env {
						tr {
							th scope="row" { "Variables" }
							td { "as deployed" }
							td data-changed[env != "unchanged"] { (env) }
						}
					}
					@for change in &diff.settings {
						tr {
							th scope="row" { (change.name) }
							td { (change.from.as_deref().unwrap_or("not set")) }
							td data-changed { (change.to) }
						}
					}
				}
			}
		}
	}
}

/// The dialog's body, asked for each time it opens.
async fn body(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Response {
	match diff::get(&s, ctx.user.id, ctx.team.id, project, app).await {
		Ok(d) => sse::patch(&body_markup(&d))
			.and(action_error(""))
			.into_response(),
		Err(e) => fail(&e),
	}
}
