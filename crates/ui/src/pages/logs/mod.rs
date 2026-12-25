//! Logs: the team's stored container logs, searched across deploys, and how long they are kept
//! and where they are forwarded. Also the tabs Logs shares with Uptime and Scheduled jobs.
//!
//! One page per team. The search ([`history`]) is a GET form, so a search is a link. The
//! retention and forwarding form ends in the save bar, like every settings form. The page
//! calls `log_search::service` for everything: it asks the agents, scopes to the team and
//! authorizes. The header of the forwarding endpoint is write-only: the page says whether one
//! is saved and never shows it.

pub mod history;

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use self::history::{Panel, Params};
use crate::components::{
	BannerKind, CHECKBOX, INPUT, LABEL, Size, TabItem, Tone, Variant, button_class, card,
	card_content, card_section, empty_state, icon, later_controls, later_notice, notice, save_bar,
	save_bar_saved, soon_tag, tabs,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::sse::{self, js_string};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::TeamId;
use podkit_core::log_search::service::{self, SettingsInput};
use podkit_core::log_search::{MAX_RETENTION_DAYS, MIN_MAX_MB, Settings, sync};
use podkit_core::state::AppState;

const HELP: &str = "text-xs font-normal text-muted-foreground";
use crate::{error, shell};

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/logs", get(page).post(save))
		.route("/teams/{team_id}/logs/stream", get(history::stream))
}

pub fn url(team: TeamId) -> String {
	format!("/teams/{team}/logs")
}

/// The three pages of what the team watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Monitoring {
	Logs,
	Uptime,
	Jobs,
}

/// Their tabs, without the pages the role may not read.
pub(crate) fn monitoring_tabs(ctx: &TeamCtx, current: Monitoring) -> Markup {
	let team = ctx.team.id;
	let pages: Vec<_> = [
		(Monitoring::Logs, Resource::Logs, "Logs", url(team)),
		(
			Monitoring::Uptime,
			Resource::Uptime,
			"Uptime",
			format!("/teams/{team}/uptime"),
		),
		(
			Monitoring::Jobs,
			Resource::Cron,
			"Scheduled jobs",
			format!("/teams/{team}/cron"),
		),
	]
	.into_iter()
	.filter(|(_, resource, ..)| ctx.perms.can(Action::Read, *resource))
	.collect();
	let items: Vec<TabItem<'_>> = pages
		.iter()
		.map(|(page, _, label, href)| TabItem {
			label,
			href,
			current: *page == current,
		})
		.collect();
	tabs("Monitoring sections", &items)
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(params): Query<Params>,
) -> Result<Markup, Response> {
	let sources = service::sources(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let settings = service::settings(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_edit = ctx.perms.can(Action::Update, Resource::Logs);
	let withheld = sync::withheld(&s.db, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let panel = Panel {
		team: ctx.team.id,
		action: url(ctx.team.id),
		keep: Vec::new(),
		fixed: None,
		sources: &sources,
	};
	let tails = params.tails();
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Logs" }
					p class="ui-lede" {
						"What your containers printed, searchable across deploys. Kept up to "
						(settings.retention_days) " days. Times are UTC."
					}
				}
				@if !sources.is_empty() {
					div class="ui-page-actions" {
						// Alerts on log lines are designed and have no backend.
						(later_controls("log-alert", &html! {
							button type="button" class=(button_class(Variant::Outline, Size::Md)) { (icon("bell")) "Create alert" (soon_tag()) }
						}))
						a href=(params.tail_toggled(&url(ctx.team.id)))
							class=(button_class(if tails { Variant::Outline } else { Variant::Default }, Size::Md)) {
							(icon(if tails { "square" } else { "play" }))
							(if tails { "Stop live tail" } else { "Live tail" })
						}
					}
				}
			}
			(monitoring_tabs(&ctx, Monitoring::Logs))
			@if sources.is_empty() {
				(empty_state(
					"scroll-text",
					"Nothing to search yet.",
					Some("Logs are stored for the applications, databases, models and stacks of this team once they run."),
					None,
				))
			} @else {
				(history::panel(&panel, &params))
				(later_notice("A chart of lines over time, with errors marked, above the results.", None))
			}
			(settings_card(ctx.team.id, &settings, can_edit, &withheld))
		}
	};
	Ok(app_page(&ctx, "Logs", &[("Logs", None)], &body))
}

