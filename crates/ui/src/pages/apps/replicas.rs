//! The Replicas page: how many copies of the application run behind its URL, whether a client
//! sticks to one, how a deploy replaces them, and the copies running now.
//!
//! The fields (`rp_*`) are posted to the settings route, alone: [`save`] stores them.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use maud::{Markup, html};
use serde_json::{Map, Value, json};

use super::form::{AppSignals, HELP};
use super::{
	AppPath, Tab, app_url, chrome, forbid_unless_allowed, load, page, replica_list, saved_slot,
	switch_row, toast_ok,
};
use crate::components::{
	INPUT, LABEL, SELECT, card, card_content, card_section, save_bar, save_bar_saved, soon_tag,
	table,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, ProjectId};
use podkit_core::replicas::ReplicaConfig;
use podkit_core::replicas::service::{self, Live, ReplicaInput, Settings};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/replicas",
			get(replicas_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/replicas/running",
			get(running),
		)
}

/// The heading of the copies running now.
const RUNNING: &str = "Running now";

/// The copies running now, in a card. `#replicas` is patched every 30 seconds while the tab is
/// visible. Every copy runs on the application's server.
fn running_card(server: &str, live: &Live, refresh: &str) -> Markup {
	let rows: Vec<Vec<Markup>> = live
		.rows
		.iter()
		.map(|row| {
			vec![
				html! { code class="font-mono" title=(row.name) { "Replica " (row.number) } },
				html! { (server) },
				chrome::dot(replica_list::shape(row.state), row.state.label()),
				html! { (row.restarts) },
				html! { (row.cpu.map_or_else(|| "\u{2014}".to_owned(), |c| format!("{c:.1}%"))) },
				html! { (row.mem.map_or_else(|| "\u{2014}".to_owned(), |m| fmt::decimal_size(i64::try_from(m).unwrap_or(i64::MAX)))) },
			]
		})
		.collect();
	let on_interval = format!("document.hidden || @get({})", js_string(refresh));
	let verdict = live.rollup.label();
	html! {
		div id="replicas" "data-on-interval__duration.30s"=(on_interval) {
			(card(&html! {
				(card_section(RUNNING, Some(&verdict), None))
				@if rows.is_empty() {
					(card_content(&html! {
						p class="text-sm text-muted-foreground" {
							"No replica is running yet. They appear here once a deploy has started them."
						}
					}))
				} @else {
					div class="ui-card-table" {
						(table("replicas-table", "Replicas of this application", &["Replica", "Server", "Status", "Restarts", "CPU", "Memory"], &rows))
					}
				}
			}))
		}
	}
}

/// The table of running copies alone, which the page asks for while it is open.
async fn running(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Response {
	match service::status(&s, ctx.user.id, ctx.team.id, project, app).await {
		Ok(Some(live)) => {
			let server = match podkit_core::applications::service::get(
				&s.db,
				ctx.user.id,
				ctx.team.id,
				project,
				app,
			)
			.await
			{
				Ok(found) => found.server_name,
				Err(e) => return error::action(&e),
			};
			let refresh = format!("{}/replicas/running", app_url(ctx.team.id, project, app));
			sse::patch(&running_card(&server, &live, &refresh)).into_response()
		}
		Ok(None) => StatusCode::NO_CONTENT.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn replicas_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Replicas)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let settings = service::settings(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let live = service::status(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Application);
	let lead = "Several copies of the application behind its one URL. Applies from the next deploy. \
		The first time you go from one replica to several, or turn sticky sessions on or off, \
		that deploy briefly interrupts the route.";
	let mut signals = signals(&settings.config);
	signals.insert("_error".to_owned(), json!(""));
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/settings"))
	);
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(Value::Object(signals).to_string()) {
			(saved_slot(&ctx, &base, false))
			@if can_update {
				form class="flex flex-col gap-6" "data-on:submit"=(post) {
					(card(&html! {
						(card_section("Replicas", Some(lead), None))
						(card_content(&html! { div class="flex flex-col gap-4" { (fields(&settings, &app.server_name)) } }))
					}))
					(save_bar(FIELDS))
				}
			} @else {
				(card(&html! {
					(card_section("Replicas", None, None))
					(card_content(&summary(&settings.config)))
				}))
			}
			@if let Some(live) = &live {
				(running_card(&app.server_name, live, &format!("{base}/replicas/running")))
			}
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Replicas, &content).await)
}

/// Stores what the Replicas page posted. The service authorizes and refuses what the
/// application's volumes cannot carry.
pub(super) async fn save(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	input: ReplicaInput,
) -> Response {
	let result = async {
		let parsed = input.parse()?;
		service::save(s, ctx.user.id, ctx.team.id, project, app, &parsed).await
	}
	.await;
	match result {
		Ok(()) => sse::patch(&saved_slot(ctx, &app_url(ctx.team.id, project, app), true))
			.and(sse::signals(&json!({ "_error": "" })))
			.and(toast_ok("Settings saved"))
			.and(save_bar_saved())
			.into_response(),
		Err(e) => error::action(&e),
	}
}

/// The signals the Replicas fields are bound to; its save bar watches them.
const FIELDS: &[&str] = &[
	"rp_count",
	"rp_sticky",
	"rp_surge",
	"rp_unavail",
	"rp_shared",
];

/// The initial value of every replica signal.
fn signals(config: &ReplicaConfig) -> Map<String, Value> {
	let Value::Object(map) = json!({
		"rp_count": config.replicas.to_string(),
		"rp_sticky": config.sticky,
		"rp_surge": config.max_surge.to_string(),
		"rp_unavail": config.max_unavailable.to_string(),
		"rp_shared": config.shared_volumes,
	}) else {
		return Map::new();
	};
	map
}

