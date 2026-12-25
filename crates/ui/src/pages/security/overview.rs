//! The team's Security overview: a card for each check podkit can really make, the image scans
//! of every resource (riskiest first) and the latest of the audit log. A **Monitor** surface:
//! what is the state, which resource needs a look. The resource's own Security tab has the
//! findings.

use axum::extract::State;
use axum::response::Response;
use chadcn::Attributes;
use chadcn_components::button::{Button, Size};
use chadcn_components::card::Card;
use maud::{Markup, Render, html};

use super::tab_url;
use crate::components::{
	audit_table, empty_state, icon, later_controls, later_notice, security_badge, soon_tag,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use podkit_core::audit::Event;
use podkit_core::audit::service::Filter;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::scanning::BadgeState;
use podkit_core::scanning::service::{self, OverviewRow};
use podkit_core::servers::{self, service as server_service};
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
	tile(html! {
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
	})
}

/// One tile of the two grids: a mark, what it is about and how it stands.
fn tile(body: Markup) -> Markup {
	html! {
		li { (Card::new().flush().class("ui-scan-card").body(body)) }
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

/// One check's result, as its card says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
	Pass,
	Warning,
	Unknown,
}

impl Verdict {
	const fn look(self) -> (&'static str, &'static str, &'static str) {
		match self {
			Self::Pass => ("ok", "check", "Pass"),
			Self::Warning => ("warn", "triangle-alert", "Warning"),
			Self::Unknown => ("none", "clock", "Not checked"),
		}
	}
}

fn check_card(verdict: Verdict, title: &str, detail: &str) -> Markup {
	let (state, glyph, word) = verdict.look();
	tile(html! {
		span class="ui-scan-mark" data-state=(state) aria-hidden="true" { (icon(glyph)) }
		div class="ui-scan-id" {
			h2 { (title) }
			p { (detail) }
		}
		span class="text-sm text-muted-foreground" { (word) }
	})
}

/// Whether Podman runs rootless on each server, from what the agents last said. A server whose
/// agent has not said keeps the check from passing.
fn rootless_card(servers: &[(String, Option<bool>)]) -> Markup {
	let title = "Containers run rootless";
	let rootful: Vec<&str> = servers
		.iter()
		.filter(|(_, r)| *r == Some(false))
		.map(|(name, _)| name.as_str())
		.collect();
	let unknown = servers.iter().filter(|(_, r)| r.is_none()).count();
	if !rootful.is_empty() {
		let detail = format!("Rootful Podman on {}", rootful.join(", "));
		check_card(Verdict::Warning, title, &detail)
	} else if servers.is_empty() {
		check_card(Verdict::Unknown, title, "No servers yet")
	} else if unknown > 0 {
		let detail = format!("{unknown} of {} servers have not said", servers.len());
		check_card(Verdict::Unknown, title, &detail)
	} else {
		let detail = format!("Rootless on all {} servers", servers.len());
		check_card(Verdict::Pass, title, &detail)
	}
}

/// What the image scans add up to: a warning while a finding needs action, a pass only once
/// every resource has been scanned.
fn images_card(rows: &[OverviewRow]) -> Markup {
	let title = "Image vulnerabilities";
	let act = rows.iter().filter(|r| r.badge.counts.act_now > 0).count();
	let verdict = if act > 0 {
		Verdict::Warning
	} else if !rows.is_empty() && rows.iter().all(|r| r.badge.state == BadgeState::Clean) {
		Verdict::Pass
	} else {
		Verdict::Unknown
	};
	check_card(verdict, title, &summary(rows))
}

/// The scans of every resource. Open while something needs action.
fn scans(ctx: &TeamCtx, rows: &[OverviewRow]) -> Markup {
	let act = rows.iter().any(|r| r.badge.counts.act_now > 0);
	let body = html! {
		details open[act] {
			summary class="cn-card-head" { h2 class="cn-card-title" { "Image scans by resource" } }
			div class="cn-card-body" {
				p class="ui-lede" { "Every image is scanned when it deploys and again each day. A finding warns; it never blocks a deploy." }
				ul class="ui-scan-grid" {
					@for row in rows { (resource(ctx, row)) }
				}
			}
		}
	};
	Card::new()
		.flush()
		.class("ui-sec-scans")
		.body(body)
		.render()
}

fn audit_card(ctx: &TeamCtx, events: &[Event]) -> Markup {
	let log = format!("/teams/{}/settings/audit", ctx.team.id);
	let export = format!("{log}/export");
	let body = html! {
		@if events.is_empty() {
			p class="text-sm text-muted-foreground" { "Nothing yet." }
		} @else {
			(audit_table("security-audit", "Latest audit events", ctx.team.id, events))
			p class="cn-help" { a href=(log) class="ui-link" { "See the whole audit log" } }
		}
	};
	Card::new()
		.title("Audit log")
		.action(
			Button::link("Export", &export)
				.size(Size::Small)
				.class("ui-icon-lead")
				.trailing(icon("download"))
				.render(),
		)
		.body(body)
		.render()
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
	let rootless = if ctx.perms.can(Action::Read, Resource::Server) {
		let list = server_service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.map_err(|e| error::page(&ctx, &e))?;
		let mut facts = Vec::with_capacity(list.len());
		for server in list {
			let podman = servers::podman_facts(&s.db, server.id)
				.await
				.map_err(|e| error::page(&ctx, &e.into()))?;
			facts.push((server.name, podman.rootless));
		}
		Some(facts)
	} else {
		None
	};
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Security" }
					p class="ui-lede" { "What podkit can check on your servers and images." }
				}
				div class="ui-page-actions" {
					// Scanning everything at once has no backend; a resource's Security tab scans it.
					(later_controls("scan-all", &html! {
						(Button::new("Run scan")
							.class("ui-icon-lead")
							.trailing(html! { (icon("shield")) (soon_tag()) }))
					}))
				}
			}
			ul class="ui-scan-grid" aria-label="Checks" {
				@if let Some(rootless) = &rootless { (rootless_card(rootless)) }
				(images_card(&rows))
			}
			(later_notice("Checks for SELinux, open ports, secrets at rest and TLS on every public domain.", None))
			@if rows.is_empty() {
				(empty_state(
					"shield",
					"Nothing to scan yet",
					Some("Applications, databases, models and stacks show up here once they exist."),
					None,
				))
			} @else {
				(scans(&ctx, &rows))
			}
			@if let Some(events) = &events { (audit_card(&ctx, events)) }
		}
	};
	Ok(app_page(&ctx, "Security", &[("Security", None)], &body))
}
