//! The Security page: what scanning found in the application's image. The page body is
//! `pages::security::content`, shared by every kind of resource.

use chadcn::Label;
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use maud::Render;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{Tab, access, app_url, forbid_unless_allowed, load, page};
use crate::components::{later_controls, soon_tag};
use crate::extract::TeamCtx;
use crate::pages::security::{self, TabQuery};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::scanning::Subject;
use podkit_core::state::AppState;

const APP: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}";

pub fn router() -> Router<AppState> {
	Router::new().route(&format!("{APP}/security"), get(security_page))
}

/// What the container could be held to. Designed, with no setting behind it yet, so nothing
/// is ticked: a tick would claim a protection nobody applied from here.
fn hardening_card() -> Markup {
	let body = later_controls(
		"hardening",
		&html! {
			div class="flex flex-col gap-4" {
				@for (name, title, help) in [
					("rootless", "Rootless container", None),
					("read_only_root", "Read-only root filesystem", Some("Turn on if the app writes only to volumes and /tmp.")),
					("drop_capabilities", "Drop all Linux capabilities", None),
					("no_new_privileges", "No new privileges", None),
				] {
					(hardening(name, title, help))
				}
			}
		},
	);
	Card::new()
		.flush()
		.title("Container hardening")
		.action(soon_tag())
		.body(body)
		.render()
}

fn hardening(name: &str, title: &str, help: Option<&str>) -> Markup {
	let mut check = Checkbox::new(Label(title), name);
	if let Some(help) = help {
		check = check.help(help);
	}
	check.render()
}

async fn security_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Query(query): Query<TabQuery>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Security)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let page_url = format!("{}/security", app_url(ctx.team.id, project.id, app.id));
	let content = security::content(
		&s,
		&ctx,
		project.id,
		Subject::Application(app.id),
		&page_url,
		&query,
	)
	.await?;
	// What Traefik does to requests, for someone who may see the domains.
	let rules = if ctx.perms.can(Action::Read, Resource::Domain) {
		podkit_core::access_rules::service::get(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
			.await
			.ok()
	} else {
		None
	};
	let base = app_url(ctx.team.id, project.id, app.id);
	let content = html! {
		(content)
		(hardening_card())
		@if let Some(rules) = &rules { (access::security_card(&base, rules)) }
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Security, &content).await)
}
