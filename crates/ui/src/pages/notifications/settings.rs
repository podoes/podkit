//! Settings → Notifications: channels, the team's SMTP server, rules, metric alerts, noise
//! control and the delivery log.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::checkbox_group::CheckboxGroup;
use chadcn_components::choice::{Checkbox, Switch};
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, InputKind, PasswordField, SelectField};
use chadcn_components::icon as icons;
use chadcn_components::list_item::{List, ListItem};
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tower_cookies::Cookies;

use super::history::local;
use crate::components::{
	Confirm, Tone, badge, empty_state, icon, save_bar_in, save_bar_saved, signal_error, table,
};
use crate::extract::TeamCtx;
use crate::layout::Crumb;
use crate::pages::projects::cards::relative_time;
use crate::pages::settings::settings_crumbs;
use crate::sse::js_string;
use crate::{act, error, shell, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{
	MetricAlertId, NotificationChannelId, NotificationDeliveryId, NotificationRuleId, TeamId,
};
use podkit_core::notifications::alerts::{Metric, MetricAlert};
use podkit_core::notifications::channel::{Channel, ChannelFields, ChannelKind};
use podkit_core::notifications::service::{
	self, AlertInput, AlertTargets, ChannelEdit, DeliveryRow, FeedItem, Rule, RuleInput, SmtpInput,
};
use podkit_core::notifications::settings::{Security, Settings, Smtp};
use podkit_core::notifications::{EventKind, Severity};
use podkit_core::state::AppState;

const BASE: &str = "/teams/{team_id}/settings/notifications";
const ADD_CHANNEL: Id<'static> = Id::new("add-channel-dialog");
const DELETE_DIALOG: Id<'static> = Id::new("delete-note-dialog");

pub fn router() -> Router<AppState> {
	let p = |suffix: &str| format!("{BASE}{suffix}");
	Router::new()
		.route(&p(""), get(page))
		.route(&p("/channels"), post(create_channel))
		.route(&p("/channels/{id}/test"), post(test_channel))
		.route(&p("/channels/{id}/enable"), post(enable_channel))
		.route(&p("/channels/{id}/disable"), post(disable_channel))
		.route(&p("/channels/{id}/delete"), post(delete_channel))
		.route(&p("/smtp"), post(save_smtp))
		.route(&p("/smtp/delete"), post(delete_smtp))
		.route(&p("/rules"), post(create_rule))
		.route(&p("/rules/{id}/enable"), post(enable_rule))
		.route(&p("/rules/{id}/disable"), post(disable_rule))
		.route(&p("/rules/{id}/delete"), post(delete_rule))
		.route(&p("/alerts"), post(create_alert))
		.route(&p("/alerts/{id}/enable"), post(enable_alert))
		.route(&p("/alerts/{id}/disable"), post(disable_alert))
		.route(&p("/alerts/{id}/delete"), post(delete_alert))
		.route(&p("/noise"), post(save_noise))
		.route(&p("/deliveries/{id}/retry"), post(retry_delivery))
}

fn page_url(team: TeamId) -> String {
	format!("/teams/{team}/settings/notifications")
}

fn post_to(team: TeamId, suffix: &str) -> String {
	format!(
		"@post({})",
		js_string(&format!("{}{suffix}", page_url(team)))
	)
}

fn tone(severity: Severity) -> Tone {
	match severity {
		Severity::Info => Tone::Neutral,
		Severity::Warning => Tone::Warning,
		Severity::Critical => Tone::Danger,
	}
}

fn minutes_text(minute: i32) -> String {
	format!("{:02}:{:02}", minute / 60, minute % 60)
}

// --- the page ---------------------------------------------------------------------------------

struct Data {
	channels: Vec<Channel>,
	smtp: Option<Smtp>,
	settings: Settings,
	rules: Vec<Rule>,
	alerts: Vec<MetricAlert>,
	targets: AlertTargets,
	scopes: Vec<service::ProjectScope>,
	recent: Vec<DeliveryRow>,
	dead: Vec<DeliveryRow>,
	feed: Vec<FeedItem>,
}

async fn load(s: &AppState, ctx: &TeamCtx) -> Result<Data, ServerError> {
	let (user, team) = (ctx.user.id, ctx.team.id);
	let (recent, dead) = service::delivery_log(&s.db, user, team).await?;
	Ok(Data {
		channels: service::channels(&s.db, user, team).await?,
		smtp: service::smtp(&s.db, user, team).await?,
		settings: service::settings(&s.db, user, team).await?,
		rules: service::rules(&s.db, user, team).await?,
		alerts: service::alerts(&s.db, user, team).await?,
		targets: service::alert_targets(&s.db, user, team).await?,
		scopes: service::scopes(&s.db, user, team).await?,
		recent,
		dead,
		feed: service::feed(&s.db, user, team, 5).await?,
	})
}

/// The signals the page starts with. Nothing secret is in here: the password and token fields
/// start empty whatever is saved.
fn signals(data: &Data) -> String {
	let mut out = json!({
		"ch_name": "", "ch_kind": "discord", "ch_url": "", "ch_token": "", "ch_signing": "",
		"ch_chat": "", "ch_server": "", "ch_topic": "", "ch_to": "",
		"smtp_host": data.smtp.as_ref().map_or("", |m| m.host.as_str()),
		"smtp_port": data.smtp.as_ref().map_or_else(|| "587".to_owned(), |m| m.port.to_string()),
		"smtp_security": data.smtp.as_ref().map_or("starttls", |m| m.security.as_str()),
		"smtp_user": data.smtp.as_ref().and_then(|m| m.username.as_deref()).unwrap_or(""),
		"smtp_password": "",
		"smtp_from": data.smtp.as_ref().map_or("", |m| m.from_addr.as_str()),
		"rule_name": "", "rule_min": "info", "rule_scope": "",
		"al_name": "", "al_target": "", "al_metric": "cpu", "al_threshold": "",
		"al_minutes": "5", "al_severity": "warning",
		"nz_dedup": data.settings.dedup_minutes.to_string(),
		"nz_quiet": data.settings.quiet_enabled,
		"nz_start": minutes_text(data.settings.quiet_start_min),
		"nz_end": minutes_text(data.settings.quiet_end_min),
		"nz_offset": offset_hours(data.settings.utc_offset_min),
		"_ch_error": "", "_smtp_error": "", "_rule_error": "", "_al_error": "", "_nz_error": "",
		"_del_url": "", "_del_name": "", "_del_error": "",
	});
	let map = out.as_object_mut().expect("an object");
	for kind in EventKind::ALL {
		map.insert(format!("ev_{}", kind.as_str()), json!(false));
	}
	for channel in &data.channels {
		map.insert(format!("rch_{}", channel.id), json!(false));
	}
	out.to_string()
}

fn offset_hours(minutes: i32) -> String {
	let hours = f64::from(minutes) / 60.0;
	if (hours.fract()).abs() < f64::EPSILON {
		format!("{hours:.0}")
	} else {
		format!("{hours}")
	}
}

/// A block shown only while `$ch_kind` is one of `kinds`.
fn only_for(kinds: &[&str], content: &Markup) -> Markup {
	let list = kinds
		.iter()
		.map(|k| format!("'{k}'"))
		.collect::<Vec<_>>()
		.join(", ");
	let initial_hidden = !kinds.contains(&"discord");
	html! {
		div class="flex flex-col gap-4" "data-show"={ "[" (list) "].includes($ch_kind)" }
			style=[initial_hidden.then_some("display: none")] { (content) }
	}
}

/// A text field bound to `signal`, with nothing corrected or suggested.
fn typed<'a>(label: &'a str, signal: &'static str) -> Input<'a> {
	Input::new(Label(label), signal)
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("data-bind", signal)
}

fn url_field<'a>(label: &'a str, signal: &'static str) -> Input<'a> {
	typed(label, signal)
		.kind(InputKind::Url)
		.attr("inputmode", "url")
}

/// A secret bound to `signal`: write-only, so it never has a value.
fn secret<'a>(label: &'a str, signal: &'static str) -> PasswordField<'a> {
	PasswordField::new(Label(label), signal)
		.new_password()
		.attr("spellcheck", "false")
		.attr("data-bind", signal)
}

fn add_channel_dialog(team: TeamId) -> Markup {
	let post = format!("evt.preventDefault(); {}", post_to(team, "/channels"));
	let kinds = ChannelKind::ALL.into_iter().fold(
		SelectField::new(Label("Type"), "ch_kind").flag("data-bind:ch_kind"),
		|select, kind| select.option(kind.as_str(), kind.label()),
	);
	let body = html! {
		form id="add-channel" class="flex flex-col gap-4" aria-label="Add a channel" method="post" "data-on:submit"=(post) "data-indicator:_ch_busy" {
			div class="ui-pair" {
				(Input::new(Label("Name"), "ch_name")
					.required()
					.autocomplete("off")
					.placeholder("Team chat")
					.attr("maxlength", 60)
					.flag("data-bind:ch_name"))
				(kinds)
			}
			(only_for(&["discord", "slack", "webhook"], &html! {
				(url_field("Webhook URL", "ch_url")
					.help("It carries a token, so it is stored encrypted like a password."))
			}))
			(only_for(&["webhook"], &html! {
				(secret("Signing secret", "ch_signing")
					.help("Each call carries X-Podkit-Signature: sha256=…, an HMAC-SHA256 of the body made with this secret. At least 8 characters."))
			}))
			(only_for(&["telegram"], &html! {
				div class="ui-pair" {
					(secret("Bot token", "ch_token").id("ch-token-telegram"))
					(typed("Chat ID", "ch_chat").placeholder("-1001234567890"))
				}
			}))
			(only_for(&["ntfy"], &html! {
				div class="ui-pair" {
					(url_field("Server", "ch_server").placeholder("https://ntfy.sh"))
					(typed("Topic", "ch_topic"))
				}
				(secret("Access token (optional)", "ch_token")
					.id("ch-token-ntfy")
					.help("Only for a topic that needs a login. Anyone who knows an open topic's name can read it."))
			}))
			(only_for(&["email"], &html! {
				(Input::new(Label("Send to"), "ch_to")
					.kind(InputKind::Email)
					.autocomplete("off")
					.help("Uses the team's email server, further down this page.")
					.flag("data-bind:ch_to"))
			}))
			(signal_error("_ch_error"))
		}
	};
	Dialog::new(ADD_CHANNEL, "Add a channel")
		.description("Secrets are stored encrypted and never shown again.")
		.body(body)
		.footer(html! {
			(Button::new("Cancel").closes(ADD_CHANNEL))
			(Button::new("Add channel")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "add-channel")
				.attr("data-attr:disabled", "$_ch_busy"))
		})
		.render()
}

