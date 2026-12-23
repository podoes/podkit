//! Scheduled jobs: every task of the team's projects in one read-only table.

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::task_table;
use crate::components::{card, card_content, card_section, empty_state};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::logs::{Monitoring, monitoring_tabs};
use podkit_core::cron::service;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/cron", get(page))
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let tasks = service::list_team(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Scheduled jobs" }
					p class="ui-lede" { "Every cron job across the team's apps." }
				}
			}
			(monitoring_tabs(&ctx, Monitoring::Jobs))
			@if tasks.is_empty() {
				(empty_state(
					"clock",
					"No scheduled jobs yet.",
					Some("Add one from an application's Cron tab, or from a project's scheduled tasks."),
					None,
				))
			} @else {
				(card(&html! {
					(card_section("Jobs", None, None))
					(card_content(&task_table(&ctx, "team-cron-table", "Scheduled jobs of this team", tasks.iter().map(|t| (&t.view, Some(t.project.as_str()))))))
				}))
			}
		}
	};
	Ok(app_page(
		&ctx,
		"Scheduled jobs",
		&[("Scheduled jobs", None)],
		&body,
	))
}