const FIELDS: [&str; 8] = [
	"retention_days",
	"max_mb",
	"request_max_mb",
	"export_kind",
	"export_url",
	"export_tenant",
	"export_authorization",
	"clear_authorization",
];

fn kind_choice(value: &str, label: &str) -> Markup {
	html! {
		label class="flex items-center gap-2 text-sm font-normal" {
			input type="radio" name="export_kind" value=(value) "data-bind:export_kind";
			(label)
		}
	}
}

/// Says which servers hold the team's lines back, under the forwarding setting.
fn withheld_notice(servers: &[String]) -> Markup {
	if servers.is_empty() {
		return html! {};
	}
	notice(
		BannerKind::Warning,
		&html! {
			"Not forwarded from " (servers.join(", ")) ": the agent there is older and another team uses the same host, so it cannot keep the teams' lines apart. Update podkit-agent there."
		},
		None,
	)
}

fn settings_card(team: TeamId, settings: &Settings, can_edit: bool, withheld: &[String]) -> Markup {
	let export = settings.export.as_ref();
	if !can_edit {
		return card(&html! {
			(card_section("Retention and forwarding", None, None))
			(card_content(&html! {
				p class="text-sm" {
					"Lines are kept for " (settings.retention_days) " days or " (settings.max_mb) " MB per server, whichever comes first."
				}
				@if let Some(export) = export {
					p class="mt-2 text-sm" { "Forwarded to " (export.kind.label()) "." }
				}
				(withheld_notice(withheld))
				p class="mt-2 text-sm text-muted-foreground" { "Only people who can update logs may change this." }
			}))
		});
	}
	// Never the header itself: whether one is saved, and nothing else.
	let signals = json!({
		"retention_days": settings.retention_days,
		"max_mb": settings.max_mb,
		"request_max_mb": settings.request_max_mb,
		"export_kind": export.map_or("", |e| e.kind.as_str()),
		"export_url": export.map_or("", |e| e.url.as_str()),
		"export_tenant": export.and_then(|e| e.tenant.as_deref()).unwrap_or(""),
		"export_authorization": "",
		"clear_authorization": false,
		"_error": "",
	});
	let has_header = export.is_some_and(|e| e.has_authorization);
	let post = format!("evt.preventDefault(); @post({})", js_string(&url(team)));
	card(&html! {
		(card_section("Retention and forwarding", Some("Applies to every server of the team. Whichever limit is reached first deletes the oldest lines."), None))
		(card_content(&html! {
			form class="flex flex-col gap-4" data-signals=(signals.to_string()) "data-on:submit"=(post) {
				div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
					label class=(LABEL) {
						"Keep lines for (days)"
						input class=(INPUT) type="number" inputmode="numeric" required min="1" max=(MAX_RETENTION_DAYS)
							"data-bind:retention_days";
					}
					label class=(LABEL) {
						"Size cap per server (MB)"
						input class=(INPUT) type="number" inputmode="numeric" required min=(MIN_MAX_MB) "data-bind:max_mb";
						span class=(HELP) { "1024 MB is 1 GB." }
					}
					label class=(LABEL) {
						"Request log cap per server (MB)"
						input class=(INPUT) type="number" inputmode="numeric" required min=(MIN_MAX_MB) "data-bind:request_max_mb";
						span class=(HELP) { "For applications that record requests." }
					}
				}
				fieldset class="m-0 flex min-w-0 flex-col gap-2 border-0 p-0" {
					legend class="mb-2 text-sm font-medium" { "Forward every line to" }
					div class="flex flex-wrap gap-x-6 gap-y-2" {
						(kind_choice("", "Nowhere"))
						(kind_choice("loki", "Loki"))
						(kind_choice("otlp", "OpenTelemetry (OTLP/HTTP)"))
					}
					(withheld_notice(withheld))
					span class=(HELP) {
						"Best effort: when the backend is slow or down, lines are dropped from the queue, never held back. They stay stored and searchable here."
					}
				}
				div class="flex flex-col gap-4" "data-show"="$export_kind !== ''" {
					label class=(LABEL) {
						"Address"
						input class={ (INPUT) " font-mono" } type="url" maxlength="500" autocomplete="off" autocapitalize="none"
							autocorrect="off" spellcheck="false" placeholder="https://loki.example.com/loki/api/v1/push"
							"data-bind:export_url";
						span class=(HELP) {
							"Loki: the push endpoint, /loki/api/v1/push. OTLP: the collector, /v1/logs."
						}
					}
					label class=(LABEL) "data-show"="$export_kind === 'loki'" {
						"Tenant (X-Scope-OrgID)"
						input class=(INPUT) type="text" maxlength="200" autocomplete="off" autocapitalize="none"
							autocorrect="off" spellcheck="false" "data-bind:export_tenant";
						span class=(HELP) { "Leave empty for a Loki without multi-tenancy." }
					}
					label class=(LABEL) {
						"Authorization header"
						input class={ (INPUT) " font-mono" } type="password" maxlength="2000" autocomplete="off"
							autocapitalize="none" autocorrect="off" spellcheck="false"
							placeholder=(if has_header { "Saved. Type a new value to replace it." } else { "Bearer …  or  Basic …" })
							"data-bind:export_authorization";
						span class=(HELP) { "Sent as the Authorization header. Write-only: it is never shown again." }
					}
					@if has_header {
						div class="ui-check" {
							input id="logs-clear-auth" type="checkbox" class=(CHECKBOX) "data-bind:clear_authorization";
							label for="logs-clear-auth" class="cursor-pointer" { "Forget the saved header" }
						}
					}
				}
				(save_bar(&FIELDS))
			}
		}))
	})
}

