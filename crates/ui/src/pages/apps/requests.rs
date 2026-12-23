//! The Requests view: every request the proxy served the application. Designed, not built:
//! nothing records requests yet, so the page shows its shape with disabled controls, empty
//! figures and no rows, and says where today's request counts are.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{AppPath, Tab, app_url, forbid_unless_allowed, load, page};
use crate::components::{
	INPUT, LABEL, SELECT, Stat, later_controls, later_notice, later_table, stat_strip,
};
use crate::extract::TeamCtx;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/requests",
		get(requests_page),
	)
}

fn select(label: &str, value: &str) -> Markup {
	html! {
		select class={ (SELECT) " ui-requests-pick" } aria-label=(label) {
			button { selectedcontent {} }
			option { (value) }
		}
	}
}

fn filters() -> Markup {
	html! {
		div class="ui-filter" {
			input class={ (INPUT) " ui-requests-query font-mono" } type="search" aria-label="Filter requests" placeholder="status:5xx path:/v1/*";
			(select("Method", "All methods"))
			(select("Range", "Last hour"))
			button type="button" class="ui-button ui-button-outline" { "Live tail" }
		}
	}
}

fn recording() -> Markup {
	html! {
		div class="flex flex-col gap-4" {
			div class="ui-check-row" {
				input id="record-requests" type="checkbox" switch role="switch" class="ui-switch";
				div class="min-w-0" {
					label for="record-requests" class="ui-check-title" { "Record requests" }
					small { "Method, path, status, time and client address. Never bodies, cookies or headers." }
				}
			}
			label class=(LABEL) {
				"Keep for"
				select class=(SELECT) {
					button { selectedcontent {} }
					option { "7 days" }
				}
			}
			div class="ui-check-row" {
				input id="skip-health" type="checkbox" switch role="switch" class="ui-switch";
				div class="min-w-0" {
					label for="skip-health" class="ui-check-title" { "Skip health checks" }
				}
			}
		}
	}
}

async fn requests_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Requests)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let monitoring = format!("{}/monitoring", app_url(ctx.team.id, project.id, app.id));
	let dash = "\u{2014}";
	let empty = |label| Stat {
		label,
		value: dash,
		sub: None,
	};
	let content = html! {
		(later_notice(
			"Each request the proxy serves this application, with its status and time, and filters to find the failing ones.",
			Some(&html! { "the request and latency charts on " a class="ui-link" href=(monitoring) { "Monitoring" } "." }),
		))
		(later_controls("requests-filters", &filters()))
		(stat_strip("Request figures", &[empty("Requests"), empty("5xx"), empty("p95"), empty("Busiest path")]))
		section class="ui-box" aria-labelledby="requests-title" {
			h2 id="requests-title" class="ui-box-title" { "Requests" }
			(later_table("Requests", &["Time", "Method", "Path", "Status", "Took", "Client"], "No requests are recorded yet."))
		}
		section class="ui-box" aria-labelledby="recording-title" {
			div {
				h2 id="recording-title" class="ui-box-title" { "Recording" }
				p class="ui-box-sub" { "Per application. The proxy would write the log, so the application changes nothing." }
			}
			(later_controls("requests-recording", &recording()))
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Requests, &content).await)
}