/// A button that posts to `suffix` under the settings page.
fn post_button<'a>(label: &'a str, team: TeamId, suffix: &str) -> Button<'a> {
	Button::new(label).attr("data-on:click", post_to(team, suffix))
}

/// Turns a rule or an alert on or off, whichever it is not.
fn turn_button(team: TeamId, what: &str, id: i64, on: bool) -> Markup {
	let (label, action) = if on {
		("Turn off", "disable")
	} else {
		("Turn on", "enable")
	};
	post_button(label, team, &format!("/{what}/{id}/{action}"))
		.size(Size::Small)
		.render()
}

/// The bin of a row: fills the delete dialog's signals and opens it.
fn delete_button(label: &str, url: &str, name: &str) -> Markup {
	let open = format!(
		"$_del_url = {}; $_del_name = {}; $_del_error = ''; el.commandForElement || document.getElementById('{}').showModal()",
		js_string(url),
		js_string(name),
		DELETE_DIALOG.as_str()
	);
	IconButton::new(Label(label), icons::TRASH)
		.variant(Variant::Ghost)
		.opens(DELETE_DIALOG)
		.attr("data-on:click", open)
		.render()
}

/// The last test of a channel, which the Send test button patches by its id.
fn test_line(id: NotificationChannelId, ok: Option<bool>, message: Option<&str>) -> Markup {
	let tone = ok.map_or("text-muted-foreground", |ok| {
		if ok {
			"text-success"
		} else {
			"text-destructive"
		}
	});
	html! {
		p id={ "channel-test-" (id) } class={ "text-sm " (tone) } role="status" {
			(message.unwrap_or("Not tested"))
		}
	}
}

/// What the rules send to a channel, by the groups of their events.
fn sends(channel: &Channel, rules: &[Rule]) -> String {
	let mine = || {
		rules
			.iter()
			.filter(|r| r.enabled && r.channel_ids.contains(&channel.id.0))
			.flat_map(|r| &r.kinds)
	};
	let kinds: Vec<EventKind> = EventKind::ALL
		.into_iter()
		.filter(|k| mine().any(|m| m == k.as_str()))
		.collect();
	if kinds.len() == EventKind::ALL.len() {
		return "everything".to_owned();
	}
	let mut groups: Vec<String> = Vec::new();
	for kind in kinds {
		let group = kind.group().to_lowercase();
		if !groups.contains(&group) {
			groups.push(group);
		}
	}
	if groups.is_empty() {
		"nothing yet".to_owned()
	} else {
		groups.join(", ")
	}
}