/// What the form sends.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	retention_days: i32,
	max_mb: i32,
	request_max_mb: Option<i32>,
	export_kind: String,
	export_url: String,
	export_tenant: String,
	export_authorization: String,
	clear_authorization: bool,
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: tower_cookies::Cookies,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let input = SettingsInput {
		retention_days: sig.retention_days,
		max_mb: sig.max_mb,
		request_max_mb: sig.request_max_mb,
		export_kind: sig.export_kind,
		export_url: sig.export_url,
		export_tenant: sig.export_tenant,
		export_authorization: sig.export_authorization,
		clear_authorization: sig.clear_authorization,
	};
	let had_header = service::settings(&s.db, ctx.user.id, ctx.team.id)
		.await
		.ok()
		.and_then(|before| before.export)
		.is_some_and(|e| e.has_authorization);
	match service::update_settings(&s, ctx.user.id, ctx.team.id, &input).await {
		Ok(after) => {
			let dropped = had_header
				&& !input.clear_authorization
				&& after.export.as_ref().is_some_and(|e| !e.has_authorization);
			if dropped {
				shell::flash(
					&cookies,
					Tone::Warning,
					"Log settings saved. The saved authorization header was removed because the address changed; type it again to keep sending it there.",
				);
			} else {
				shell::flash(&cookies, Tone::Success, "Log settings saved.");
			}
			sse::signals(
				&json!({ "_error": "", "export_authorization": "", "clear_authorization": false }),
			)
			.and(save_bar_saved())
			.and(sse::redirect(&url(ctx.team.id)))
			.into_response()
		}
		Err(e) => error::action(&e),
	}
}
