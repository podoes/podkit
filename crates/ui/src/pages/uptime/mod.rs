//! Uptime: the team's checks with their state and the last 90 days, the incidents, who is told,
//! the settings of the public status page and the dialog for a new check. One check's page is
//! [`detail`]; the public page is [`status`].
//!
//! Handlers here call `uptime::service`, which authorizes and scopes: another team's check
//! is a 404 here as in the API. A check's address is shown to the team and nowhere else.

mod detail;
mod form;
pub mod status;
#[cfg(test)]
mod tests;

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::Input;
use chadcn_components::icon as icons;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use crate::components::{
	Tone, badge, empty_state, glyph, icon, percent_text, save_bar_in, save_bar_saved, table,
	uptime_strip,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::logs::{Monitoring, monitoring_tabs};
use crate::pages::projects::cards::relative_time;
use crate::{act, error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::TeamId;
use podkit_core::notifications::EventKind;
use podkit_core::notifications::channel::Channel;
use podkit_core::notifications::service::{self as notifications, Rule};
use podkit_core::state::AppState;
use podkit_core::uptime::service::{self, Incident, STATUS_DAYS, TeamIncident};
use podkit_core::uptime::{
	Check, DOWN_AFTER, DayStat, Kind, State as CheckState, runner, uptime_percent,
};

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/uptime", get(list_page).post(create))
		.route("/teams/{team_id}/uptime/status", post(save_status))
		.merge(detail::router())
		.merge(status::router())
}

fn list_url(team: TeamId) -> String {
	format!("/teams/{team}/uptime")
}

/// `Up`, `Down` or `Checking`: a shape and the word, never colour alone.
pub fn state_badge(state: CheckState) -> Markup {
	let (key, word) = match state {
		CheckState::Up => ("running", "Up"),
		CheckState::Down => ("failed", "Down"),
		CheckState::Unknown => ("pending", "Checking"),
	};
	crate::components::keyed_mark(key, word)
}

/// The warning on a check that takes any certificate: text, so it never rests on color.
pub fn tls_skip_badge() -> Markup {
	html! {
		span title="This check does not verify the server's certificate." {
			(badge(Tone::Warning, "Certificate not verified"))
		}
	}
}

/// What a check asks and what it wants back.
fn asks(check: &Check) -> Markup {
	html! {
		@if check.kind() == Kind::Tcp { "TCP " }
		span class="ui-mono" { (check.target()) }
		@if check.kind() == Kind::Http {
			" \u{b7} "
			@if check.expected_status == 0 { "any answer below 400" } @else { (check.expected_status) " expected" }
			@if let Some(keyword) = &check.keyword { " \u{b7} keyword " (keyword) }
		}
		" \u{b7} every " (check.interval_secs) " s"
	}
}

fn check_card(team: TeamId, check: &Check, days: &[DayStat], now: OffsetDateTime) -> Markup {
	let href = format!("{}/{}", list_url(team), check.id);
	let state = check.state();
	let percent = uptime_percent(days).map(percent_text);
	let label = match &percent {
		Some(p) => format!("{}, last {STATUS_DAYS} days: {p} up", check.name),
		None => format!("{}, last {STATUS_DAYS} days: no data yet", check.name),
	};
	let mut card = Card::new().flush().class("ui-up");
	if state == CheckState::Down {
		card = card.flag("data-down");
	}
	let body = html! {
			div class="ui-up-head" {
				(state_badge(state))
				div class="ui-up-id" {
					h2 class="ui-up-name" {
						a href=(href) { (check.name) }
						@if !check.enabled { (badge(Tone::Neutral, "Paused")) }
						@if check.status_visible { (badge(Tone::Neutral, "On the status page")) }
						@if check.tls_skip_verify { (tls_skip_badge()) }
					}
					p class="ui-up-sub" {
						(asks(check))
						@if let Some(at) = check.last_checked_at { " \u{b7} checked " (relative_time(at, now)) }
					}
					@if let Some(error) = check.last_error.as_deref().filter(|_| state != CheckState::Up) {
						p class="ui-up-error" { (error) }
					}
				}
				dl class="ui-up-figures" {
					div {
						dt { (STATUS_DAYS) " days" }
						dd { (percent.as_deref().unwrap_or("\u{2014}")) }
					}
					div {
						dt { "Response" }
						dd {
							@match check.last_latency_ms {
								Some(ms) => { (ms) " ms" },
								None if state == CheckState::Down => "no answer",
								None => "\u{2014}",
							}
						}
					}
				}
			}
			(uptime_strip(days, STATUS_DAYS, now.date(), &label))
	};
	html! { li { (card.body(body)) } }
}

fn incidents_card(team: TeamId, incidents: &[TeamIncident], now: OffsetDateTime) -> Markup {
	let rows: Vec<Vec<Markup>> = incidents
		.iter()
		.map(|i| {
			let Incident {
				started_at,
				ended_at,
				error,
			} = &i.incident;
			vec![
				html! {
					@if ended_at.is_none() { (state_badge(CheckState::Down)) }
					@else { span class="ui-up-resolved" { (icon("check")) "Resolved" } }
				},
				html! {
					a class="ui-link" href={ (list_url(team)) "/" (i.check_id) } { (i.check_name) }
					p class="cn-help" { "Down " (relative_time(*started_at, now)) }
				},
				html! { (error.as_deref().unwrap_or("\u{2014}")) },
				html! {
					span class="whitespace-nowrap" {
						(runner::span(ended_at.unwrap_or(now) - *started_at))
						@if ended_at.is_none() { ", ongoing" }
					}
				},
			]
		})
		.collect();
	let card = Card::new().flush().title("Incidents");
	if rows.is_empty() {
		card.body(html! {
			p class="text-sm text-muted-foreground" { "No incidents. A check goes down after " (DOWN_AFTER) " failed runs in a row." }
		})
	} else {
		card.body(table("uptime-incidents", "Incidents", &["Status", "Incident", "Cause", "Lasted"], &rows))
	}
	.render()
}

/// Whether a channel hears about a check going down, by the rules as they are.
fn alert_state(channel: &Channel, rules: &[Rule]) -> &'static str {
	let mut sends = rules
		.iter()
		.filter(|r| {
			channel.enabled
				&& r.enabled
				&& r.channel_ids.contains(&channel.id.0)
				&& r.kinds.iter().any(|k| k == EventKind::UptimeDown.as_str())
		})
		.peekable();
	if sends.peek().is_none() {
		"Off"
	} else if sends.any(|r| r.project_id.is_none()) {
		"On"
	} else {
		"Some projects"
	}
}

