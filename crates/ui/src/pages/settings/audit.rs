//! Settings → Audit log: who did what, when, with filters, a CSV export, and how long the team
//! keeps its events.
//!
//! The filters are a plain `GET` form, so a filtered view is a link and works without
//! scripts. The table, the paging (`before` is the last event of the page) and the export all
//! read the same query. Reading needs `read audit` (owner and admin by default); the
//! retention form needs `update team` and, like every settings form, ends in the save bar.

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::data_table::DataTable;
use chadcn_components::date_range::DateRange;
use chadcn_components::field::{Input, InputKind, SelectField};
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use time::macros::format_description;
use time::{Date, Duration, OffsetDateTime, Time};

use super::frame::settings_crumbs;
use crate::components::{
	AUDIT_COLUMNS, Tone, audit_cells, empty_state, glyph, save_bar, save_bar_saved,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::audit::service::{self, Filter, PAGE, RETENTION_RANGE};
use podkit_core::audit::{ActorKind, Event};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{AuditEventId, TeamId, UserId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/settings/audit",
			get(page).post(set_retention),
		)
		.route("/teams/{team_id}/settings/audit/export", get(export))
}

/// The filter form's fields, as the address carries them. An empty field is "any".
#[derive(Debug, Default, Deserialize)]
struct Params {
	#[serde(default)]
	actor: String,
	#[serde(default)]
	kind: String,
	#[serde(default)]
	action: String,
	#[serde(default)]
	target: String,
	#[serde(default)]
	since: String,
	#[serde(default)]
	until: String,
	#[serde(default)]
	before: String,
}

fn day(raw: &str, name: &str) -> Result<Option<Date>, ServerError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	Date::parse(raw, format_description!("[year]-[month]-[day]"))
		.map(Some)
		.map_err(|_| ServerError::Validation(format!("{name} must be a date like 2026-11-20.")))
}

impl Params {
	fn filter(&self) -> Result<Filter, ServerError> {
		let number = |s: &str, name: &str| -> Result<Option<i64>, ServerError> {
			let s = s.trim();
			if s.is_empty() {
				return Ok(None);
			}
			s.parse()
				.map(Some)
				.map_err(|_| ServerError::Validation(format!("{name} must be a number.")))
		};
		let actor_kind = match self.kind.trim() {
			"" => None,
			k => Some(ActorKind::parse(k).ok_or_else(|| {
				ServerError::Validation("Who is user, token, system or mcp.".to_owned())
			})?),
		};
		let blank = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
		Ok(Filter {
			actor: number(&self.actor, "Person")?.map(UserId),
			actor_kind,
			action: blank(&self.action),
			target_kind: blank(&self.target),
			target_id: None,
			// A day is the whole day, in UTC, the zone the table shows.
			since: day(&self.since, "From")?.map(|d| d.with_time(Time::MIDNIGHT).assume_utc()),
			until: day(&self.until, "To")?
				.map(|d| d.with_time(Time::MIDNIGHT).assume_utc() + Duration::DAY),
			before: number(&self.before, "Page")?.map(AuditEventId),
		})
	}

	/// The address of the same view with `before` set, for the next page.
	fn query(&self, before: Option<AuditEventId>) -> String {
		let mut out = url::form_urlencoded::Serializer::new(String::new());
		for (k, v) in [
			("actor", &self.actor),
			("kind", &self.kind),
			("action", &self.action),
			("target", &self.target),
			("since", &self.since),
			("until", &self.until),
		] {
			if !v.trim().is_empty() {
				out.append_pair(k, v.trim());
			}
		}
		if let Some(b) = before {
			out.append_pair("before", &b.0.to_string());
		}
		out.finish()
	}
}

fn url(team: TeamId) -> String {
	format!("/teams/{team}/settings/audit")
}

