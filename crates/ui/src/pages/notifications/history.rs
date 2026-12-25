//! The bell's page: the team's notification history, newest first, with what the signed-in
//! person has not read marked. Any member may open it; marking read only touches their own
//! state.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::Attributes;
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::icon as icons;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use crate::components::{
	Status, Tone, badge, chip, chip_group, empty_state, glyph, state_mark,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::projects::cards::relative_time;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{NotificationEventId, TeamId};
use podkit_core::notifications::Severity;
use podkit_core::notifications::service::{self, FeedItem};
use podkit_core::state::AppState;

const LIMIT: i64 = 100;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/notifications", get(page))
		.route("/teams/{team_id}/notifications/read-all", post(read_all))
		.route(
			"/teams/{team_id}/notifications/{event_id}/read",
			post(read_one),
		)
}

fn url(team: TeamId) -> String {
	format!("/teams/{team}/notifications")
}

/// A link target inside podkit, or nothing: what is stored is ours, but a page that links to
/// whatever a row says would be one bad row from an open redirect.
pub(super) fn local(link: Option<&str>) -> Option<&str> {
	link.filter(|l| l.starts_with('/') && !l.starts_with("//") && !l.contains('\\'))
}

/// Which of the fetched events the list shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Show {
	#[default]
	All,
	Unread,
	Critical,
	Warning,
}

impl Show {
	fn keeps(self, note: &FeedItem) -> bool {
		let severity = Severity::from_rank(note.severity);
		match self {
			Self::All => true,
			Self::Unread => note.unread,
			Self::Critical => matches!(severity, Severity::Critical),
			Self::Warning => matches!(severity, Severity::Warning),
		}
	}
}

#[derive(Deserialize)]
struct Filter {
	#[serde(default)]
	show: Show,
}

fn filters(team: TeamId, show: Show) -> Markup {
	let base = url(team);
	let chips = html! {
		@for (value, word, label) in [
			(Show::All, "", "All"),
			(Show::Unread, "unread", "Unread"),
			(Show::Critical, "critical", "Critical"),
			(Show::Warning, "warning", "Warnings"),
		] {
			@let href = if word.is_empty() { base.clone() } else { format!("{base}?show={word}") };
			(chip(label, &href, value == show, None))
		}
	};
	chip_group("Show", &chips)
}

/// The shape that goes with the severity's word.
fn severity_shape(severity: Severity) -> Status {
	match severity {
		Severity::Critical => Status::Failed,
		Severity::Warning => Status::Unreachable,
		Severity::Info => Status::Stopped,
	}
}

fn item(team: TeamId, note: &FeedItem, now: OffsetDateTime) -> Markup {
	let severity = Severity::from_rank(note.severity);
	let read = format!(
		"@post({})",
		js_string(&format!("{}/{}/read", url(team), note.id))
	);
	html! {
		li class="ui-note" data-unread[note.unread] {
			(state_mark(severity_shape(severity), severity.label()))
			div class="ui-note-main" {
				h2 class="ui-note-title" {
					(note.title)
					@if note.unread { (badge(Tone::Warning, "New")) }
				}
				@if !note.body.is_empty() { p class="ui-note-body" { (note.body) } }
				div class="ui-note-meta" {
					(relative_time(note.last_at, now))
					@if note.count > 1 { span { "Happened " (note.count) " times" } }
				}
			}
			div class="ui-note-act" {
				@if let Some(link) = local(note.link.as_deref()) {
					(Button::link("Open", link).size(Size::Small))
				}
				@if note.unread {
					(Button::new("Mark read")
						.variant(Variant::Ghost)
						.size(Size::Small)
						.attr("data-on:click", &read))
				}
			}
		}
	}
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(Filter { show }): Query<Filter>,
) -> Result<Markup, Response> {
	let items = service::feed(&s.db, ctx.user.id, ctx.team.id, LIMIT)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let unread = items.iter().filter(|i| i.unread).count();
	let now = OffsetDateTime::now_utc();
	let read_all = format!(
		"@post({})",
		js_string(&format!("{}/read-all", url(ctx.team.id)))
	);
	let manage = ctx.perms.can(Action::Read, Resource::Notification);
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Notifications" }
					p class="ui-lede" {
						"What happened in " (ctx.team.name) ": deploys, servers, backups, alerts. "
						"Where else it is sent is decided by rules."
					}
				}
				div class="flex flex-wrap gap-2" {
					@if unread > 0 {
						(Button::new("Mark all as read")
							.icon(icons::CHECK)
							.attr("data-on:click", &read_all))
					}
					@if manage {
						(Button::link("Channels and rules", &format!("/teams/{}/settings/notifications", ctx.team.id))
							.icon(glyph("settings")))
					}
				}
			}
			@if items.is_empty() {
				(empty_state(
					"bell",
					"Nothing yet.",
					Some("Failed deploys, unreachable servers, backups and metric alerts show up here."),
					None,
				))
			} @else {
				(filters(ctx.team.id, show))
				(Card::new()
					.flush()
					.title("In the bell")
					.description("The newest 100 events, read and unread.")
					.body(html! {
						div class="ui-card-table" {
							ul class="ui-notes" {
								@for note in items.iter().filter(|i| show.keeps(i)) { (item(ctx.team.id, note, now)) }
							}
							@if !items.iter().any(|i| show.keeps(i)) {
								p class="ui-note-none" { "Nothing matches this filter." }
							}
						}
					}))
			}
		}
	};
	Ok(app_page(
		&ctx,
		"Notifications",
		&[("Notifications", None)],
		&body,
	))
}

async fn read_all(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	match service::mark_all_read(&s.db, ctx.user.id, ctx.team.id).await {
		Ok(()) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn read_one(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, event)): Path<(TeamId, NotificationEventId)>,
) -> Response {
	match service::mark_read(&s.db, ctx.user.id, ctx.team.id, event).await {
		Ok(()) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => sse::signals(&json!({ "_error": error::message(&e) })).into_response(),
	}
}
