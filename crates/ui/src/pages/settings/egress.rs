//! Settings → Usage & limits → Outbound limits: what the containers of limited teams may not
//! reach, and, per server, whether the server enforces it. Shown to the instance administrator
//! only; the core service refuses anyone else, so a forged request changes nothing.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde_json::{Value, json};
use tower_cookies::Cookies;

use crate::components::{
	INPUT, LABEL, SELECT, Size, Tone, Variant, badge, button_class, card, card_content,
	card_heading, icon, save_bar_in, save_bar_saved_in, table,
};
use crate::extract::TeamCtx;
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::egress::routes::ServerView;
use podkit_core::egress::{self, Change, Enforcement, Settings};
use podkit_core::error::ServerError;
use podkit_core::ids::TeamId;
use podkit_core::state::AppState;

const FIELDS: [&str; 6] = [
	"e_enabled",
	"e_enforcement",
	"e_ports",
	"e_cidrs",
	"e_max",
	"e_rate",
];

fn url(team: TeamId, tail: &str) -> String {
	format!("/teams/{team}/settings/usage/egress{tail}")
}

/// What the page shows: the policy, every server's state and the exempt teams.
pub struct View {
	settings: Settings,
	servers: Vec<ServerView>,
	exempt: Vec<(i64, String)>,
}

/// Loads [`View`].
///
/// # Errors
/// Database failures only.
pub async fn load(s: &AppState) -> Result<View, ServerError> {
	Ok(View {
		settings: egress::load(&s.db).await?,
		servers: egress::routes::servers(&s.db).await?,
		exempt: egress::exempt_teams(&s.db).await?.into_iter().collect(),
	})
}

fn state_badge(state: &str) -> Markup {
	match state {
		"enforced" => badge(Tone::Success, "Enforced"),
		"not_enforced" => badge(Tone::Danger, "Not enforced"),
		"idle" => badge(Tone::Neutral, "Nothing limited here"),
		_ => badge(Tone::Warning, "Unknown"),
	}
}

fn servers_table(servers: &[ServerView]) -> Markup {
	let rows: Vec<Vec<Markup>> = servers
		.iter()
		.map(|server| {
			vec![
				html! { (server.name) },
				state_badge(server.state),
				html! { (server.backend.as_deref().unwrap_or("none")) },
				html! { (server.reason.as_deref().unwrap_or("")) },
				html! { @if server.containers.is_empty() { "none" } @else { (server.containers.join(", ")) } },
				html! { "not covered" },
			]
		})
		.collect();
	table(
		"egress-servers",
		"Outbound limits per server",
		&[
			"Server",
			"State",
			"How",
			"Why not",
			"Limited containers",
			"Builds",
		],
		&rows,
	)
}

/// The card with the policy, the server states and the exemptions.
pub fn card_of(team: TeamId, view: &View) -> Markup {
	let s = &view.settings;
	let signals = json!({
		"e_enabled": s.enabled,
		"e_enforcement": if s.enforcement == Enforcement::Required { "required" } else { "best_effort" },
		"e_ports": s.rules.blocked_ports.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "),
		"e_cidrs": s.rules.blocked_cidrs.join("\n"),
		"e_max": s.rules.max_connections.to_string(),
		"e_rate": s.rules.new_per_second.to_string(),
		"e_team": "",
		"_egress_error": "",
	});
	card(&html! {
		(card_heading(
			"Outbound limits for limited teams",
			Some("Containers of a team with a CPU or memory limit may not reach the ports and address ranges below, and may not open more connections than the ceilings. Only you, as the instance administrator, see this."),
		))
		(card_content(&html! {
			div class="flex flex-col gap-6" {
				div class="flex flex-col gap-2" {
					h3 class="text-sm font-medium" { "Servers" }
					p class="text-sm text-muted-foreground" {
						"Each server's agent says whether it applies the limits. Rootless Podman needs "
						code { "nft" } " and " code { "podman" } " on the agent's path; rootful Podman needs the agent to run as root. "
						"Builds of limited teams are not covered. A change here reaches the servers within half a minute and a team's containers when the team next deploys them."
					}
					(servers_table(&view.servers))
				}
				form class="flex flex-col gap-4" data-signals=(signals.to_string())
					"data-on:submit"={ "evt.preventDefault(); @post(" (js_string(&url(team, ""))) ")" } {
					div class="ui-check-row" {
						input id="e-enabled" type="checkbox" switch role="switch" class="ui-switch" "data-bind:e_enabled";
						div {
							label for="e-enabled" class="ui-check-title" { "Limit the containers of limited teams" }
							small { "Off: no container is limited. Your own teams and teams without limits are never limited." }
						}
					}
					div class="ui-field-group" {
						label for="e-enforcement" class=(LABEL) { "When a server cannot apply the limits" }
						div class="ui-select-wrap" {
							select id="e-enforcement" class=(SELECT) "data-bind:e_enforcement" {
								button { selectedcontent {} }
								option value="required" { "Refuse to start the containers of limited teams" }
								option value="best_effort" { "Start them and show the server as not enforced" }
							}
							(icon("chevron-down"))
						}
					}
					label class=(LABEL) {
						"Blocked ports (TCP and UDP, separated by commas)"
						input class=(INPUT) type="text" autocomplete="off" spellcheck="false" "data-bind:e_ports";
						span class="ui-hint" { "Port lists are best effort: a miner or a mail relay can use 443." }
					}
					label class=(LABEL) {
						"Blocked address ranges (one per line)"
						textarea class="ui-field ui-textarea font-mono text-sm" rows="8" spellcheck="false" "data-bind:e_cidrs" {}
						span class="ui-hint" { "Networks of this server's own containers stay reachable whatever is listed." }
					}
					label class=(LABEL) {
						"Most simultaneous connections per container (0 for no limit)"
						input class=(INPUT) type="text" inputmode="numeric" autocomplete="off" "data-bind:e_max";
					}
					label class=(LABEL) {
						"Most new connections per second per container (0 for no limit)"
						input class=(INPUT) type="text" inputmode="numeric" autocomplete="off" "data-bind:e_rate";
					}
					(save_bar_in("egress", &FIELDS))
				}
				div class="flex flex-col gap-2" {
					h3 class="text-sm font-medium" { "Exempt teams" }
					p class="text-sm text-muted-foreground" {
						"A team here is not limited even with a CPU or memory limit, from its next deploy."
					}
					@for (id, name) in &view.exempt {
						div class="flex items-center gap-3" {
							span class="text-sm" { (name) " (" (id) ")" }
							button type="button" class=(button_class(Variant::Outline, Size::Sm))
								"data-on:click"={ "@post(" (js_string(&url(team, &format!("/exempt/{id}/remove")))) ")" } { "Remove" }
						}
					}
					div class="flex items-end gap-3" {
						label class=(LABEL) {
							"Team id"
							input class=(INPUT) type="text" inputmode="numeric" autocomplete="off" "data-bind:e_team";
						}
						button type="button" class=(button_class(Variant::Outline, Size::Md))
							"data-on:click"={ "@post(" (js_string(&url(team, "/exempt"))) ")" } { "Exempt" }
					}
				}
			}
		}))
	})
}