async fn page(State(s): State<AppState>, ctx: TeamCtx, Query(p): Query<Params>) -> Response {
	let base = url(ctx.team.id);
	let filter = match p.filter() {
		Ok(f) => f,
		Err(e) => return error::page(&ctx, &e),
	};
	// One more than a page, to know whether there is a next one.
	let mut events = match service::list(&s.db, ctx.user.id, ctx.team.id, &filter, PAGE + 1).await {
		Ok(e) => e,
		Err(e) => return error::page(&ctx, &e),
	};
	let more = i64::try_from(events.len()).is_ok_and(|n| n > PAGE);
	events.truncate(usize::try_from(PAGE).unwrap_or(50));
	let actions = service::actions(&s.db, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	// Who can be filtered on: the people of the team, when this person may see them.
	let people = if ctx.perms.can(Action::Read, Resource::Membership) {
		podkit_core::members::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.unwrap_or_default()
	} else {
		Vec::new()
	};
	let days = service::retention(&s.db, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or(365);
	let can_set = ctx.perms.can(Action::Update, Resource::Team);
	let filtered = !p.query(None).is_empty();
	let export = format!("{base}/export?{}", p.query(None));
	let next = events
		.last()
		.filter(|_| more)
		.map(|e| format!("{base}?{}", p.query(Some(e.id))));

	let table = AUDIT_COLUMNS
		.into_iter()
		.fold(
			DataTable::new(Id::new("audit-events"), Label("Audit events")),
			DataTable::column,
		)
		.stacked()
		.toolbar(filters(&p, &people, &actions, &base))
		.empty(empty_state(
			"history",
			if filtered {
				"Nothing matches."
			} else {
				"Nothing yet."
			},
			Some(if filtered {
				"No event fits these filters."
			} else {
				"Changes made from now on show up here."
			}),
			None,
		))
		.footer(html! {
			@if let Some(next) = &next {
				div { (Button::link("Older events", next)) }
			}
		});
	// No row can be selected, so none needs a key.
	let table = events.iter().fold(table, |table, e| {
		table.row("", Label(&e.summary), audit_cells(ctx.team.id, e))
	});

	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Audit log" }
					p class="ui-lede" { "Every change made in this team: who made it, from where, and what changed. Secrets are never recorded, only that they changed." }
				}
				div class="ui-page-actions" {
					(Button::link("Export CSV", &export)
						.icon(glyph("download"))
						.flag("download"))
				}
			}
			(table)
			(retention_card(&base, days, can_set))
		}
	};
	let crumbs = settings_crumbs(&ctx, "Audit log");
	app_page(&ctx, "Audit log", &crumbs, &body).into_response()
}

fn filters(
	p: &Params,
	people: &[podkit_core::members::MemberDetail],
	actions: &[String],
	base: &str,
) -> Markup {
	let ids: Vec<String> = people.iter().map(|m| m.user_id.0.to_string()).collect();
	let person = ids.iter().zip(people).fold(
		SelectField::new(Label("Person"), "actor").option("", "Anyone"),
		|select, (id, m)| select.option(id, &m.display_name),
	);
	let through = SelectField::new(Label("Through"), "kind")
		.option("", "Anything")
		.option("user", "A person signed in")
		.option("token", "An API token")
		.option("mcp", "An MCP client")
		.option("system", "podkit itself");
	let action = actions.iter().fold(
		SelectField::new(Label("Action"), "action").option("", "Any action"),
		|select, a| select.option(a, a),
	);
	let today = OffsetDateTime::now_utc().date();
	let month = today - Duration::days(i64::from(today.day()) - 1);
	let last = month - Duration::DAY;
	let named = [
		("Last 7 days", today - Duration::days(6), today),
		("Last 30 days", today - Duration::days(29), today),
		("This month", month, today),
		(
			"Last month",
			last - Duration::days(i64::from(last.day()) - 1),
			last,
		),
	]
	.map(|(name, from, to)| (name, from.to_string(), to.to_string()));
	let period = named.iter().fold(
		DateRange::new(Label("Period"), "since", "until")
			.placeholder("Any time")
			.value(&p.since, &p.until),
		|range, (name, from, to)| range.preset(name, from, to),
	);
	html! {
		form method="get" action=(base) {
			div class="ui-audit-filters" {
			(person.selected(&p.actor))
			(through.selected(&p.kind))
			(action.selected(&p.action))
			(Input::new(Label("Resource"), "target")
				.value(&p.target)
				.placeholder("application, server…")
				.autocomplete("off")
				.attr("maxlength", 40))
			(period)
			div class="ui-audit-filters-act" {
				(Button::new("Filter").variant(Variant::Primary).submit())
				(Button::link("Clear", base).variant(Variant::Ghost))
			}
			}
		}
	}
}

