//! The Networks page: the networks this application is on, and attaching others. The panel
//! and its two actions are shared with the other resource pages (`pages::networks::panel`).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{Tab, load, page};
use crate::components::{card, card_content, card_section, soon_tag};
use crate::extract::TeamCtx;
use crate::pages::networks::panel;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::networks::ResourceKind;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/networks",
		get(networks_page),
	)
}

/// What other resources of the project need to call this one. A stable private hostname and
/// an egress rule are designed and not built.
fn inside(port: i32) -> Markup {
	card(&html! {
		(card_section("Inside the project", None, None))
		(card_content(&html! {
			dl class="ui-fact-cols" {
				div { dt { "Ports" } dd { code { (port) "/tcp" } } }
				div { dt { "Private hostname" } dd { (soon_tag()) } }
				div { dt { "Egress rules" } dd { (soon_tag()) } }
			}
		}))
	})
}

async fn networks_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	super::forbid_unless_allowed(&ctx, Tab::Networks)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let content = panel::content(&s, &ctx, project.id, ResourceKind::Application, app.id.0).await?;
	let content = html! { (content) (inside(app.container_port)) };
	Ok(page(&s, &ctx, &project, &app, Tab::Networks, &content).await)
}
