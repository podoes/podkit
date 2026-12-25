//! The team's Hugging Face token: set, replace, remove, and whether one is
//! configured. The token is never shown, not even masked.

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::PasswordField;
use maud::{Markup, html};
use serde::Deserialize;

use super::models_url;
use crate::components::{Tone, badge};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::servers::kit::while_busy;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::model_files::token;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/models/settings", get(page))
		.route("/teams/{team_id}/models/settings/token", post(set))
		.route(
			"/teams/{team_id}/models/settings/token/remove",
			post(remove),
		)
}

/// Whether a token is set and the form to change it, on this page and on Models.
pub(super) fn status_region(ctx: &TeamCtx, configured: bool) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::ModelFile);
	let base = format!("{}/settings/token", models_url(ctx.team.id));
	let label = if configured {
		"Replace the token"
	} else {
		"Token"
	};
	html! {
		div id="hf-token" class="flex flex-col gap-4" {
			div class="flex items-center gap-3 text-sm" {
				@if configured {
					(badge(Tone::Success, "Configured"))
				} @else {
					(badge(Tone::Neutral, "Not set"))
					span class="text-muted-foreground" { "Public models download without one." }
				}
			}
			@if can_update {
				form class="flex flex-col gap-3" method="post" "data-on:submit"={ "evt.preventDefault(); @post('" (base) "', {contentType: 'form'})" } {
					(PasswordField::new(Label(label), "token")
						.id("hf-token-value")
						.new_password()
						.required()
						.attr("maxlength", 512)
						.attr("placeholder", "hf_…"))
					(form_error())
					div class="flex gap-3" {
						(while_busy(Button::new(if configured { "Replace" } else { "Save" }).submit()))
						@if configured {
							(Button::new("Remove")
								.variant(Variant::Danger)
								.attr("data-on:click", format_args!("@post('{base}/remove')")))
						}
					}
				}
			}
		}
	}
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Response, Response> {
	let configured = token::is_configured(&s, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let body = html! {
		div class="contents" data-signals="{_error: ''}" {
			(crate::pages::settings::settings_body(&ctx, &html! {
				(Card::new().flush()
					.title("Hugging Face token")
					.description("Needed for gated models and to avoid rate limits. It is stored encrypted, sent only to the downloader, and can't be read back.")
					.body(status_region(&ctx, configured)))
			}))
		}
	};
	Ok(app_page(
		&ctx,
		"Hugging Face token",
		&crate::pages::settings::settings_crumbs(&ctx, "Hugging Face token"),
		&body,
	)
	.into_response())
}

#[derive(Deserialize)]
struct TokenSignals {
	token: String,
}

async fn set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	axum::Form(sig): axum::Form<TokenSignals>,
) -> Response {
	match token::store(&s, ctx.user.id, ctx.team.id, &sig.token).await {
		// A fresh page, so the typed token leaves the form too: this one or Models.
		Ok(()) => sse::reload().into_response(),
		Err(e) => error::action(&e),
	}
}

async fn remove(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	match token::clear(&s, ctx.user.id, ctx.team.id).await {
		Ok(()) => sse::patch(&status_region(&ctx, false))
			.and(sse::toast("Token removed"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}