fn channel_row(
	team: TeamId,
	channel: &Channel,
	data: &Data,
	can_edit: bool,
	can_delete: bool,
	now: OffsetDateTime,
) -> Vec<Markup> {
	let id = channel.id;
	let no_smtp = channel.kind == ChannelKind::Email && data.smtp.is_none();
	let (ok, message) = match (channel.last_test_ok, &channel.last_test_error) {
		_ if no_smtp => (Some(false), Some("SMTP not set up".to_owned())),
		(Some(true), _) => (Some(true), Some("Last test: sent.".to_owned())),
		(Some(false), error) => (
			Some(false),
			Some(format!(
				"Last test failed: {}",
				error.as_deref().unwrap_or("no answer")
			)),
		),
		(None, _) => (None, None),
	};
	vec![
		html! {
			span class="font-medium" { (channel.name) }
			" "
			@if !channel.enabled { (badge(Tone::Neutral, "Off")) }
			p class="cn-help ui-mono" { (channel.hint) }
		},
		html! { (badge(Tone::Neutral, channel.kind.label())) },
		html! { (sends(channel, &data.rules)) },
		html! {
			(test_line(id, ok, message.as_deref()))
			@if let Some(at) = channel.last_test_at.filter(|_| !no_smtp) {
				p class="cn-help" { (relative_time(at, now)) }
			}
		},
		html! {
			div class="ui-notif-act" {
				@if can_edit {
					@if no_smtp {
						(Button::link("Set up SMTP", "#smtp").size(Size::Small))
					} @else {
						(post_button("Send test", team, &format!("/channels/{id}/test"))
							.size(Size::Small)
							.flag("data-indicator:_testing")
							.attr("data-attr:disabled", "$_testing"))
					}
					@if channel.enabled {
						(post_button("Turn off", team, &format!("/channels/{id}/disable"))
							.variant(Variant::Ghost)
							.size(Size::Small))
					} @else {
						(post_button("Turn on", team, &format!("/channels/{id}/enable"))
							.variant(Variant::Ghost)
							.size(Size::Small))
					}
				}
				@if can_delete {
					(delete_button(
						&format!("Delete {}", channel.name),
						&format!("{}/channels/{id}/delete", page_url(team)),
						&channel.name,
					))
				}
			}
		},
	]
}

fn channels_card(ctx: &TeamCtx, data: &Data, now: OffsetDateTime) -> Markup {
	let can_create = ctx.perms.can(Action::Create, Resource::Notification);
	let can_edit = ctx.perms.can(Action::Update, Resource::Notification);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Notification);
	let rows: Vec<Vec<Markup>> = data
		.channels
		.iter()
		.map(|c| channel_row(ctx.team.id, c, data, can_edit, can_delete, now))
		.collect();
	let list = if rows.is_empty() {
		empty_state(
			"bell",
			"No channels yet.",
			Some(if can_create {
				"Press Add channel, then Send test, then point a rule at it."
			} else {
				"Ask someone who can manage notifications to add one."
			}),
			None,
		)
	} else {
		table(
			"channels-table",
			"Notification channels",
			&["Channel", "Kind", "Sends", "Last test", ""],
			&rows,
		)
	};
	html! {
		section id="channels" aria-label="Channels" {
			(Card::new()
				.flush()
				.title("Channels")
				.description("Where a message can go: Discord, Slack, Telegram, ntfy, email or a webhook of your own.")
				.body(list))
		}
	}
}

/// Whether the rules send an event to a channel: for the whole team, for some projects, or not.
fn routed(kind: EventKind, channel: &Channel, rules: &[Rule]) -> Markup {
	let mut hits = rules
		.iter()
		.filter(|r| {
			r.enabled
				&& r.channel_ids.contains(&channel.id.0)
				&& r.kinds.iter().any(|k| k == kind.as_str())
		})
		.peekable();
	if hits.peek().is_none() {
		html! { span class="text-muted-foreground" aria-hidden="true" { "—" } span class="ui-visually-hidden" { "Not sent" } }
	} else if hits.any(|r| r.project_id.is_none()) {
		html! { span class="ui-notif-tick" { (icon("check")) span class="ui-visually-hidden" { "Sent" } } }
	} else {
		html! { "Some projects" }
	}
}

/// The rules read the other way round: each event that goes somewhere, by channel. Nothing
/// is changed here.
fn routes_card(data: &Data) -> Markup {
	let sent: Vec<EventKind> = EventKind::ALL
		.into_iter()
		.filter(|kind| {
			data.rules.iter().any(|r| {
				r.enabled && !r.channel_ids.is_empty() && r.kinds.iter().any(|k| k == kind.as_str())
			})
		})
		.collect();
	if sent.is_empty() || data.channels.is_empty() {
		return html! {};
	}
	let mut headers = vec!["Event"];
	headers.extend(data.channels.iter().map(|c| c.name.as_str()));
	let rows: Vec<Vec<Markup>> = sent
		.iter()
		.map(|&kind| {
			std::iter::once(html! { (kind.label()) })
				.chain(data.channels.iter().map(|c| routed(kind, c, &data.rules)))
				.collect()
		})
		.collect();
	Card::new()
		.flush()
		.title("What goes where")
		.description("By the rules below. An event no rule sends still shows in the bell.")
		.body(table(
			"routes-table",
			"Which channels each event reaches",
			&headers,
			&rows,
		))
		.render()
}

fn bell_card(team: TeamId, feed: &[FeedItem], now: OffsetDateTime) -> Markup {
	let all = Button::link("See all", &format!("/teams/{team}/notifications"))
		.size(Size::Small)
		.render();
	Card::new()
		.flush()
		.title("In the bell")
		.description("The newest five, read and unread.")
		.action(all)
		.body(html! {
			@if feed.is_empty() {
				p class="text-sm text-muted-foreground" { "Nothing yet." }
			} @else {
				ul class="ui-notif-bell" {
					@for note in feed {
						@let severity = Severity::from_rank(note.severity);
						li {
							(badge(tone(severity), severity.label()))
							div {
								@if let Some(link) = local(note.link.as_deref()) {
									a class="ui-link font-medium" href=(link) { (note.title) }
								} @else {
									span class="font-medium" { (note.title) }
								}
								p class="cn-help" { (relative_time(note.last_at, now)) }
							}
						}
					}
				}
			}
		})
		.render()
}

/// The signals the two edit forms of the page are bound to; their save bars watch them.
const SMTP_FIELDS: &[&str] = &[
	"smtp_host",
	"smtp_port",
	"smtp_security",
	"smtp_user",
	"smtp_password",
	"smtp_from",
];
const NOISE_FIELDS: &[&str] = &["nz_dedup", "nz_quiet", "nz_start", "nz_end", "nz_offset"];

fn smtp_fields(data: &Data, can_update: bool) -> Markup {
	let has_password = data.smtp.as_ref().is_some_and(|m| m.password.is_some());
	let security = [Security::StartTls, Security::Tls, Security::None]
		.into_iter()
		.fold(
			SelectField::new(Label("Security"), "smtp_security").flag("data-bind:smtp_security"),
			|select, mode| {
				let text = match mode {
					Security::StartTls => "STARTTLS (587)",
					Security::Tls => "TLS (465)",
					Security::None => "None (trusted network only)",
				};
				select.option(mode.as_str(), text)
			},
		);
	html! {
		fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
			legend class="ui-visually-hidden" { "Email server" }
			div class="ui-pair" {
				(typed("Host", "smtp_host").required().placeholder("smtp.example.com"))
				div class="ui-pair" {
					(number_field("Port", "smtp_port", "1", "65535").attr("inputmode", "numeric"))
					(security)
				}
			}
			div class="ui-pair" {
				(typed("Username", "smtp_user"))
				(secret("Password", "smtp_password")
					.help("Stored encrypted and never shown again.")
					.attr("placeholder", if has_password { "Leave empty to keep the stored one" } else { "" }))
			}
			(typed("From", "smtp_from")
				.required()
				.placeholder("podkit <podkit@example.com>"))
		}
	}
}