/// What the Replicas page sent, or `None` when the request has none of its fields.
pub(super) fn input(sig: &AppSignals) -> Option<ReplicaInput> {
	if sig.rp_count.is_empty() {
		return None;
	}
	Some(ReplicaInput {
		replicas: sig.rp_count.clone(),
		sticky: sig.rp_sticky,
		max_surge: sig.rp_surge.clone(),
		max_unavailable: sig.rp_unavail.clone(),
		shared_volumes: sig.rp_shared,
	})
}

fn number(label: &str, signal: &str, help: &str) -> Markup {
	html! {
		label class=(LABEL) {
			(label)
			input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]{1,2}" autocomplete="off"
				required enterkeyhint="next" "data-bind"=(signal);
			span class=(HELP) { (help) }
		}
	}
}

/// The fields. The rollout limits only show while there is more than one replica to roll.
fn fields(settings: &Settings, server: &str) -> Markup {
	html! {
		div class="ui-field-pair" {
			(number(
				"Replicas",
				"rp_count",
				"1 to 10.",
			))
			label class=(LABEL) {
				span class="flex items-center gap-2" { "Spread across" (soon_tag()) }
				select class=(SELECT) disabled { option { (server) " only" } }
				span class=(HELP) { "Traefik shares requests between the copies, round robin. Spreading them over servers is coming later." }
			}
		}
		div class="flex flex-col gap-4" "data-show"="Number($rp_count) > 1" {
			(switch_row("rp-sticky", "rp_sticky", "Keep a visitor on one replica (cookie)", None, false))
			@if settings.volumes > 0 {
				@let count = if settings.volumes == 1 { "1 volume".to_owned() } else { format!("{} volumes", settings.volumes) };
				(switch_row("rp-shared", "rp_shared", "This application's volumes are safe to share between replicas",
					Some(&format!("It has {count}. Replicas write the same files, so more than one is refused until you vouch for them.")), false))
			}
			p class="cn-help" { "Deploys are rolling: a new copy starts, it is waited for, then an old one goes." }
			details class="ui-disclosure" {
				summary { "Rollout" }
				div class="grid grid-cols-1 gap-4 pt-4 sm:grid-cols-2" {
					(number(
						"Extra replicas during an update",
						"rp_surge",
						"Started next to the old ones, then the old ones go.",
					))
					(number(
						"Replicas that may be down",
						"rp_unavail",
						"Used when the extra is 0: old replicas stop first.",
					))
				}
			}
		}
	}
}

/// The settings as text, for someone who may not change them.
fn summary(config: &ReplicaConfig) -> Markup {
	html! {
		@if config.is_scaled() {
			dl class="grid grid-cols-1 gap-x-6 gap-y-4 text-sm sm:grid-cols-3" {
				div class="flex flex-col gap-1" {
					dt class="text-muted-foreground" { "Replicas" }
					dd class="font-medium" { (config.replicas) }
				}
				div class="flex flex-col gap-1" {
					dt class="text-muted-foreground" { "Sticky sessions" }
					dd class="font-medium" { @if config.sticky { "On" } @else { "Off" } }
				}
				div class="flex flex-col gap-1" {
					dt class="text-muted-foreground" { "Update" }
					dd class="font-medium" {
						@if config.max_surge > 0 { (config.max_surge) " extra at a time" }
						@else { (config.max_unavailable) " down at a time" }
					}
				}
			}
		} @else {
			p class="text-sm text-muted-foreground" { "One container runs the application." }
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sig(count: &str) -> AppSignals {
		AppSignals {
			rp_count: count.to_owned(),
			rp_surge: "1".to_owned(),
			rp_unavail: "0".to_owned(),
			..AppSignals::default()
		}
	}

	#[test]
	fn replicas_signals_cover_every_field_the_save_bar_watches() {
		let map = signals(&ReplicaConfig::default());
		for field in FIELDS {
			assert!(map.contains_key(*field), "{field}");
		}
		assert_eq!(map.len(), FIELDS.len());
		assert_eq!(map["rp_count"], "1");
		assert_eq!(map["rp_sticky"], false);
	}

	#[test]
	fn replicas_form_an_old_page_changes_nothing_and_bad_numbers_are_refused() {
		assert!(input(&AppSignals::default()).is_none());
		let ok = input(&sig("3")).unwrap().parse().unwrap();
		assert_eq!(ok.replicas, 3);
		assert!(input(&sig("0")).unwrap().parse().is_err());
		assert!(input(&sig("11")).unwrap().parse().is_err());
		assert!(input(&sig("abc")).unwrap().parse().is_err());
		let mut stuck = sig("3");
		stuck.rp_surge = "0".to_owned();
		assert!(input(&stuck).unwrap().parse().is_err());
	}

	#[test]
	fn replicas_fields_offer_the_shared_volume_vouch_only_with_volumes() {
		let none = fields(
			&Settings {
				config: ReplicaConfig::default(),
				volumes: 0,
			},
			"local",
		)
		.into_string();
		assert!(!none.contains("rp_shared"), "{none}");
		let some = fields(
			&Settings {
				config: ReplicaConfig::default(),
				volumes: 2,
			},
			"local",
		)
		.into_string();
		assert!(some.contains("data-bind=\"rp_shared\""), "{some}");
		assert!(some.contains("2 volumes"), "{some}");
		assert!(!some.contains("type=\"number\""), "{some}");
	}
}
