//! The sidebar's foot, which changes by itself: the card (a deployment in flight, one that
//! just ended, or else the servers' memory), a letter per project, and the element that asks
//! for both again.

use maud::{Markup, html};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments::DeploymentStatus;
use podkit_core::ids::{ApplicationId, ProjectId};
use podkit_core::projects::nav::{NavProject, NavState};
use podkit_core::servers::AgentSummary;
use podkit_core::sidebar::LiveDeploy;

use super::view::View;
use crate::charts::{Unit, format_value};
use crate::components::icon;
use crate::extract::TeamCtx;
use crate::pages::apps;
use crate::sse::js_string;

/// How many projects the foot offers as letters; the one in hand always fits.
const LETTERS: usize = 4;

/// The stages a deployment goes through, as the card names them.
const STEPS: usize = 5;

/// The number of the step a deployment is on, from 1, and its name. Cloning and switching
/// traffic are not stored as they happen, so a deployment is only ever seen building,
/// starting or in its health check.
fn step(deploy: &LiveDeploy) -> (usize, &'static str) {
	match deploy.status {
		DeploymentStatus::Queued => (1, "Waiting to start"),
		DeploymentStatus::Building => (2, "Building"),
		DeploymentStatus::Deploying if deploy.health => (4, "Health check"),
		_ => (3, "Starting"),
	}
}

fn bars(done: usize, running: Option<usize>) -> Markup {
	html! {
		span class="ui-deploy-steps" aria-hidden="true" {
			@for n in 1..=STEPS {
				span class=(if Some(n) == running { "ui-deploy-step ui-deploy-step-now" } else if n <= done { "ui-deploy-step ui-deploy-step-done" } else { "ui-deploy-step" }) {}
			}
		}
	}
}

/// The card about a deployment. `id` tells the sidebar's and the phone's apart.
pub fn deploy_card(ctx: &TeamCtx, view: &View, deploy: &LiveDeploy) -> Markup {
	let app = apps::app_url(
		ctx.team.id,
		ProjectId(deploy.project),
		ApplicationId(deploy.application),
	);
	let url = format!("{app}/deployments/{}", deploy.id);
	let poll = format!("/teams/{}/side?{}", ctx.team.id, view.query());
	// The server leaves a closed card out from the next request on.
	let close = format!(
		"document.cookie = 'side_dismissed={}; path=/; max-age=86400; samesite=lax'; el.closest('.ui-deploy').remove(); @get({})",
		deploy.id,
		js_string(&poll)
	);
	let failed = matches!(
		deploy.status,
		DeploymentStatus::Failed | DeploymentStatus::Crashed
	);
	let done = deploy.status == DeploymentStatus::Running;
	let tone = if failed {
		"ui-deploy ui-deploy-failed"
	} else if done {
		"ui-deploy ui-deploy-done"
	} else {
		"ui-deploy"
	};
	html! {
		div class=(tone) role="status" {
			p class="ui-deploy-title" {
				@if failed {
					(deploy.name) " failed to deploy"
				} @else if done {
					(deploy.name) " is live"
				} @else {
					a href=(url) { "Deploying " (deploy.name) }
				}
			}
			@if failed || done {
				button type="button" class="ui-deploy-close" aria-label="Dismiss" "data-on:click"=(close) { (icon("x")) }
			}
			@if failed {
				(bars(0, None))
				p class="ui-deploy-text" { a href=(url) { "See why" } }
			} @else if done {
				(bars(STEPS, None))
				p class="ui-deploy-text" { "The new version is serving" }
			} @else {
				@let (n, word) = step(deploy);
				(bars(n - 1, Some(n)))
				p class="ui-deploy-text" { (word) ", step " (n) " of " (STEPS) }
			}
		}
	}
}

/// "3 servers", or "2 of 3 servers connected" when not all answer.
fn agent_count(summary: &AgentSummary) -> String {
	let noun = if summary.total == 1 {
		"server"
	} else {
		"servers"
	};
	if summary.total == 0 {
		"No servers yet".to_owned()
	} else if summary.connected >= summary.total {
		format!("{} {noun}", summary.total)
	} else {
		format!(
			"{} of {} {noun} connected",
			summary.connected, summary.total
		)
	}
}

#[allow(clippy::cast_precision_loss, reason = "a figure to read")]
fn gigabytes(bytes: i64) -> String {
	format_value(Unit::Bytes, bytes as f64)
}

/// The team's servers at a glance, as a link to the servers page: how many answer and the
/// memory in use on them; the Podman they run is in the tooltip. Only for someone who may
/// read servers (`ctx.agents` is `None` otherwise).
fn server_card(ctx: &TeamCtx) -> Markup {
	let Some(summary) = &ctx.agents else {
		return html! {};
	};
	let podman = match (summary.podman_label(), summary.mode()) {
		(Some(version), Some(mode)) => Some(format!("{version} · {mode}")),
		(Some(version), None) => Some(version),
		(None, Some(mode)) => Some(format!("Podman · {mode}")),
		(None, None) => None,
	};
	let memory = ctx
		.memory
		.map(|(used, total)| format!("{} of {}", gigabytes(used), gigabytes(total)));
	html! {
		a class="ui-agent-card" href={ "/teams/" (ctx.team.id) "/servers" } title=[podman] {
			span class="ui-agent-row" {
				@if summary.connected < summary.total {
					span class="ui-dot ui-dot-warning" aria-hidden="true" {}
				}
				span class="ui-agent-title" { (agent_count(summary)) }
				@if let Some(memory) = &memory {
					span class="ui-agent-mem" { (memory) }
					span class="ui-visually-hidden" { " memory in use" }
				}
			}
			@if let Some((used, total)) = ctx.memory {
				progress class="ui-agent-bar" max=(total) value=(used) aria-hidden="true" {}
			}
		}
	}
}

