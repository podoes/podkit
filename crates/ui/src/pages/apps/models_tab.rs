//! The Models page: the models this application reaches through the gateway.
//!
//! Linking is done from the model's own page (it owns the key, the served name and the
//! preview of what changes), so this page lists the links and leads there.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{Tab, load, page, project_url};
use crate::components::{
	LogoSize, Size, Tone, Variant, badge, card, card_section, empty_state, icon, link_button, logo,
	table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::pages::projects::cards::status_line;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::links::service as links;
use podkit_core::projects::overview::ResourceStatus;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/models",
		get(models_page),
	)
}

async fn models_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	super::forbid_unless_allowed(&ctx, Tab::Models)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let linked = links::list(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let models = format!("{}/models", project_url(ctx.team.id, project.id));
	let can_browse = ctx.perms.can(Action::Create, Resource::Model);
	let catalog = format!(
		"/teams/{}/models/catalog?project={}",
		ctx.team.id, project.id
	);
	let rows: Vec<Vec<Markup>> = linked
		.iter()
		.map(|link| {
			let href = format!("{models}/{}", link.model_id);
			vec![
				html! {
					span class="flex min-w-0 items-center gap-3" {
						(logo("huggingface", LogoSize::Sm))
						a class="truncate hover:underline" href=(href) { (link.name) }
						@if link.is_default { (badge(Tone::Neutral, "default")) }
					}
				},
				html! { code class="font-mono break-all" { "served as " (link.served_name) } },
				status_line(ResourceStatus::Model(link.status)),
				html! {
					a class="inline-flex items-center gap-1 text-muted-foreground hover:text-foreground hover:underline" href=(href) {
						"Manage" (icon("arrow-up-right"))
					}
				},
			]
		})
		.collect();
	let browse = (can_browse && !rows.is_empty()).then(|| {
		link_button(
			Variant::Outline,
			Size::Sm,
			&catalog,
			&html! { (icon("plus")) "Link a model" },
		)
	});
	let content = card(&html! {
		(card_section(
			"Linked models",
			Some("A linked model is reached through the gateway with this application's own key. Link or unlink one from the model's page; changes apply on the next deploy."),
			browse.as_ref(),
		))
		@if rows.is_empty() {
			(empty_state(
				"brain",
				"No model is linked to this application.",
				Some("Open a model and link this application to let it call the model through the gateway."),
				can_browse.then(|| link_button(Variant::Outline, Size::Md, &catalog, &html! { "Browse the model catalog" })).as_ref(),
			))
		} @else {
			div class="ui-card-table" { (table("models-table", "Linked models", &["Model", "Served as", "Status", ""], &rows)) }
		}
	});
	Ok(page(&s, &ctx, &project, &app, Tab::Models, &content).await)
}