/// A required number bound to `signal`.
fn number_field<'a>(label: &'a str, signal: &'static str, min: &str, max: &str) -> Input<'a> {
	Input::new(Label(label), signal)
		.kind(InputKind::Number)
		.required()
		.attr("min", min)
		.attr("max", max)
		.attr("data-bind", signal)
}

fn smtp_section(ctx: &TeamCtx, data: &Data) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Notification);
	let post = format!("evt.preventDefault(); {}", post_to(ctx.team.id, "/smtp"));
	let mut card = Card::new().flush().body(smtp_fields(data, can_update));
	if can_update && data.smtp.is_some() {
		card = card.footer(post_button("Remove", ctx.team.id, "/smtp/delete").render());
	}
	html! {
		section class="ui-stack" aria-labelledby="smtp-title" id="smtp" {
			h2 id="smtp-title" class="ui-sec-h" { "Email server" }
			p class="ui-lede" { "Email channels send through this SMTP server. Without one they cannot send." }
			form id="smtp-form" class="flex flex-col gap-6" aria-label="Email server" method="post" "data-on:submit"=(post) {
				(card)
				@if can_update { (save_bar_in("smtp", SMTP_FIELDS)) }
			}
		}
	}
}

/// Who a rule is for: the whole team, a project or one of its environments.
fn scope_options(data: &Data) -> Vec<(String, String)> {
	let mut out = vec![(String::new(), "Everything in the team".to_owned())];
	for (project, name, envs) in &data.scopes {
		out.push((
			format!("p:{project}"),
			format!("{name} (every environment)"),
		));
		for (env, env_name) in envs {
			out.push((format!("e:{project}:{env}"), format!("{name} · {env_name}")));
		}
	}
	out
}

fn severities<'a>(label: &'a str, signal: &'static str) -> SelectField<'a> {
	Severity::ALL.into_iter().fold(
		SelectField::new(Label(label), signal).attr("data-bind", signal),
		|select, sev| select.option(sev.as_str(), sev.label()),
	)
}

fn scope_text(data: &Data, rule: &Rule) -> String {
	let Some(project) = rule.project_id else {
		return "Whole team".to_owned();
	};
	let Some((_, name, envs)) = data.scopes.iter().find(|(id, _, _)| *id == project) else {
		return "A project".to_owned();
	};
	match rule
		.environment_id
		.and_then(|e| envs.iter().find(|(id, _)| *id == e))
	{
		Some((_, env)) => format!("{name} · {env}"),
		None => format!("{name} (every environment)"),
	}
}

fn rule_row<'a>(
	ctx: &TeamCtx,
	data: &Data,
	rule: &'a Rule,
	can_edit: bool,
	can_delete: bool,
) -> ListItem<'a> {
	let kinds: Vec<&str> = rule
		.kinds
		.iter()
		.filter_map(|k| EventKind::parse(k))
		.map(EventKind::label)
		.collect();
	let channels: Vec<&str> = data
		.channels
		.iter()
		.filter(|c| rule.channel_ids.contains(&c.id.0))
		.map(|c| c.name.as_str())
		.collect();
	let team = ctx.team.id;
	let severity = Severity::from_rank(rule.min_severity);
	ListItem::new(&rule.name)
		.detail(html! {
			(kinds.join(", "))
			br;
			"Sent to " (channels.join(", ")) " · " (scope_text(data, rule))
		})
		.status(html! {
			(badge(tone(severity), &format!("{} and up", severity.label())))
			@if rule.enabled { (badge(Tone::Success, "On")) } @else { (badge(Tone::Neutral, "Off")) }
		})
		.actions(html! {
			@if can_edit { (turn_button(team, "rules", rule.id.0, rule.enabled)) }
			@if can_delete {
				(delete_button(
					&format!("Delete rule {}", rule.name),
					&format!("{}/rules/{}/delete", page_url(team), rule.id),
					&rule.name,
				))
			}
		})
}

fn add_rule_card(ctx: &TeamCtx, data: &Data) -> Markup {
	let post = format!("evt.preventDefault(); {}", post_to(ctx.team.id, "/rules"));
	let events: Vec<(EventKind, String, String)> = EventKind::ALL
		.into_iter()
		.map(|kind| {
			let name = kind.as_str();
			(kind, format!("ev-{name}"), format!("ev_{name}"))
		})
		.collect();
	let mut groups: Vec<&str> = Vec::new();
	for (kind, ..) in &events {
		if !groups.contains(&kind.group()) {
			groups.push(kind.group());
		}
	}
	let event_ticks = groups.iter().fold(
		CheckboxGroup::new(Label("Events"), "rule-events"),
		|ticks, group| {
			events
				.iter()
				.filter(|(kind, ..)| kind.group() == *group)
				.fold(ticks.section(group), |ticks, (kind, id, signal)| {
					ticks.option(
						Checkbox::new(Label(kind.label()), signal)
							.id(id)
							.attr("data-bind", signal),
					)
				})
		},
	);
	let channels: Vec<(String, String, String)> = data
		.channels
		.iter()
		.map(|c| {
			(
				format!("{} ({})", c.name, c.kind.label()),
				format!("rch-{}", c.id),
				format!("rch_{}", c.id),
			)
		})
		.collect();
	let channel_ticks = channels.iter().fold(
		CheckboxGroup::new(Label("Send to"), "rule-channels"),
		|ticks, (label, id, signal)| {
			ticks.option(
				Checkbox::new(Label(label), signal)
					.id(id)
					.attr("data-bind", signal),
			)
		},
	);
	let scopes = scope_options(data);
	let scope = scopes.iter().fold(
		SelectField::new(Label("Only for"), "rule_scope").flag("data-bind:rule_scope"),
		|select, (value, text)| select.option(value, text),
	);
	let body = html! {
		(Input::new(Label("Name"), "rule_name")
			.required()
			.autocomplete("off")
			.placeholder("Failures to chat")
			.attr("maxlength", 60)
			.flag("data-bind:rule_name"))
		(event_ticks)
		@if data.channels.is_empty() {
			p class="text-sm text-muted-foreground" { "Add a channel first: a rule needs somewhere to send to." }
		} @else {
			(channel_ticks)
		}
		div class="ui-pair" {
			(scope)
			(severities("Minimum severity", "rule_min"))
		}
		(signal_error("_rule_error"))
	};
	html! {
		form id="add-rule" aria-label="Add a rule" method="post" "data-on:submit"=(post) {
			(Card::new()
				.flush()
				.title("Add a rule")
				.description("When one of the events below happens, send it to the channels you tick.")
				.body(body)
				.footer(add_button("Add rule", "_rule_busy")))
		}
	}
}