pub fn card(ctx: &TeamCtx, view: &View) -> Markup {
	html! {
		div id="side-card" class="ui-side-card" {
			@if let Some(deploy) = &ctx.live {
				(deploy_card(ctx, view, deploy))
			} @else {
				(server_card(ctx))
			}
		}
	}
}

/// `cw` for `chiko-web`, `bl` for `blog`.
fn letters(name: &str) -> String {
	let mut words = name
		.split(|c: char| !c.is_alphanumeric())
		.filter(|w| !w.is_empty());
	let out: String = match (words.next(), words.next()) {
		(Some(a), Some(b)) => a.chars().take(1).chain(b.chars().take(1)).collect(),
		(Some(a), None) => a.chars().take(2).collect(),
		_ => "?".to_owned(),
	};
	out.to_lowercase()
}

/// The worst state of a project's resources.
fn project_state(project: &NavProject) -> NavState {
	let has = |state| project.resources.iter().any(|r| r.state == state);
	if has(NavState::Failed) {
		NavState::Failed
	} else if has(NavState::Busy) {
		NavState::Busy
	} else {
		NavState::Quiet
	}
}

/// A letter per project to jump between them, marked when one needs a look, then "new
/// project" for someone who may create one.
pub fn project_letters(ctx: &TeamCtx, view: &View) -> Markup {
	let here = view.project;
	let mut shown: Vec<&NavProject> = ctx.nav.iter().take(LETTERS).collect();
	if let Some(mine) = view.current_project(ctx)
		&& !shown.iter().any(|p| p.id == mine.id)
		&& let Some(last) = shown.last_mut()
	{
		*last = mine;
	}
	let can_create = ctx.perms.can(Action::Create, Resource::Project);
	html! {
		ul id="side-letters" class="ui-side-letters" aria-label="Projects" {
			@for project in shown {
				@let state = project_state(project);
				@let label = match state {
					NavState::Quiet => project.name.clone(),
					NavState::Busy => format!("{}, something is deploying", project.name),
					NavState::Failed => format!("{}, something failed", project.name),
				};
				li {
					a class="ui-side-letter" href=(apps::project_url(ctx.team.id, project.id)) title=(label)
						aria-label=(label) aria-current=[(Some(project.id.0) == here).then_some("true")] {
						(letters(&project.name))
						@if state == NavState::Failed {
							span class="ui-dot ui-dot-danger ui-side-letter-mark" aria-hidden="true" {}
						}
						@if state == NavState::Busy {
							span class="ui-dot ui-dot-progress ui-side-letter-mark" aria-hidden="true" {}
						}
					}
				}
			}
			@if can_create {
				li {
					a class="ui-side-letter ui-side-new" href={ "/teams/" (ctx.team.id) "/projects?new" } aria-label="New project" title="New project" {
						(icon("plus"))
					}
				}
			}
		}
	}
}

/// Asks for the live parts again: every three seconds while something is in flight, else
/// when `side.js` says so (every twenty seconds), so an idle page carries no interval. Never
/// while the tab is hidden, nor while a menu or a form of the sidebar is open or something is
/// being dragged, which a re-render would close under the person.
pub fn poll(ctx: &TeamCtx, view: &View) -> Markup {
	let busy = ctx.live.as_ref().is_some_and(|d| {
		!matches!(
			d.status,
			DeploymentStatus::Running | DeploymentStatus::Failed | DeploymentStatus::Crashed
		)
	}) || ctx
		.nav
		.iter()
		.any(|p| p.resources.iter().any(|r| r.state == NavState::Busy));
	let url = format!("/teams/{}/side?{}", ctx.team.id, view.query());
	let get = format!(
		"document.hidden || document.documentElement.dataset.sideDrag || document.querySelector('#side :popover-open') || @get({})",
		js_string(&url)
	);
	html! {
		div id="side-poll" hidden {
			@if busy {
				span id="side-poll-fast" "data-on-interval__duration.3s"=(get) "data-on:visibilitychange__window"=(get) {}
			} @else {
				span id="side-poll-slow" data-side-tick "data-on:side-tick"=(get) "data-on:visibilitychange__window"=(get) {}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_project_gets_two_letters() {
		assert_eq!(letters("chiko-web"), "cw");
		assert_eq!(letters("Internal tools"), "it");
		assert_eq!(letters("blog"), "bl");
		assert_eq!(letters("--"), "?");
	}

	#[test]
	fn the_card_names_the_step_a_deployment_is_on() {
		let mut deploy = LiveDeploy {
			id: 1,
			application: 2,
			project: 3,
			name: "api".to_owned(),
			status: DeploymentStatus::Building,
			health: false,
		};
		assert_eq!(step(&deploy), (2, "Building"));
		deploy.status = DeploymentStatus::Deploying;
		assert_eq!(step(&deploy), (3, "Starting"));
		deploy.health = true;
		assert_eq!(step(&deploy), (4, "Health check"));
	}
}
