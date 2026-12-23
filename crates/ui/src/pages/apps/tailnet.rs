//! The tailnet part of the Networks page: serve the application on the team's tailnet, at
//! `https://<name>.<tailnet>.ts.net`, by a sidecar next to it.
//!
//! The card is one fragment (`#tailnet-card`). Starting and removing run in a job, so while
//! the exposure is in flight the card polls itself every 3 seconds and stops when it settles.
//! The page never shows the auth key: it only says whether one is stored, and links to
//! Settings → Tailscale where it is set.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;

use super::{AppPath, app_url, moved_to};
use crate::components::{
	BannerKind, INPUT, LABEL, Size, Tone, Variant, badge, banner, button_class, card, card_content,
	card_section, dialog, dialog_cancel, icon, link_button,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse, status};
use podkit_core::applications::service::ApplicationView;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;
use podkit_core::tailscale::service::{self, AppView};
use podkit_core::tailscale::{Exposure, ExposureStatus};

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/tailnet",
			get(moved).post(enable),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/tailnet/card",
			get(poll),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/tailnet/remove",
			post(disable),
		)
}

/// The signals the card binds: the node name field and its own error line.
fn signals(view: &AppView) -> serde_json::Value {
	serde_json::json!({
		"tn_hostname": view
			.exposure
			.as_ref()
			.map_or(view.suggested_hostname.as_str(), |e| e.hostname.as_str()),
		"_tn_error": "",
		"_tn_want": false,
	})
}

fn status_badge(status: ExposureStatus) -> Markup {
	match status {
		ExposureStatus::Starting => badge(Tone::Progress, "Starting"),
		ExposureStatus::Running => badge(Tone::Success, "On the tailnet"),
		ExposureStatus::Failed => badge(Tone::Danger, "Failed"),
		ExposureStatus::Removing => badge(Tone::Progress, "Removing"),
	}
}

fn in_flight(exposure: &Exposure) -> bool {
	matches!(
		exposure.status,
		ExposureStatus::Starting | ExposureStatus::Removing
	)
}

fn error_line() -> Markup {
	html! {
		p class="text-sm text-destructive" role="alert" "data-show"="$_tn_error" "data-text"="$_tn_error" style="display: none" {}
	}
}

/// The switch row at the top of the card. Turning it on only opens the form below it; nothing
/// is changed until the form is sent.
fn expose_row(on: bool, disabled: bool, on_change: Option<&str>) -> Markup {
	html! {
		div class="ui-check-row" {
			input id="tn-expose" type="checkbox" switch role="switch" class="ui-switch" checked[on] disabled[disabled]
				"data-on:change"=[on_change];
			div class="min-w-0" {
				label for="tn-expose" class="ui-check-title" { "Expose on the tailnet" }
				small { "Reachable at an https address from your devices on Tailscale, with no public route." }
			}
		}
	}
}

/// The node's address, its tags and how it is doing.
fn exposure_facts(exposure: &Exposure, tags: &[String]) -> Markup {
	html! {
		dl class="ui-fact-cols" {
			div {
				dt { "Tailnet name" }
				dd {
					@if let Some(url) = exposure.url() {
						a href=(url) class="inline-flex min-w-0 items-center gap-1 hover:underline" target="_blank" rel="noopener noreferrer" {
							span class="break-all" { (url) }
							(icon("external-link"))
						}
					} @else {
						"Node " code class="font-mono" { (exposure.hostname) }
					}
				}
			}
			@if !tags.is_empty() {
				div {
					dt { "Tags" }
					dd { code class="font-mono break-all" { (tags.join(", ")) } }
				}
			}
			div {
				dt { "State" }
				dd { (status_badge(exposure.status)) }
			}
		}
	}
}

