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
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::{Checkbox, Segmented};
use chadcn_components::field::{Input, InputKind, PasswordField};
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use self::history::{Panel, Params};
use crate::act;
use crate::components::{
	BannerKind, TabItem, Tone, empty_state, glyph, later_controls, later_notice, notice, save_bar,
	save_bar_saved, soon_tag, tabs,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::sse;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::TeamId;
use podkit_core::log_search::service::{self, SettingsInput};
use podkit_core::log_search::{MAX_RETENTION_DAYS, MIN_MAX_MB, Settings, sync};
use podkit_core::state::AppState;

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
							(Button::new("Create alert")
								.icon(glyph("bell"))
								.trailing(soon_tag()))
						}))
						(tail_link(&params.tail_toggled(&url(ctx.team.id)), tails))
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

/// The head's switch of the live tail: a link, so it works without script.
fn tail_link(href: &str, tails: bool) -> Markup {
	let (label, mark) = if tails {
		("Stop live tail", "square")
	} else {
		("Live tail", "play")
	};
	let link = Button::link(label, href).icon(glyph(mark));
	if tails {
		link.render()
	} else {
		link.variant(Variant::Primary).render()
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

fn number_field<'a>(label: &'a str, name: &'static str) -> Input<'a> {
	Input::new(Label(label), name)
		.kind(InputKind::Number)
		.required()
		.attr("inputmode", "numeric")
		.attr("data-bind", name)
}

/// Text a machine reads: nothing corrected, capitalised or suggested.
fn typed<'a>(label: &'a str, name: &'static str) -> Input<'a> {
	Input::new(Label(label), name)
		.autocomplete("off")
		.attr("autocapitalize", "none")
		.attr("autocorrect", "off")
		.attr("spellcheck", "false")
		.attr("data-bind", name)
}

/// Where every line is also sent, if anywhere.
fn forward_fields(settings: &Settings, withheld: &[String]) -> Markup {
	let export = settings.export.as_ref();
	let has_header = export.is_some_and(|e| e.has_authorization);
	let kind = export.map_or("", |e| e.kind.as_str());
	let header_hint = if has_header {
		"Saved. Type a new value to replace it."
	} else {
		"Bearer …  or  Basic …"
	};
	html! {
		(Segmented::new(Label("Forward every line to"), "export_kind")
			.option("", "Nowhere")
			.option("loki", "Loki")
			.option("otlp", "OpenTelemetry (OTLP/HTTP)")
			.selected(kind)
			.help("Best effort: when the backend is slow or down, lines are dropped from the queue, never held back. They stay stored and searchable here.")
			.flag("data-bind:export_kind"))
		(withheld_notice(withheld))
		div class="flex flex-col gap-4" "data-show"="$export_kind !== ''" {
			(typed("Address", "export_url")
				.kind(InputKind::Url)
				.placeholder("https://loki.example.com/loki/api/v1/push")
				.help("Loki: the push endpoint, /loki/api/v1/push. OTLP: the collector, /v1/logs.")
				.class("font-mono")
				.attr("maxlength", 500))
			div "data-show"="$export_kind === 'loki'" {
				(typed("Tenant (X-Scope-OrgID)", "export_tenant")
					.help("Leave empty for a Loki without multi-tenancy.")
					.attr("maxlength", 200))
			}
			(PasswordField::new(Label("Authorization header"), "export_authorization")
				.new_password()
				.help("Sent as the Authorization header. Write-only: it is never shown again.")
				.class("font-mono")
				.attr("maxlength", 2000)
				.attr("autocapitalize", "none")
				.attr("autocorrect", "off")
				.attr("spellcheck", "false")
				.attr("placeholder", header_hint)
				.flag("data-bind:export_authorization"))
			@if has_header {
				(Checkbox::new(Label("Forget the saved header"), "clear_authorization")
					.id("logs-clear-auth")
					.flag("data-bind:clear_authorization"))
			}
		}
	}
}

fn settings_card(team: TeamId, settings: &Settings, can_edit: bool, withheld: &[String]) -> Markup {
	let export = settings.export.as_ref();
	let card = Card::new().flush().title("Retention and forwarding");
	if !can_edit {
		return card
			.body(html! {
				p class="text-sm" {
					"Lines are kept for " (settings.retention_days) " days or " (settings.max_mb) " MB per server, whichever comes first."
				}
				@if let Some(export) = export {
					p class="mt-2 text-sm" { "Forwarded to " (export.kind.label()) "." }
				}
				(withheld_notice(withheld))
				p class="mt-2 text-sm text-muted-foreground" { "Only people who can update logs may change this." }
			})
			.render();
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
	let form = html! {
		form class="flex flex-col gap-4" data-signals=(signals.to_string()) method="post" "data-on:submit"=(act::submit(&url(team))) {
			div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
				(number_field("Keep lines for (days)", "retention_days")
					.attr("min", 1)
					.attr("max", MAX_RETENTION_DAYS))
				(number_field("Size cap per server (MB)", "max_mb")
					.help("1024 MB is 1 GB.")
					.attr("min", MIN_MAX_MB))
				(number_field("Request log cap per server (MB)", "request_max_mb")
					.help("For applications that record requests.")
					.attr("min", MIN_MAX_MB))
			}
			(forward_fields(settings, withheld))
			(save_bar(&FIELDS))
		}
	};
	card.description(
		"Applies to every server of the team. Whichever limit is reached first deletes the oldest lines.",
	)
	.body(form)
	.render()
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