/// The submit button of an "add" form, off while `$busy` is true.
fn add_button(label: &str, busy: &'static str) -> Markup {
	let button = Button::new(label)
		.variant(Variant::Primary)
		.submit()
		.attr("data-attr:disabled", format_args!("${busy}"));
	match busy {
		"_rule_busy" => button.flag("data-indicator:_rule_busy"),
		_ => button.flag("data-indicator:_al_busy"),
	}
	.render()
}

fn rules_section(ctx: &TeamCtx, data: &Data) -> Markup {
	let can_create = ctx.perms.can(Action::Create, Resource::Notification);
	let can_edit = ctx.perms.can(Action::Update, Resource::Notification);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Notification);
	html! {
		section class="ui-stack" aria-labelledby="rules-title" id="rules" {
			h2 id="rules-title" class="ui-sec-h" { "Rules" }
			p class="ui-lede" { "Which events go to which channels, optionally for one project or environment and above a severity." }
			@if data.rules.is_empty() {
				(empty_state("inbox", "No rules yet.", Some("Without a rule an event only shows up in the bell."), None))
			} @else {
				(Card::new().flush().body(data.rules.iter().fold(List::new(Label("Rules")), |list, rule| {
					list.item(rule_row(ctx, data, rule, can_edit, can_delete))
				}).render()))
			}
			@if can_create { (add_rule_card(ctx, data)) }
		}
	}
}

fn alert_target_text(data: &Data, alert: &MetricAlert) -> String {
	if alert.scope == "server" {
		let name = data
			.targets
			.servers
			.iter()
			.find(|(id, _)| Some(*id) == alert.server_id.map(|s| s.0))
			.map_or("a server", |(_, n)| n.as_str());
		return format!("Server {name}");
	}
	let name = data
		.targets
		.resources
		.iter()
		.find(|(kind, id, _)| {
			Some(kind.as_str()) == alert.resource_kind.as_deref() && Some(*id) == alert.resource_id
		})
		.map_or("a resource", |(_, _, n)| n.as_str());
	format!(
		"{} {name}",
		alert.resource_kind.as_deref().unwrap_or("resource")
	)
}

fn alert_row<'a>(
	ctx: &TeamCtx,
	data: &Data,
	alert: &'a MetricAlert,
	can_edit: bool,
	can_delete: bool,
) -> ListItem<'a> {
	let team = ctx.team.id;
	let metric = Metric::parse(&alert.metric);
	let severity = Severity::from_rank(alert.severity);
	ListItem::new(&alert.name)
		.detail(html! {
			(alert_target_text(data, alert)) ": "
			(metric.map_or("metric", Metric::label)) " over " (alert.threshold) (metric.map_or("", Metric::unit))
			" for " (alert.duration_minutes) " min"
		})
		.status(html! {
			(badge(tone(severity), severity.label()))
			@if alert.state == "firing" { (badge(Tone::Danger, "Firing")) }
			@else if alert.enabled { (badge(Tone::Success, "Watching")) }
			@else { (badge(Tone::Neutral, "Off")) }
		})
		.actions(html! {
			@if can_edit { (turn_button(team, "alerts", alert.id.0, alert.enabled)) }
			@if can_delete {
				(delete_button(
					&format!("Delete alert {}", alert.name),
					&format!("{}/alerts/{}/delete", page_url(team), alert.id),
					&alert.name,
				))
			}
		})
}

/// What a metric alert can watch. The first few stand alone, the rest are grouped.
fn metric_select<'a>() -> SelectField<'a> {
	SelectField::new(Label("Metric"), "al_metric")
		.flag("data-bind:al_metric")
		.option("cpu", "CPU (%)")
		.option("mem", "Memory (% of the server)")
		.option("disk", "Disk (% of the server)")
		.option("gpu", "GPU (% of the server)")
		.option(
			"mem_mb",
			"Memory (MiB, for an app, database, model or stack)",
		)
		.group("Apps and stacks")
		.option("rps", "Requests per second")
		.option("err_5xx", "5xx responses (% of requests)")
		.option("p95_ms", "p95 response time (ms)")
		.group("Any resource")
		.option("restarts", "Crashes and restarts in the last hour")
		.option("vol_mb", "Volume use (MiB)")
		.option("vram_mb", "GPU memory (MiB)")
		.group("Databases and models")
		.option("db_conns", "Database connections")
		.option("tok_s", "Model tokens per second")
}

fn add_alert_card(ctx: &TeamCtx, data: &Data) -> Markup {
	let post = format!("evt.preventDefault(); {}", post_to(ctx.team.id, "/alerts"));
	let targets: Vec<(String, String)> = data
		.targets
		.servers
		.iter()
		.map(|(id, name)| (format!("server:{id}"), format!("Server · {name}")))
		.chain(
			data.targets
				.resources
				.iter()
				.map(|(kind, id, name)| (format!("{kind}:{id}"), format!("{kind} · {name}"))),
		)
		.collect();
	let watch = targets.iter().fold(
		SelectField::new(Label("Watch"), "al_target")
			.required()
			.option("", "Choose…")
			.flag("data-bind:al_target"),
		|select, (value, text)| select.option(value, text),
	);
	let body = html! {
		div class="ui-pair" {
			(Input::new(Label("Name"), "al_name")
				.required()
				.autocomplete("off")
				.placeholder("Disk almost full")
				.attr("maxlength", 60)
				.flag("data-bind:al_name"))
			(watch)
		}
		div class="ui-pair" {
			(metric_select())
			div class="ui-pair" {
				(Input::new(Label("Over"), "al_threshold")
					.kind(InputKind::Number)
					.required()
					.attr("min", 1)
					.attr("step", "any")
					.attr("inputmode", "decimal")
					.flag("data-bind:al_threshold"))
				(number_field("For (minutes)", "al_minutes", "1", "1440").attr("inputmode", "numeric"))
			}
		}
		(severities("Severity", "al_severity"))
		(signal_error("_al_error"))
	};
	html! {
		form id="add-alert" aria-label="Add a metric alert" method="post" "data-on:submit"=(post) {
			(Card::new()
				.flush()
				.title("Add a metric alert")
				.description("Fires when a value stays over the threshold for the whole time, and says so when it is back under.")
				.body(body)
				.footer(add_button("Add alert", "_al_busy")))
		}
	}
}