fn text_of(sig: &HashMap<String, Value>, key: &str) -> String {
	match sig.get(key) {
		Some(Value::String(s)) => s.clone(),
		Some(Value::Number(n)) => n.to_string(),
		_ => String::new(),
	}
}

fn number(sig: &HashMap<String, Value>, key: &str, what: &str) -> Result<u32, ServerError> {
	text_of(sig, key)
		.trim()
		.parse()
		.map_err(|_| ServerError::Validation(format!("{what} must be a whole number.")))
}

fn words(raw: &str) -> impl Iterator<Item = &str> {
	raw.split([',', '\n', ' ', '\t', '\r'])
		.filter(|w| !w.is_empty())
}

/// The change a submitted form means.
fn change_of(sig: &HashMap<String, Value>) -> Result<Change, ServerError> {
	let ports = words(&text_of(sig, "e_ports"))
		.map(|p| {
			p.parse::<u16>()
				.map_err(|_| ServerError::Validation(format!("{p:?} is not a port.")))
		})
		.collect::<Result<Vec<_>, _>>()?;
	let cidrs = words(&text_of(sig, "e_cidrs")).map(str::to_owned).collect();
	let enforcement = match text_of(sig, "e_enforcement").as_str() {
		"required" => Enforcement::Required,
		"best_effort" => Enforcement::BestEffort,
		other => {
			return Err(ServerError::Validation(format!(
				"{other:?} is not a policy for servers that cannot apply the limits."
			)));
		}
	};
	Ok(Change {
		enabled: Some(matches!(sig.get("e_enabled"), Some(Value::Bool(true)))),
		enforcement: Some(enforcement),
		blocked_ports: Some(ports),
		blocked_cidrs: Some(cidrs),
		max_connections: Some(number(sig, "e_max", "The connection ceiling")?),
		new_per_second: Some(number(sig, "e_rate", "The new-connection rate")?),
	})
}

/// The save bar shows the error, but it is hidden while the fields are unchanged, as they are
/// when a team is exempted: the toast says it either way.
fn refused(e: &ServerError) -> Response {
	let message = error::message(e);
	sse::signals(&json!({ "_egress_error": message }))
		.and(sse::toast_error(&message))
		.into_response()
}

fn saved(cookies: &Cookies, team: TeamId) -> Response {
	shell::flash(cookies, Tone::Success, "Outbound limits saved.");
	sse::signals(&json!({ "_egress_error": "" }))
		.and(save_bar_saved_in("egress"))
		.and(sse::redirect(&format!("/teams/{team}/settings/usage")))
		.into_response()
}

pub async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let change = match change_of(&sig) {
		Ok(c) => c,
		Err(e) => return refused(&e),
	};
	match egress::save(&s, ctx.user.id, change).await {
		Ok(_) => saved(&cookies, ctx.team.id),
		Err(e) => refused(&e),
	}
}

pub async fn exempt(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let Ok(team) = text_of(&sig, "e_team").trim().parse::<i64>() else {
		return refused(&ServerError::Validation(
			"A team id is a number.".to_owned(),
		));
	};
	match egress::set_exempt(&s, ctx.user.id, TeamId(team), true).await {
		Ok(()) => saved(&cookies, ctx.team.id),
		Err(e) => refused(&e),
	}
}

pub async fn unexempt(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, team)): Path<(TeamId, TeamId)>,
) -> Response {
	match egress::set_exempt(&s, ctx.user.id, team, false).await {
		Ok(()) => saved(&cookies, ctx.team.id),
		Err(e) => refused(&e),
	}
}
