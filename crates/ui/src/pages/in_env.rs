//! A page about one environment of a project: the checks it makes and its shell.

use axum::response::Response;
use maud::Markup;

use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::environments::{self, Environment};
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;

/// The project and environment a page is about.
pub struct InEnv {
	pub project: Project,
	pub env: Environment,
}

impl InEnv {
	/// The environment `slug` of the team's `project`, for a caller who may do `action` on
	/// `resource`. Anything of another team or project is not found.
	pub async fn load(
		s: &AppState,
		ctx: &TeamCtx,
		project: ProjectId,
		slug: &str,
		(action, resource): (Action, Resource),
	) -> Result<Self, Response> {
		let fail = |e: ServerError| error::page(ctx, &e);
		let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
			.await
			.map_err(fail)?;
		let env = environments::service::list(&s.db, ctx.user.id, ctx.team.id, project.id)
			.await
			.map_err(fail)?
			.into_iter()
			.find(|e| e.slug == slug)
			.ok_or_else(|| fail(ServerError::EnvironmentNotFound))?;
		if !ctx.perms.can(action, resource) {
			return Err(fail(ServerError::Forbidden));
		}
		Ok(Self { project, env })
	}

	/// The environment's page.
	pub fn url(&self, team: TeamId) -> String {
		format!(
			"/teams/{team}/projects/{}/{}",
			self.project.id, self.env.slug
		)
	}

	/// `body` in the shell, under Projects / project / `last`.
	pub fn page(&self, ctx: &TeamCtx, title: &str, last: &str, body: &Markup) -> Markup {
		let crumbs: Vec<Crumb<'_>> = vec![
			("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
			(self.project.name.as_str(), Some(self.url(ctx.team.id))),
			(last, None),
		];
		app_page(ctx, title, &crumbs, body)
	}
}