fn alerts_section(ctx: &TeamCtx, data: &Data) -> Markup {
	let can_create = ctx.perms.can(Action::Create, Resource::Notification);
	let can_edit = ctx.perms.can(Action::Update, Resource::Notification);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Notification);
	html! {
		section class="ui-stack" aria-labelledby="alerts-title" id="alerts" {
			h2 id="alerts-title" class="ui-sec-h" { "Metric alerts" }
			p class="ui-lede" { "Checked every time podkit samples its servers. An alert sends a “" (EventKind::MetricAlert.label()) "” event; rules route it like any other." }
			@if data.alerts.is_empty() {
				(empty_state("activity", "No metric alerts.", Some("Try “Disk over 90% for 10 minutes” on your main server."), None))
			} @else {
				(Card::new().flush().body(data.alerts.iter().fold(List::new(Label("Metric alerts")), |list, alert| {
					list.item(alert_row(ctx, data, alert, can_edit, can_delete))
				}).render()))
			}
			@if can_create { (add_alert_card(ctx, data)) }
		}
	}
}

fn noise_section(ctx: &TeamCtx) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Notification);
	let post = format!("evt.preventDefault(); {}", post_to(ctx.team.id, "/noise"));
	let time = |label: &'static str, signal: &'static str| {
		Input::new(Label(label), signal)
			.kind(InputKind::Time)
			.required()
			.attr("data-bind", signal)
	};
	let fields = html! {
		fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
			legend class="ui-visually-hidden" { "Noise control" }
			(number_field("Collapse repeats within (minutes)", "nz_dedup", "1", "1440")
				.help("The same event inside this time is sent once; a follow-up says how many times it happened.")
				.attr("inputmode", "numeric"))
			(Switch::new(Label("Quiet hours"), "nz_quiet")
				.id("nz-quiet")
				.help("Between these times only critical events are sent at once; the rest arrive as one digest when they end.")
				.flag("data-bind:nz_quiet"))
			div class="ui-pair" {
				(time("From", "nz_start"))
				(time("Until", "nz_end"))
			}
			(number_field("Your time zone, in hours from UTC", "nz_offset", "-14", "14")
				.help("Quiet hours follow this offset all year; change it when the clocks change.")
				.attr("step", "0.25")
				.attr("inputmode", "decimal"))
		}
	};
	html! {
		section class="ui-stack" aria-labelledby="noise-title" id="noise" {
			h2 id="noise-title" class="ui-sec-h" { "Noise control" }
			form id="noise-form" class="flex flex-col gap-6" aria-label="Noise control" method="post" "data-on:submit"=(post) {
				(Card::new().flush().body(fields))
				@if can_update { (save_bar_in("nz", NOISE_FIELDS)) }
			}
		}
	}
}

fn status_tone(status: &str) -> Tone {
	match status {
		"sent" => Tone::Success,
		"dead" => Tone::Danger,
		"sending" => Tone::Progress,
		_ => Tone::Neutral,
	}
}

fn status_text(status: &str) -> &'static str {
	match status {
		"sent" => "Sent",
		"dead" => "Failed",
		"sending" => "Sending",
		"deferred" => "Held for digest",
		"queued" => "Waiting",
		_ => "Other",
	}
}

fn delivery_cells(
	team: TeamId,
	row: &DeliveryRow,
	now: OffsetDateTime,
	retry: bool,
) -> Vec<Markup> {
	vec![
		html! { (row.title.as_deref().unwrap_or("Notification")) },
		html! { (row.channel_name) },
		html! { (badge(status_tone(&row.status), status_text(&row.status))) },
		html! { (row.attempts) },
		html! { @if let Some(error) = &row.last_error { span class="text-sm" { (error) } } @else { "—" } },
		html! { (relative_time(row.created_at, now)) },
		html! {
			@if retry {
				(post_button("Retry", team, &format!("/deliveries/{}/retry", row.id)))
			}
		},
	]
}

/// A table that reaches the edges of its card.
fn edge_table(id: &str, caption: &str, head: &[&str], rows: &[Vec<Markup>]) -> Markup {
	html! { div class="ui-card-table" { (table(id, caption, head, rows)) } }
}

fn log_section(ctx: &TeamCtx, data: &Data, now: OffsetDateTime) -> Markup {
	let can_edit = ctx.perms.can(Action::Update, Resource::Notification);
	let head = [
		"Message",
		"Channel",
		"Status",
		"Tries",
		"Last error",
		"When",
		"",
	];
	let dead: Vec<Vec<Markup>> = data
		.dead
		.iter()
		.map(|r| delivery_cells(ctx.team.id, r, now, can_edit))
		.collect();
	let recent: Vec<Vec<Markup>> = data
		.recent
		.iter()
		.map(|r| delivery_cells(ctx.team.id, r, now, false))
		.collect();
	html! {
		section class="ui-stack" aria-labelledby="log-title" id="deliveries" {
			h2 id="log-title" class="ui-sec-h" { "Delivery log" }
			p class="ui-lede" { "A failed send is retried after 30 s, 1, 2, 4 and 8 minutes. After that it waits here until you retry it." }
			@if !dead.is_empty() {
				(Card::new()
					.flush()
					.title("Failed for good")
					.description("These ran out of retries.")
					.body(edge_table("dead-letters", "Deliveries that failed for good", &head, &dead)))
			}
			@if recent.is_empty() {
				(empty_state("history", "Nothing sent yet.", Some("Messages appear here as rules send them."), None))
			} @else {
				(Card::new()
					.flush()
					.title("Latest")
					.description("The newest 30 messages.")
					.body(edge_table("deliveries-table", "The newest deliveries", &head, &recent)))
			}
		}
	}
}

fn delete_dialog() -> Markup {
	Confirm::new(
		DELETE_DIALOG.as_str(),
		"Delete this?",
		"Delete",
		act::fixed("@post($_del_url)"),
	)
	.description(
		"A channel's queued messages go with it; rules that used only that channel stop sending.",
	)
	.stacked()
	.body(html! { p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" } })
	.error("_del_error")
	.render()
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let data = load(&s, &ctx).await.map_err(|e| error::page(&ctx, &e))?;
	let now = OffsetDateTime::now_utc();
	let can_create = ctx.perms.can(Action::Create, Resource::Notification);
	let body = html! {
		div class="ui-page-body" "data-signals"=(signals(&data)) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Notifications" }
					p class="ui-lede" { "Where podkit tells you about deploys, failures, certificates and alerts." }
				}
				@if can_create {
					div class="ui-page-actions" {
						(Button::new("Add channel")
							.variant(Variant::Primary)
							.icon(icons::PLUS)
							.opens(ADD_CHANNEL))
					}
				}
			}
			(channels_card(&ctx, &data, now))
			(routes_card(&data))
			(bell_card(ctx.team.id, &data.feed, now))
			(smtp_section(&ctx, &data))
			(rules_section(&ctx, &data))
			(alerts_section(&ctx, &data))
			(noise_section(&ctx))
			(log_section(&ctx, &data, now))
			@if can_create { (add_channel_dialog(ctx.team.id)) }
			@if ctx.perms.can(Action::Delete, Resource::Notification) { (delete_dialog()) }
		}
	};
	let crumbs: Vec<Crumb<'_>> = settings_crumbs(&ctx, "Notifications");
	Ok(crate::layout::app_page(
		&ctx,
		"Notifications",
		&crumbs,
		&body,
	))
}