fn alerts_card(team: TeamId, channels: &[Channel], rules: &[Rule]) -> Markup {
	let settings = Button::link(
		"Notifications",
		&format!("/teams/{team}/settings/notifications"),
	)
	.size(Size::Small)
	.render();
	Card::new()
		.flush()
		.title("Alerts go to")
		.action(settings)
		.body(html! {
			@if channels.is_empty() {
				p class="text-sm text-muted-foreground" { "No channel yet. A check that goes down still shows in the bell." }
			} @else {
				ul class="ui-up-alerts" {
					@for channel in channels {
						@let state = alert_state(channel, rules);
						li {
							div {
								strong { (channel.name) }
								p { (channel.kind.label()) " \u{b7} " (channel.hint) }
							}
							span data-on[state != "Off"] { (state) }
						}
					}
				}
			}
		})
		.render()
}

const ADD_DIALOG: Id<'static> = Id::new("new-check-dialog");

/// The signals of the status page form; its save bar watches them.
pub(super) const STATUS_FIELDS: &[&str] = &["publish", "title", "auto_checks"];

fn status_card(team: TeamId, page: &service::StatusPage, auto: bool, can_edit: bool) -> Markup {
	let post = act::submit(&format!("{}/status", list_url(team)));
	let path = format!("/status/{}", page.slug);
	let checkbox = |label: &'static str, id: &'static str, signal: &'static str| {
		Checkbox::new(Label(label), signal)
			.id(id)
			.disabled(!can_edit)
			.attr("data-bind", signal)
	};
	let body = html! {
		(checkbox("Publish the status page", "status-publish", "publish"))
		@if page.enabled {
			p class="text-sm" { "Live at " a href=(path) class="ui-mono" { (path) } }
		}
		(Input::new(Label("Title"), "title")
			.id("status-title")
			.autocomplete("off")
			.placeholder("The team's name")
			.disabled(!can_edit)
			.attr("maxlength", 60)
			.flag("data-bind:title"))
		(checkbox("Make a check for every application domain", "status-auto", "auto_checks"))
		@if !auto {
			p class="text-sm text-muted-foreground" { "Automatic checks are off. The ones that exist stay until you delete them." }
		}
	};
	html! {
		form id="uptime-status" class="flex flex-col gap-6" method="post" "data-on:submit"=(post) {
			(Card::new()
				.flush()
				.title("Status page")
				.description("A light public page for the checks you pick, with no address in it. Anyone with the link can read it.")
				.body(body))
			@if can_edit { (save_bar_in("status", STATUS_FIELDS)) }
		}
	}
}

