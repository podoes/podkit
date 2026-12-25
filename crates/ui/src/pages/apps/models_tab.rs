//! The Models & MCP page: the models this application reaches through the gateway, what it used
//! of them in the last day, and unlinking one; then its MCP servers (`mcp_tab`).
//!
//! Linking is done from the model's own page (it owns the key, the served name and the
//! preview of what changes), so the button here leads there.

use crate::pages::project_url;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use maud::{Markup, html};

use super::{Tab, app_url, load, mcp_tab, page};
use crate::components::{
	LogoSize, Size, Stat, Tone, Variant, badge, button_class, card, card_content, card_section,
	dialog, dialog_cancel, dialog_open_button, empty_state, icon, link_button, logo, stat_strip,
	table,
};
use crate::extract::TeamCtx;
use crate::pages::projects::cards::status_line;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::ApplicationView;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, ModelId, ProjectId, TeamId};
use podkit_core::links::service as links;
use podkit_core::links::{AppUsage, Link};
use podkit_core::projects::overview::ResourceStatus;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	const A: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}/models";
	Router::new()
		.route(A, get(models_page))
		.route(&format!("{A}/{{model_id}}/unlink"), post(unlink))
}

/// The id of the dialog that confirms unlinking `model`.
fn unlink_dialog(model: ModelId) -> String {
	format!("unlink-model-{model}")
}

/// `#linked-models`: the links and their dialogs, which an unlink patches.
fn links_region(ctx: &TeamCtx, app: &ApplicationView, linked: &[Link]) -> Markup {
	let project = app.project_id;
	let base = app_url(ctx.team.id, project, app.id);
	let models = format!("{}/models", project_url(ctx.team.id, project));
	let can_browse = ctx.perms.can(Action::Create, Resource::Model);
	let can_unlink = ctx.perms.can(Action::Update, Resource::Application);
	let catalog = format!("/teams/{}/models/catalog?project={project}", ctx.team.id);
	let rows: Vec<Vec<Markup>> = linked
		.iter()
		.map(|link| {
			let href = format!("{models}/{}", link.model_id);
			vec![
				html! {
					span class="flex min-w-0 items-center gap-3" {
						(logo("huggingface", LogoSize::Sm))
						span class="flex min-w-0 flex-col" {
							span class="flex flex-wrap items-center gap-2" {
								a class="break-words underline" href=(href) { (link.name) }
								@if link.is_default { (badge(Tone::Neutral, "default")) }
							}
							span class="ui-hint break-all" { "served as " code class="font-mono" { (link.served_name) } }
						}
					}
				},
				badge(Tone::Neutral, "gateway"),
				status_line(ResourceStatus::Model(link.status)),
				html! {
					@if can_unlink {
						(dialog_open_button(
							&unlink_dialog(link.model_id),
							&button_class(Variant::Ghost, Size::Sm),
							&html! { "Unlink" },
						))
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
	let lead = format!(
		"Each link gives {} the model's address and a key of its own, through the gateway. Changes apply on the next deploy.",
		app.name
	);
	html! {
		div id="linked-models" {
			(card(&html! {
				(card_section("Linked models", Some(&lead), browse.as_ref()))
				@if rows.is_empty() {
					(empty_state(
						"brain",
						"No model is linked to this application.",
						Some("Open a model and link this application to let it call the model through the gateway."),
						can_browse.then(|| link_button(Variant::Outline, Size::Md, &catalog, &html! { "Browse the model catalog" })).as_ref(),
					))
				} @else {
					div class="ui-card-table" { (table("models-table", "Linked models", &["Model", "Through", "Status", ""], &rows)) }
				}
			}))
			@if can_unlink {
				@for link in linked {
					(dialog(
						&unlink_dialog(link.model_id),
						&format!("Unlink {}?", link.name),
						Some(&format!(
							"The key {} holds for this model stops working, so its calls to it are refused. Its variables go away with the next deploy.",
							app.name
						)),
						&html! {
							p class="text-sm text-destructive" role="alert" "data-show"="$_models_error" "data-text"="$_models_error" style="display: none" {}
						},
						&html! {
							(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Keep the link" }))
							button type="button" class=(button_class(Variant::Destructive, Size::Md))
								"data-on:click"=(format!("@post({})", js_string(&format!("{base}/models/{}/unlink", link.model_id))))
								data-busy-label="Unlinking\u{2026}" { "Unlink" }
						},
					))
				}
			}
		}
	}
}

/// `1.2M`, `3,120`: a count at the size a figure has room for.
fn count(n: i64) -> String {
	match n {
		1_000_000.. => format!("{:.1}M", n as f64 / 1_000_000.0),
		10_000.. => format!("{:.1}k", n as f64 / 1000.0),
		_ => n.to_string(),
	}
}

fn usage_card(app: &ApplicationView, used: &AppUsage) -> Markup {
	let (requests, input, output) = (
		count(used.requests_24h),
		count(used.input_24h),
		count(used.output_24h),
	);
	card(&html! {
		(card_section(&format!("Usage from {}", app.name), Some("The last 24 hours, over every model."), None))
		(card_content(&stat_strip(
			"Model usage",
			&[
				Stat { label: "Requests", value: &requests, sub: None },
				Stat { label: "Tokens in", value: &input, sub: None },
				Stat { label: "Tokens out", value: &output, sub: None },
			],
		)))
	})
}

/// The models linked to the application and what it used of them.
async fn models_section(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
) -> Result<Markup, Response> {
	let linked = links::list(s, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let used = links::app_usage(s, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	Ok(html! {
		div class="contents" data-signals="{_models_error: ''}" {
			(links_region(ctx, app, &linked))
		}
		@if !linked.is_empty() || used.requests_24h > 0 { (usage_card(app, &used)) }
	})
}

/// Both are things the application reaches through the gateway, so they share a page; each
/// part is shown to who may read it.
async fn models_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	super::forbid_unless_allowed(&ctx, Tab::Models)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let content = html! {
		@if ctx.perms.can(Action::Read, Resource::Model) { (models_section(&s, &ctx, &app).await?) }
		@if ctx.perms.can(Action::Read, Resource::Application) { (mcp_tab::section(&s, &ctx, &app).await?) }
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Models, &content).await)
}

async fn unlink(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, model)): Path<(TeamId, ProjectId, ApplicationId, ModelId)>,
) -> Response {
	let result = async {
		links::unlink(&s, ctx.user.id, ctx.team.id, project, app, model).await?;
		let found =
			podkit_core::applications::service::get(&s.db, ctx.user.id, ctx.team.id, project, app)
				.await?;
		let linked = links::list(&s, ctx.user.id, ctx.team.id, project, app).await?;
		Ok::<_, podkit_core::error::ServerError>((found, linked))
	}
	.await;
	match result {
		Ok((found, linked)) => sse::patch(&links_region(&ctx, &found, &linked))
			.and(sse::signals(&serde_json::json!({ "_models_error": "" })))
			.and(sse::toast("Unlinked. Redeploy to take its variables away."))
			.into_response(),
		Err(e) => sse::signals(&serde_json::json!({ "_models_error": error::message(&e) }))
			.into_response(),
	}
}