// --- actions ----------------------------------------------------------------------------------

fn done(cookies: &Cookies, team: TeamId, message: &str) -> Response {
	shell::flash(cookies, Tone::Success, message);
	sse::redirect(&page_url(team)).into_response()
}

/// A save from a form with a save bar: the bar's baseline is cleared before the page reloads, so
/// leaving the page does not ask about changes that were just saved.
fn saved(cookies: &Cookies, team: TeamId, message: &str) -> Response {
	shell::flash(cookies, Tone::Success, message);
	save_bar_saved()
		.and(sse::redirect(&page_url(team)))
		.into_response()
}

fn refused(signal: &str, e: &ServerError) -> Response {
	sse::signals(&json!({ signal: error::message(e) })).into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the field names are the page's signal names"
)]
struct ChannelSignals {
	ch_name: String,
	ch_kind: String,
	ch_url: String,
	ch_token: String,
	ch_signing: String,
	ch_chat: String,
	ch_server: String,
	ch_topic: String,
	ch_to: String,
}

async fn create_channel(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<ChannelSignals>,
) -> Response {
	let Some(kind) = ChannelKind::parse(&sig.ch_kind) else {
		return refused(
			"_ch_error",
			&ServerError::Validation("pick a type".to_owned()),
		);
	};
	let fields = ChannelFields {
		url: sig.ch_url,
		token: sig.ch_token,
		signing_secret: sig.ch_signing,
		chat_id: sig.ch_chat,
		api_base: String::new(),
		server: sig.ch_server,
		topic: sig.ch_topic,
		to: sig.ch_to,
	};
	match service::create_channel(&s, ctx.user.id, ctx.team.id, &sig.ch_name, kind, &fields).await {
		Ok(channel) => done(
			&cookies,
			ctx.team.id,
			&format!("Channel {} added.", channel.name),
		),
		Err(e) => refused("_ch_error", &e),
	}
}

async fn test_channel(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, NotificationChannelId)>,
) -> Response {
	match service::test_channel(&s, ctx.user.id, ctx.team.id, id).await {
		Ok(outcome) => {
			let message = if outcome.ok {
				"Last test: sent.".to_owned()
			} else {
				format!("Last test failed: {}", outcome.message)
			};
			sse::patch(&test_line(id, Some(outcome.ok), Some(&message))).into_response()
		}
		Err(e) => {
			sse::patch(&test_line(id, Some(false), Some(&error::message(&e)))).into_response()
		}
	}
}

async fn set_channel(
	s: &AppState,
	ctx: &TeamCtx,
	cookies: &Cookies,
	id: NotificationChannelId,
	on: bool,
) -> Response {
	let edit = ChannelEdit {
		enabled: Some(on),
		..ChannelEdit::default()
	};
	match service::update_channel(s, ctx.user.id, ctx.team.id, id, edit).await {
		Ok(channel) => done(
			cookies,
			ctx.team.id,
			&format!(
				"Channel {} turned {}.",
				channel.name,
				if on { "on" } else { "off" }
			),
		),
		Err(e) => error::action(&e),
	}
}

async fn enable_channel(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationChannelId)>,
) -> Response {
	set_channel(&s, &ctx, &cookies, id, true).await
}

async fn disable_channel(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationChannelId)>,
) -> Response {
	set_channel(&s, &ctx, &cookies, id, false).await
}

async fn delete_channel(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationChannelId)>,
) -> Response {
	match service::remove_channel(&s.db, ctx.user.id, ctx.team.id, id).await {
		Ok(()) => done(&cookies, ctx.team.id, "Channel deleted."),
		Err(e) => refused("_del_error", &e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the field names are the page's signal names"
)]
struct SmtpSignals {
	smtp_host: String,
	smtp_port: Value,
	smtp_security: String,
	smtp_user: String,
	smtp_password: String,
	smtp_from: String,
}

/// A number the browser may send as text or as a number.
fn number(value: &Value) -> Option<f64> {
	match value {
		Value::Number(n) => n.as_f64(),
		Value::String(s) => s.trim().parse().ok(),
		_ => None,
	}
}

async fn save_smtp(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<SmtpSignals>,
) -> Response {
	let Some(port) =
		number(&sig.smtp_port).filter(|p| p.fract() == 0.0 && (1.0..=65535.0).contains(p))
	else {
		return refused(
			"_smtp_error",
			&ServerError::Validation("invalid SMTP port".to_owned()),
		);
	};
	let input = SmtpInput {
		host: sig.smtp_host,
		#[allow(
			clippy::cast_possible_truncation,
			reason = "checked to be a whole number up to 65535"
		)]
		port: port as i32,
		security: sig.smtp_security,
		username: sig.smtp_user,
		password: sig.smtp_password,
		from_addr: sig.smtp_from,
	};
	let had_password = service::smtp(&s.db, ctx.user.id, ctx.team.id)
		.await
		.ok()
		.flatten()
		.is_some_and(|m| m.password.is_some());
	let typed_password = !input.password.is_empty();
	match service::save_smtp(&s, ctx.user.id, ctx.team.id, input).await {
		Ok(()) => {
			let kept = service::smtp(&s.db, ctx.user.id, ctx.team.id)
				.await
				.ok()
				.flatten()
				.is_some_and(|m| m.password.is_some());
			if had_password && !typed_password && !kept {
				shell::flash(
					&cookies,
					Tone::Warning,
					"Email server saved. The saved password was removed because the server changed; type it again to keep sending it there.",
				);
				save_bar_saved()
					.and(sse::redirect(&page_url(ctx.team.id)))
					.into_response()
			} else {
				saved(&cookies, ctx.team.id, "Email server saved.")
			}
		}
		Err(e) => refused("_smtp_error", &e),
	}
}

async fn delete_smtp(State(s): State<AppState>, ctx: TeamCtx, cookies: Cookies) -> Response {
	match service::clear_smtp(&s.db, ctx.user.id, ctx.team.id).await {
		Ok(()) => done(&cookies, ctx.team.id, "Email server removed."),
		Err(e) => error::action(&e),
	}
}