fn add_dialog(team: TeamId) -> Markup {
	let post = act::submit(&list_url(team));
	Dialog::new(ADD_DIALOG, "Add a check")
		.description(
			"podkit asks from the control plane every interval and tells you when the answer changes.",
		)
		.body(html! {
			form id="uptime-add" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) "data-indicator:_busy" {
				(form::fields(true))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(ADD_DIALOG))
			(Button::new("Add check")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "uptime-add")
				.attr("data-attr:disabled", "$_busy"))
		})
		.render()
}

async fn list_page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let now = OffsetDateTime::now_utc();
	let fail = |e| error::page(&ctx, &e);
	let rows = service::checks_with_days(&s.db, ctx.user.id, ctx.team.id, STATUS_DAYS, now)
		.await
		.map_err(fail)?;
	let incidents = service::team_incidents(&s.db, ctx.user.id, ctx.team.id, 10)
		.await
		.map_err(fail)?;
	let page = service::status_page(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?;
	let auto = service::auto_checks(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?;
	let alerts = if ctx.perms.can(Action::Read, Resource::Notification) {
		Some((
			notifications::channels(&s.db, ctx.user.id, ctx.team.id)
				.await
				.map_err(fail)?,
			notifications::rules(&s.db, ctx.user.id, ctx.team.id)
				.await
				.map_err(fail)?,
		))
	} else {
		None
	};
	let can_create = ctx.perms.can(Action::Create, Resource::Uptime);
	let can_edit = ctx.perms.can(Action::Update, Resource::Uptime);
	let mut signals = form::initial(None);
	if let Some(map) = signals.as_object_mut() {
		map.insert("publish".into(), json!(page.enabled));
		map.insert(
			"title".into(),
			json!(page.title.clone().unwrap_or_default()),
		);
		map.insert("auto_checks".into(), json!(auto));
		map.insert("_error".into(), json!(""));
	}
	let status_href = if page.enabled {
		format!("/status/{}", page.slug)
	} else {
		"#status-page".to_owned()
	};
	let body = html! {
		div class="ui-page-body" "data-signals"=(signals.to_string()) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Uptime" }
					p class="ui-lede" {
						"HTTP, TCP and keyword checks, asked by podkit. Application domains are checked by themselves."
					}
				}
				div class="ui-page-actions" {
					(Button::link("Status page", &status_href)
						.icon(glyph("globe")))
					@if can_create {
						(Button::new("New check")
							.variant(Variant::Primary)
							.icon(icons::PLUS)
							.opens(ADD_DIALOG))
					}
				}
			}
			(monitoring_tabs(&ctx, Monitoring::Uptime))
			@if rows.is_empty() {
				(empty_state(
					"globe",
					"No checks yet.",
					Some(if can_create { "Press New check. A check is also made for each application domain once the application runs." } else { "Ask an owner to add one." }),
					None,
				))
			} @else {
				ul class="ui-up-list" {
					@for (check, days) in &rows { (check_card(ctx.team.id, check, days, now)) }
				}
			}
			div class="ui-up-cols" {
				(incidents_card(ctx.team.id, &incidents, now))
				@if let Some((channels, rules)) = &alerts { (alerts_card(ctx.team.id, channels, rules)) }
			}
			div id="status-page" { (status_card(ctx.team.id, &page, auto, can_edit)) }
			@if can_create { (add_dialog(ctx.team.id)) }
		}
	};
	Ok(app_page(&ctx, "Uptime", &[("Uptime", None)], &body))
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<form::Signals>,
) -> Response {
	match service::create(&s, ctx.user.id, ctx.team.id, &sig.input()).await {
		Ok(check) => {
			sse::redirect(&format!("{}/{}", list_url(ctx.team.id), check.id)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StatusSignals {
	publish: bool,
	title: String,
	auto_checks: bool,
}

async fn save_status(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<StatusSignals>,
) -> Response {
	let saved = async {
		service::set_status_page(&s.db, ctx.user.id, ctx.team.id, sig.publish, &sig.title).await?;
		service::set_auto_checks(&s.db, ctx.user.id, ctx.team.id, sig.auto_checks).await
	}
	.await;
	match saved {
		Ok(()) => save_bar_saved()
			.and(sse::toast("Status page saved"))
			.and(sse::redirect(&list_url(ctx.team.id)))
			.into_response(),
		Err(e) => sse::signals(&serde_json::json!({ "_status_error": error::message(&e) }))
			.into_response(),
	}
}