/// The card. `base` is the application's address; `settings_url` is where the auth key is set.
fn tailnet_card(
	base: &str,
	view: &AppView,
	can_create: bool,
	can_delete: bool,
	settings_url: &str,
) -> Markup {
	let poll_url = format!("{base}/tailnet/card");
	let enable = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/tailnet"))
	);
	let remove = format!("@post({})", js_string(&format!("{base}/tailnet/remove")));
	html! {
		div id="tailnet-card" {
			(card(&html! {
				(card_section("Tailscale", None, None))
				(card_content(&html! {
					div class="flex flex-col gap-4" {
						@if let Some(exposure) = &view.exposure {
							(status::poll(&poll_url, in_flight(exposure)))
							// Unticking asks first; the box only goes off when the node is gone.
							(expose_row(true, !can_delete || exposure.status == ExposureStatus::Removing, Some(
								"el.checked = true; document.getElementById('tailnet-off').showModal()"
							)))
							(exposure_facts(exposure, &view.settings.tags))
							@if exposure.url().is_some() {
								p class="text-sm text-muted-foreground" { "Open it from a device signed in to the same tailnet." }
							}
							@if let Some(message) = &exposure.error {
								p class="text-sm text-destructive" role="alert" { (message) }
							}
							@if exposure.status == ExposureStatus::Starting {
								p class="text-sm text-muted-foreground" { "The sidecar is starting and joining the tailnet. This can take a minute while its image is pulled." }
							}
							(error_line())
							@if exposure.status == ExposureStatus::Failed && can_create {
								div {
									button type="button" class=(button_class(Variant::Default, Size::Md))
										"data-on:click"={ "$tn_hostname = " (js_string(&exposure.hostname)) "; @post(" (js_string(&format!("{base}/tailnet"))) ")" } { "Try again" }
								}
							}
							@if can_delete {
								(dialog(
									"tailnet-off",
									"Take it off the tailnet?",
									Some(&format!(
										"{} stops answering your devices. The node is signed out of the tailnet, and the sidecar and its saved identity are removed.",
										exposure.url().unwrap_or_else(|| exposure.hostname.clone())
									)),
									&html! {},
									&html! {
										(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Keep it" }))
										form method="dialog" {
											button class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(remove) { "Turn off" }
										}
									},
								))
							}
						} @else if !view.settings.has_auth_key {
							(expose_row(false, true, None))
							(banner(
								BannerKind::Warning,
								None,
								"No auth key is stored yet. Add one in Settings, then come back here.",
								Some(&link_button(Variant::Outline, Size::Sm, settings_url, &html! { "Settings \u{2192} Tailscale" })),
							))
						} @else if can_create {
							(expose_row(false, false, Some("$_tn_want = el.checked")))
							form class="flex flex-col gap-4" "data-on:submit"=(enable) "data-show"="$_tn_want" style="display: none" {
								label class=(LABEL) for="tn-hostname" {
									"Node name"
								}
								input id="tn-hostname" class={ (INPUT) " font-mono" } type="text" required maxlength="63" autocomplete="off" spellcheck="false" autocapitalize="off" autocorrect="off"
									aria-describedby="tn-hostname-help" "data-bind:tn_hostname";
								p id="tn-hostname-help" class="text-sm text-muted-foreground" {
									"It becomes the first part of the address: " code class="font-mono" { "<name>.<your tailnet>.ts.net" } ". Turning it on restarts the running application once, so the tailnet can reach it."
								}
								(error_line())
								div {
									button type="submit" class=(button_class(Variant::Default, Size::Md)) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Turn on" }
								}
							}
						} @else {
							(expose_row(false, true, None))
							p class="text-sm text-muted-foreground" { "This application is not on the tailnet." }
						}
					}
				}))
			}))
		}
	}
}

/// The card with its signals, for the Networks page.
pub(super) async fn section(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
) -> Result<Markup, Response> {
	let view = service::view(s, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let card = tailnet_card(
		&app_url(ctx.team.id, app.project_id, app.id),
		&view,
		ctx.perms.can(Action::Create, Resource::Domain),
		ctx.perms.can(Action::Delete, Resource::Domain),
		&settings_url(ctx.team.id),
	);
	Ok(html! { div data-signals=(signals(&view).to_string()) { (card) } })
}

/// Where this page's address leads now.
async fn moved(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Redirect, Response> {
	moved_to(&s, &ctx, project, app, "networks").await
}

async fn refreshed(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Result<Markup, podkit_core::error::ServerError> {
	let view = service::view(s, ctx.user.id, ctx.team.id, project, app).await?;
	let base = app_url(ctx.team.id, project, app);
	Ok(tailnet_card(
		&base,
		&view,
		ctx.perms.can(Action::Create, Resource::Domain),
		ctx.perms.can(Action::Delete, Resource::Domain),
		&settings_url(ctx.team.id),
	))
}

fn settings_url(team: TeamId) -> String {
	format!("/teams/{team}/settings/tailscale")
}

/// The card again: what the 3-second poll fetches. A team that does not own the application
/// gets the 404 that ends the poll.
async fn poll(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Response {
	match refreshed(&s, &ctx, project, app).await {
		Ok(card) => sse::patch(&card).into_response(),
		Err(e) => error::bare(Some(&ctx.user), &e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	tn_hostname: String,
}

fn failure(e: &podkit_core::error::ServerError) -> Response {
	sse::signals(&serde_json::json!({ "_tn_error": error::message(e) })).into_response()
}

async fn enable(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		service::enable(&s, ctx.user.id, ctx.team.id, project, app, &sig.tn_hostname).await?;
		refreshed(&s, &ctx, project, app).await
	}
	.await;
	match result {
		Ok(card) => sse::patch(&card)
			.and(sse::signals(&serde_json::json!({ "_tn_error": "" })))
			.into_response(),
		Err(e) => failure(&e),
	}
}

async fn disable(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Response {
	let result = async {
		service::disable(&s, ctx.user.id, ctx.team.id, project, app).await?;
		refreshed(&s, &ctx, project, app).await
	}
	.await;
	match result {
		Ok(card) => sse::patch(&card)
			.and(sse::signals(&serde_json::json!({ "_tn_error": "" })))
			.into_response(),
		Err(e) => failure(&e),
	}
}
