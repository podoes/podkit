//! The Failover & sleep page: what happens to the application when its server is down, and when
//! nobody asks for it. Each is one setting with a form of its own (`failover`, `sleep`), so
//! they share a page. The pages they used to have lead here.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{
	AppPath, Tab, app_url, failover, forbid_unless_allowed, load, page, saved_slot, sleep,
};
use crate::extract::TeamCtx;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/availability",
		get(availability_page),
	)
}

async fn availability_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Availability)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let content = html! {
		(saved_slot(&ctx, &app_url(ctx.team.id, project.id, app.id), false))
		(failover::section(&s, &ctx, &app).await?)
		(sleep::section(&s, &ctx, &app).await?)
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Availability, &content).await)
}
