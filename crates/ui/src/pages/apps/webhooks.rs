//! The Webhooks page: the URL a git provider (or, for an image application, a registry or CI
//! job) calls to deploy, and rotating its
//! secret. An image application also has its Auto-update section here (`auto_update_card`),
//! the pull side of the same thing, with the freeze windows that hold it.
//!
//! The secret is shown once, in the response to the request that created or rotated it, and
//! never again: this page holds the URL and the instructions, not the secret. Rotating
//! replaces it at once, so whatever still sends the old one is refused until it is updated.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::icon as icons;
use maud::Render;
use maud::{Markup, html};

use super::create::copy_row;
use super::{
	Tab, app_url, close_dialog, closer, forbid_unless_allowed, load, origin, page, titled,
};
use crate::components::{
	BannerKind, banner, dialog, glyph, later_controls, later_notice, later_table, signal_error,
	soon_tag,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::SourceKind;
use podkit_core::applications::service::{self, ApplicationView};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::projects::Project;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/webhooks",
			get(webhooks_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/webhooks/rotate",
			post(rotate),
		)
}

/// The dialog that asks before the secret is replaced.
const ROTATE: Id<'static> = Id::new("webhook-rotate");

/// Webhooks podkit would call itself. Designed, with nothing behind it yet: the team's
/// notification channels are what sends deploy results today.
fn outgoing(team: TeamId) -> Markup {
	let meanwhile = html! {
		a class="ui-link" href=(format!("/teams/{team}/settings/notifications")) { "send deploy results to a notification channel" }
		"."
	};
	let body = html! {
		div class="flex flex-col gap-4" {
			(later_notice("Endpoints of your own that podkit calls when a deploy of this application succeeds or fails.", Some(&meanwhile)))
			(later_controls("webhooks-outgoing", &html! {
				(Button::new("Add endpoint").size(Size::Small).icon(icons::PLUS))
				(later_table("Outgoing webhooks", &["Endpoint", "Events", "Last delivery"], "No endpoints."))
			}))
		}
	};
	Card::new()
		.flush()
		.title("Outgoing")
		.action(soon_tag())
		.body(body)
		.render()
}

/// Where the new secret lands after a rotation. Empty until then.
fn secret_slot(secret: Option<&str>) -> Markup {
	html! {
		div id="webhook-secret" aria-live="polite" {
			@if let Some(secret) = secret {
				div class="flex flex-col gap-3" {
					(copy_row("New webhook secret", secret))
					(banner(BannerKind::Warning, Some("Copy the secret now."), "It is shown only this once and can't be recovered.", None))
				}
			}
		}
	}
}

/// The application, unless it has no webhook: `podkit up` deploys it.
async fn hooked(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Result<(Project, ApplicationView), Response> {
	let (project, app) = load(s, ctx, project, app).await?;
	if app.source_kind == SourceKind::Upload {
		return Err(error::page(ctx, &ServerError::NotFound));
	}
	Ok((project, app))
}

async fn webhooks_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	headers: HeaderMap,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Webhooks)?;
	let (project, app) = hooked(&s, &ctx, project, app).await?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let url = format!("{}/webhooks/deploy/{}", origin(&headers), app.id);
	let rotate = format!("@post({})", js_string(&format!("{base}/webhooks/rotate")));
	// A git application is deployed by a push; an image application by a new image, pushed
	// from a registry or a CI job. Neither is told about the other's world.
	let git = app.source_kind == SourceKind::Git;
	let (title, lead, caller) = if git {
		(
			"Deploy on push",
			"Call this URL from your git provider and podkit deploys the application on every push.",
			"Your git provider",
		)
	} else {
		(
			"Deploy on a new image",
			"Call this URL after you push a new image, from your registry or a CI job, and podkit redeploys the application.",
			"Whatever calls this URL",
		)
	};
	// An image application: auto-update, and the freezes that hold it.
	let auto_update = if git {
		None
	} else {
		let view = podkit_core::auto_update::service::get(
			&s,
			ctx.user.id,
			ctx.team.id,
			project.id,
			app.id,
		)
		.await
		.map_err(|e| crate::error::page(&ctx, &e))?;
		let freezes =
			podkit_core::autodeploy::service::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
				.await
				.map_err(|e| crate::error::page(&ctx, &e))?;
		let can_edit = ctx.perms.can(Action::Update, Resource::Application);
		Some(html! {
			div class="flex flex-col gap-6" "data-signals"=(super::git_tab::page_signals().to_string()) {
				(super::auto_update_card::section(&base, &view, can_edit, ctx.perms.can(Action::Create, Resource::Deployment)))
				@if view.unavailable.is_none() {
					(super::git_tab::freeze_card(&format!("{base}/git"), &freezes.freezes, freezes.frozen_now, can_edit))
				}
			}
		})
	};
	let rotate_lead = format!(
		"The current secret stops working at once. {caller} is refused until you give it the new one."
	);
	let content = html! {
		div class="flex flex-col gap-6" data-signals="{_rotating: false, _error: ''}" {
			(titled("Incoming", Some(&format!("{title}. {lead}")), html! {
					div class="flex flex-col gap-4" {
						(copy_row("Webhook URL", &url))
						ul class="flex list-disc flex-col gap-1 pl-5 text-sm text-muted-foreground" {
							@if git {
								li { "GitHub: add a webhook with content type " code class="font-mono" { "application/json" } " and the secret below." }
								li { "GitLab: add a webhook and put the secret in " code class="font-mono" { "Secret token" } " (sent as " code class="font-mono" { "X-Gitlab-Token" } ")." }
								li { "Bitbucket: add a webhook with the secret (sent as a signature in " code class="font-mono" { "X-Hub-Signature" } ")." }
								li { "Anything else: send the secret in an " code class="font-mono" { "X-Webhook-Secret" } " header." }
							} @else {
								li { "Send the secret in an " code class="font-mono" { "X-Webhook-Secret" } " header." }
							}
						}
						p class="cn-help" { "The secret was shown once, when the application was created. It can't be shown again, but you can replace it." }
						(secret_slot(None))
						div {
							(Button::new("Rotate secret")
								.variant(Variant::Danger)
								.icon(glyph("refresh-cw"))
								.opens(ROTATE))
						}
					}
			}))
			(outgoing(ctx.team.id))
			@if let Some(section) = &auto_update { (section) }
			(dialog(
				"webhook-rotate",
				"Rotate the webhook secret?",
				Some(rotate_lead.as_str()),
				&html! {
					(closer("webhook-rotate"))
					(signal_error("_error"))
				},
				&html! {
					(Button::new("Keep the current secret").closes(ROTATE))
					(Button::new("Rotate secret")
						.variant(Variant::DangerSolid)
						.attr("data-on:click", &rotate)
						.flag("data-indicator:_rotating")
						.attr("data-attr:disabled", "$_rotating"))
				},
			))
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Webhooks, &content).await)
}

async fn rotate(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Response {
	match service::rotate_webhook_secret(&s, ctx.user.id, ctx.team.id, project, app).await {
		Ok(secret) => sse::patch(&secret_slot(Some(&secret)))
			.and(close_dialog("webhook-rotate"))
			.and(sse::signals(&serde_json::json!({ "_error": "" })))
			.into_response(),
		Err(e) => error::action(&e),
	}
}