fn flag(map: &HashMap<String, Value>, key: &str) -> bool {
	map.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn text(map: &HashMap<String, Value>, key: &str) -> String {
	map.get(key)
		.and_then(Value::as_str)
		.unwrap_or_default()
		.to_owned()
}

/// `p:<project>` or `e:<project>:<environment>` from the scope select; empty for the whole team.
fn parse_scope(raw: &str) -> Result<(Option<i64>, Option<i64>), ServerError> {
	let bad = || ServerError::Validation("invalid scope".to_owned());
	if raw.is_empty() {
		return Ok((None, None));
	}
	let mut parts = raw.split(':');
	match (parts.next(), parts.next(), parts.next(), parts.next()) {
		(Some("p"), Some(p), None, None) => Ok((Some(p.parse().map_err(|_| bad())?), None)),
		(Some("e"), Some(p), Some(e), None) => Ok((
			Some(p.parse().map_err(|_| bad())?),
			Some(e.parse().map_err(|_| bad())?),
		)),
		_ => Err(bad()),
	}
}

async fn create_rule(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let kinds = EventKind::ALL
		.into_iter()
		.filter(|k| flag(&sig, &format!("ev_{}", k.as_str())))
		.map(|k| k.as_str().to_owned())
		.collect();
	let channel_ids = sig
		.iter()
		.filter(|(_, v)| v.as_bool() == Some(true))
		.filter_map(|(k, _)| k.strip_prefix("rch_")?.parse::<i64>().ok())
		.collect();
	let (project_id, environment_id) = match parse_scope(&text(&sig, "rule_scope")) {
		Ok(scope) => scope,
		Err(e) => return refused("_rule_error", &e),
	};
	let input = RuleInput {
		name: text(&sig, "rule_name"),
		kinds,
		channel_ids,
		project_id,
		environment_id,
		min_severity: Severity::parse(&text(&sig, "rule_min")).unwrap_or(Severity::Info),
		enabled: true,
	};
	match service::create_rule(&s.db, ctx.user.id, ctx.team.id, input).await {
		Ok(_) => done(&cookies, ctx.team.id, "Rule added."),
		Err(e) => refused("_rule_error", &e),
	}
}

async fn set_rule(
	s: &AppState,
	ctx: &TeamCtx,
	cookies: &Cookies,
	id: NotificationRuleId,
	on: bool,
) -> Response {
	match service::set_rule_enabled(&s.db, ctx.user.id, ctx.team.id, id, on).await {
		Ok(()) => done(
			cookies,
			ctx.team.id,
			if on {
				"Rule turned on."
			} else {
				"Rule turned off."
			},
		),
		Err(e) => error::action(&e),
	}
}

async fn enable_rule(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationRuleId)>,
) -> Response {
	set_rule(&s, &ctx, &cookies, id, true).await
}

async fn disable_rule(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationRuleId)>,
) -> Response {
	set_rule(&s, &ctx, &cookies, id, false).await
}

async fn delete_rule(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationRuleId)>,
) -> Response {
	match service::remove_rule(&s.db, ctx.user.id, ctx.team.id, id).await {
		Ok(()) => done(&cookies, ctx.team.id, "Rule deleted."),
		Err(e) => refused("_del_error", &e),
	}
}

async fn create_alert(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let target = text(&sig, "al_target");
	let Some((kind, id)) = target
		.split_once(':')
		.and_then(|(k, i)| Some((k, i.parse::<i64>().ok()?)))
	else {
		return refused(
			"_al_error",
			&ServerError::Validation("choose what to watch".to_owned()),
		);
	};
	let (Some(threshold), Some(minutes)) = (
		sig.get("al_threshold").and_then(number),
		sig.get("al_minutes").and_then(number),
	) else {
		return refused(
			"_al_error",
			&ServerError::Validation("invalid threshold or duration".to_owned()),
		);
	};
	let server = kind == "server";
	let input = AlertInput {
		name: text(&sig, "al_name"),
		scope: if server { "server" } else { "resource" }.to_owned(),
		server_id: server.then_some(id),
		resource_kind: (!server).then(|| kind.to_owned()),
		resource_id: (!server).then_some(id),
		metric: text(&sig, "al_metric"),
		threshold,
		#[allow(
			clippy::cast_possible_truncation,
			reason = "validated to 1..=1440 by the service; a huge value saturates"
		)]
		duration_minutes: minutes as i32,
		severity: Severity::parse(&text(&sig, "al_severity")).unwrap_or(Severity::Warning),
		enabled: true,
	};
	match service::create_alert(&s.db, ctx.user.id, ctx.team.id, input).await {
		Ok(_) => done(&cookies, ctx.team.id, "Metric alert added."),
		Err(e) => refused("_al_error", &e),
	}
}

async fn set_alert(
	s: &AppState,
	ctx: &TeamCtx,
	cookies: &Cookies,
	id: MetricAlertId,
	on: bool,
) -> Response {
	match service::set_alert_enabled(&s.db, ctx.user.id, ctx.team.id, id, on).await {
		Ok(()) => done(
			cookies,
			ctx.team.id,
			if on {
				"Alert turned on."
			} else {
				"Alert turned off."
			},
		),
		Err(e) => error::action(&e),
	}
}

async fn enable_alert(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, MetricAlertId)>,
) -> Response {
	set_alert(&s, &ctx, &cookies, id, true).await
}

async fn disable_alert(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, MetricAlertId)>,
) -> Response {
	set_alert(&s, &ctx, &cookies, id, false).await
}

async fn delete_alert(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, MetricAlertId)>,
) -> Response {
	match service::remove_alert(&s.db, ctx.user.id, ctx.team.id, id).await {
		Ok(()) => done(&cookies, ctx.team.id, "Metric alert deleted."),
		Err(e) => refused("_del_error", &e),
	}
}

/// `HH:MM` from a time input, as minutes after midnight.
fn parse_time(raw: &str) -> Option<i32> {
	let (h, m) = raw.trim().split_once(':')?;
	let (h, m): (i32, i32) = (h.parse().ok()?, m.get(..2)?.parse().ok()?);
	((0..24).contains(&h) && (0..60).contains(&m)).then_some(h * 60 + m)
}

async fn save_noise(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let invalid = || {
		refused(
			"_nz_error",
			&ServerError::Validation("invalid noise control settings".to_owned()),
		)
	};
	let (Some(dedup), Some(offset), Some(start), Some(end)) = (
		sig.get("nz_dedup").and_then(number),
		sig.get("nz_offset").and_then(number),
		parse_time(&text(&sig, "nz_start")),
		parse_time(&text(&sig, "nz_end")),
	) else {
		return invalid();
	};
	if !dedup.is_finite() || !offset.is_finite() {
		return invalid();
	}
	#[allow(
		clippy::cast_possible_truncation,
		reason = "the service rejects anything out of range; a huge value saturates"
	)]
	let new = Settings {
		dedup_minutes: dedup as i32,
		quiet_enabled: flag(&sig, "nz_quiet"),
		quiet_start_min: start,
		quiet_end_min: end,
		utc_offset_min: (offset * 60.0).round() as i32,
	};
	match service::save_settings(&s.db, ctx.user.id, ctx.team.id, &new).await {
		Ok(()) => saved(&cookies, ctx.team.id, "Noise control saved."),
		Err(e) => refused("_nz_error", &e),
	}
}

async fn retry_delivery(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(TeamId, NotificationDeliveryId)>,
) -> Response {
	match service::retry_delivery(&s, ctx.user.id, ctx.team.id, id).await {
		Ok(()) => done(&cookies, ctx.team.id, "Queued again."),
		Err(e) => error::action(&e),
	}
}