fn retention_card(base: &str, days: i32, can_set: bool) -> Markup {
	let signals = format!("{{days: {days}, _error: ''}}");
	let body = html! {
		@if can_set {
			form class="flex flex-col gap-4" data-signals=(signals)
				method="post" "data-on:submit"={ "evt.preventDefault(); @post(" (js_string(base)) ")" } {
				(Input::new(Label("Keep events for (days)"), "days")
					.kind(InputKind::Number)
					.required()
					.class("max-w-xs")
					.attr("inputmode", "numeric")
					.attr("min", RETENTION_RANGE.start())
					.attr("max", RETENTION_RANGE.end())
					.flag("data-bind:days"))
				(save_bar(&["days"]))
			}
		} @else {
			p class="text-sm" { "Events are kept for " (days) " days." }
			p class="mt-2 text-sm text-muted-foreground" { "Only people who can update the team may change this." }
		}
	};
	Card::new()
		.title("Retention")
		.description("How long events are kept. Older ones are deleted by the daily cleanup.")
		.body(body)
		.render()
}

#[derive(Deserialize)]
struct RetentionSignals {
	days: i32,
}

async fn set_retention(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: tower_cookies::Cookies,
	ReadSignals(sig): ReadSignals<RetentionSignals>,
) -> Response {
	match service::set_retention(&s, ctx.user.id, ctx.team.id, sig.days).await {
		Ok(()) => {
			shell::flash(&cookies, Tone::Success, "Retention saved.");
			sse::signals(&serde_json::json!({ "_error": "" }))
				.and(save_bar_saved())
				.and(sse::redirect(&url(ctx.team.id)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn export(State(s): State<AppState>, ctx: TeamCtx, Query(p): Query<Params>) -> Response {
	let filter = match p.filter() {
		Ok(f) => f,
		Err(e) => return error::page(&ctx, &e),
	};
	match service::export(&s, ctx.user.id, ctx.team.id, &filter).await {
		Ok(csv) => {
			let stamp = OffsetDateTime::now_utc().date();
			(
				[
					(header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
					(
						header::CONTENT_DISPOSITION,
						format!(
							"attachment; filename=\"audit-{}-{stamp}.csv\"",
							ctx.team.slug
						),
					),
					(header::CACHE_CONTROL, "no-store".to_owned()),
				],
				csv,
			)
				.into_response()
		}
		Err(e) => error::page(&ctx, &e),
	}
}

/// The latest events about one resource, for its page's Activity card. A person who may not
/// read the log gets `None`, and the page shows no card.
pub async fn activity(
	s: &AppState,
	ctx: &TeamCtx,
	target_kind: &str,
	target_id: i64,
) -> Option<(Vec<Event>, String)> {
	if !ctx.perms.can(Action::Read, Resource::Audit) {
		return None;
	}
	let filter = Filter {
		target_kind: Some(target_kind.to_owned()),
		target_id: Some(target_id),
		..Filter::default()
	};
	let events = service::list(&s.db, ctx.user.id, ctx.team.id, &filter, 10)
		.await
		.ok()?;
	let all = format!("{}?target={target_kind}", url(ctx.team.id));
	Some((events, all))
}
