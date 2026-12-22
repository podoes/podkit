//! The team's Security overview: every resource that can be scanned as a card, the riskiest
//! first, then the latest of the audit log. A **Monitor** surface: what is the state, which
//! resource needs a look. It lists; the resource's own Security tab has the findings.

use axum::extract::State;
use axum::response::Response;
use maud::{Markup, html};

use super::tab_url;
use crate::components::{
	Size, Variant, audit_table, card, card_content, card_section, empty_state, icon, link_button,
	security_badge,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use podkit_core::audit::Event;
use podkit_core::audit::service::Filter;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::scanning::BadgeState;
use podkit_core::scanning::service::{self, OverviewRow};
use podkit_core::state::AppState;

/// How many audit events the page shows; the rest are on the log's own page.
const EVENTS: i64 = 8;

/// The mark of a scan state: the word beside it is in the badge.
const fn mark(state: BadgeState) -> (&'static str, &'static str) {
	match state {
		BadgeState::Clean => ("ok", "check"),
		BadgeState::Found(_) | BadgeState::Failed => ("warn", "triangle-alert"),
		BadgeState::None | BadgeState::Scanning => ("none", "clock"),
	}
}

fn resource(ctx: &TeamCtx, r: &OverviewRow) -> Markup {
	let href = tab_url(ctx.team.id, r.project_id, r.subject);
	let (state, glyph) = mark(r.badge.state);
	html! {
		li class="ui-card ui-scan-card" {
			span class="ui-scan-mark" data-state=(state) aria-hidden="true" { (icon(glyph)) }
			div class="ui-scan-id" {
				h2 { a href=(href) { (r.name) } }
				p { (r.kind_label) " \u{b7} " (r.project_name) }
			}
			@if r.badge.state == BadgeState::None {
				span class="text-sm text-muted-foreground" { "Not scanned yet" }
			} @else {
				(security_badge(&r.badge, Some(&href)))
			}
		}
	}
}

/// A sentence for the top of the page: how many need attention first.
fn summary(rows: &[OverviewRow]) -> String {
	let act = rows.iter().filter(|r| r.badge.counts.act_now > 0).count();
	let scanned = rows
		.iter()
		.filter(|r| r.badge.state != BadgeState::None)
		.count();
	match (act, scanned) {
		(0, 0) => "Nothing has been scanned yet.".to_owned(),
		(0, n) => format!("{n} scanned, none that needs action now."),
		(a, n) => format!("{a} of {n} scanned need action now."),
	}
}

fn audit_card(ctx: &TeamCtx, events: &[Event]) -> Markup {
	let log = format!("/teams/{}/settings/audit", ctx.team.id);
	let export = link_button(
		Variant::Outline,
		Size::Sm,
		&format!("{log}/export"),
		&html! { (icon("download")) "Export" },
	);
	card(&html! {
		(card_section("Audit log", None, Some(&export)))
		@if events.is_empty() {
			(card_content(&html! { p class="text-sm text-muted-foreground" { "Nothing yet." } }))
		} @else {
			(card_content(&audit_table("security-audit", "Latest audit events", ctx.team.id, events)))
			(card_content(&html! { p class="ui-hint" { a href=(log) class="ui-link" { "See the whole audit log" } } }))
		}
	})
}

pub(super) async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let rows = service::overview(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let events = if ctx.perms.can(Action::Read, Resource::Audit) {
		Some(
			podkit_core::audit::service::list(
				&s.db,
				ctx.user.id,
				ctx.team.id,
				&Filter::default(),
				EVENTS,
			)
			.await
			.map_err(|e| error::page(&ctx, &e))?,
		)
	} else {
		None
	};
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Security" }
					p class="ui-lede" {
						"Every image is scanned when it deploys and again each day. A finding warns; it never blocks a deploy. "
						(summary(&rows))
					}
				}
			}
			@if rows.is_empty() {
				(empty_state(
					"shield",
					"Nothing to scan yet",
					Some("Applications, databases, models and stacks show up here once they exist."),
					None,
				))
			} @else {
				ul class="ui-scan-grid" {
					@for row in &rows { (resource(&ctx, row)) }
				}
			}
			@if let Some(events) = &events { (audit_card(&ctx, events)) }
		}
	};
	Ok(app_page(&ctx, "Security", &[("Security", None)], &body))
}
