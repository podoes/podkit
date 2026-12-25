//! Registration: who may create an account on this instance. It is a setting of the whole
//! podkit instance (the `REGISTRATION` variable or `registration` in `config.toml`), not of
//! a team, so the page shows it and says how to change it; it has no controls.
//!
//! Below it, the other instance-wide policy a small team asks about: whether podkit may send
//! requests to private network addresses (a Gotify on the LAN, a Coolify at `192.168.x.x`).
//! The instance administrator switches it here; `OUTBOUND_PRIVATE` pins it.

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use tower_cookies::Cookies;

use super::frame::settings_page;
use crate::components::{
	INPUT, LABEL, Tone, badge, card, card_content, card_heading, save_bar, save_bar_in,
	save_bar_saved, save_bar_saved_in,
};
use crate::extract::TeamCtx;
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::auth::service::registration_allowed;
use podkit_core::error::ServerError;
use podkit_core::net::outbound::{self as net, Source};
use podkit_core::quotas::service::is_instance_admin;
use podkit_core::state::{AppState, Registration};
use podkit_core::uploads;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/settings/registration",
			get(page).post(save_outbound),
		)
		.route(
			"/teams/{team_id}/settings/registration/uploads",
			post(save_uploads),
		)
}

fn url(team: podkit_core::ids::TeamId) -> String {
	format!("/teams/{team}/settings/registration")
}

const fn describe(policy: Registration) -> (&'static str, Tone, &'static str, &'static str) {
	match policy {
		Registration::FirstUser => (
			"First user only",
			Tone::Neutral,
			"first-user",
			"Only while no account exists, and only with the setup token from podkit's log. The first person to sign up becomes the administrator; after that the sign-up page is closed and people join with an invite from a team's Members page.",
		),
		Registration::Open => (
			"Open",
			Tone::Warning,
			"open",
			"Anyone who can reach this instance may create an account. Use it only when that is what you want, for example on a hosted instance behind your own sign-in.",
		),
		Registration::Closed => (
			"Closed",
			Tone::Neutral,
			"closed",
			"Nobody can create an account without an invite. Invite people by email from a team's Members page; the invite lets that address sign up.",
		),
	}
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let policy = s.config.registration;
	let open_now = registration_allowed(&s.db, policy)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let outbound = net::status(&s)
		.await
		.map_err(|e| error::page(&ctx, &e.into()))?;
	let admin = is_instance_admin(&s.db, ctx.user.id)
		.await
		.map_err(|e| error::page(&ctx, &e.into()))?;
	let backup = if admin {
		super::instance_backup::load(&s, &ctx)
			.await
			.map_err(|e| error::page(&ctx, &e))?
	} else {
		None
	};
	let upload_mb = uploads::store::max_mb(&s.db)
		.await
		.map_err(|e| error::page(&ctx, &e.into()))?;
	let (name, tone, value, text) = describe(policy);
	let content = html! {
		div class="flex flex-col gap-6" {
			(card(&html! {
				(card_heading("Sign-ups on this instance", Some("Who may create an account.")))
				(card_content(&html! {
					div class="flex flex-col gap-4" {
						(policies(policy))
						div class="flex items-center gap-3" {
							(badge(tone, name))
							span class="text-sm text-muted-foreground" {
								@if open_now { "The sign-up page is open right now." } @else { "The sign-up page is closed right now." }
							}
						}
						p class="text-sm" { (text) }
						p class="text-sm text-muted-foreground" {
							"This is set for the whole instance, not for this team. Change it with "
							code class="rounded-[length:var(--r-xs)] bg-muted px-1 py-0.5 font-mono text-xs" { "REGISTRATION=" (value) }
							" (or " code class="rounded-[length:var(--r-xs)] bg-muted px-1 py-0.5 font-mono text-xs" { "registration" }
							" in " code class="rounded-[length:var(--r-xs)] bg-muted px-1 py-0.5 font-mono text-xs" { "config.toml" }
							") and restart podkit."
						}
					}
				}))
			}))
			(outbound_card(&ctx, outbound, admin))
			(uploads_card(&ctx, upload_mb, admin))
			@if let Some(page) = &backup { (super::instance_backup::section(&ctx, page)) }
		}
	};
	Ok(settings_page(&ctx, "Registration", &content))
}

/// The three policies side by side with the instance's one marked. Not controls: the policy
/// is set where podkit runs.
pub(super) fn policies(current: Registration) -> Markup {
	html! {
		ul class="ui-policy-list" {
			@for (policy, short) in [
				(Registration::FirstUser, "Nobody after the first account."),
				(Registration::Closed, "Teams invite people."),
				(Registration::Open, "Anyone can sign up."),
			] {
				li aria-current=[(policy == current).then_some("true")] {
					b { (describe(policy).0) }
					span { (short) }
				}
			}
		}
	}
}

fn outbound_card(ctx: &TeamCtx, status: net::Status, admin: bool) -> Markup {
	let on = status.allow_private;
	let pinned = status.source == Source::Env;
	let code = "rounded-[length:var(--r-xs)] bg-muted px-1 py-0.5 font-mono text-xs";
	card(&html! {
		(card_heading("Requests to private networks", Some("Whether podkit may reach addresses on your own network when you point it at one.")))
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				div class="flex items-center gap-3" {
					(badge(if on { Tone::Warning } else { Tone::Neutral }, if on { "Allowed" } else { "Blocked" }))
					span class="text-sm text-muted-foreground" {
						@match status.source {
							Source::Env => { "Set by " code class=(code) { "OUTBOUND_PRIVATE" } "." }
							Source::Setting => { "Set by the instance administrator." }
							Source::Default => { "The default for this instance's sign-up policy." }
						}
					}
				}
				p class="text-sm" {
					"Notification channels, imports, uptime checks, git providers, identity providers, backup storage and log export send requests to addresses people type. "
					"Loopback (127.0.0.1, ::1), link-local and cloud metadata (169.254.169.254) addresses and podkit's own address are never reachable, and a redirect is never followed. "
					"Private networks (10.x, 172.16–31.x, 192.168.x, 100.64–127.x and fc00::/7) are reachable only while this is on."
				}
				@if on {
					p class="text-sm" {
						"With this on, anyone in any team who may create a notification channel, import or git provider can make podkit's host send requests to your private network. "
						"That is what a single-owner homelab wants (an ntfy or Gotify on the LAN) and not what a shared instance should allow. Turn it off if people you do not fully trust have an account."
					}
				}
				@if admin && !pinned {
					form "data-on:submit"={ "evt.preventDefault(); @post(" (js_string(&url(ctx.team.id))) ")" }
						"data-signals"=(json!({ "outbound": on, "_error": "" }).to_string()) {
						div class="ui-check-row" {
							input id="outbound-private" type="checkbox" switch role="switch" class="ui-switch" "data-bind:outbound" aria-describedby="outbound-private-help";
							div {
								label for="outbound-private" class="ui-check-title" { "Allow requests to private network addresses" }
								small id="outbound-private-help" { "Applies at once to every team on this instance." }
							}
						}
						(save_bar(&["outbound"]))
					}
				} @else if pinned {
					p class="text-sm text-muted-foreground" {
						"Change it with " code class=(code) { "OUTBOUND_PRIVATE=allow" } " or " code class=(code) { "OUTBOUND_PRIVATE=deny" }
						" and restart podkit."
					}
				} @else {
					p class="text-sm text-muted-foreground" { "Only the administrator of this podkit instance can change it." }
				}
			}
		}))
	})
}

fn uploads_card(ctx: &TeamCtx, max_mb: i64, admin: bool) -> Markup {
	let save = format!("{}/uploads", url(ctx.team.id));
	card(&html! {
		(card_heading("Uploads", Some("The largest directory `podkit up` may send, compressed.")))
		(card_content(&html! {
			@if admin {
				form class="flex flex-col gap-4" "data-on:submit"={ "evt.preventDefault(); @post(" (js_string(&save)) ")" }
					"data-signals"=(json!({ "uploadmb": max_mb.to_string(), "_uploads_error": "" }).to_string()) {
					label class=(LABEL) {
						"Largest archive (MB)"
						input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]*" autocomplete="off" "data-bind:uploadmb";
					}
					(save_bar_in("uploads", &["uploadmb"]))
				}
			} @else {
				p class="text-sm" { (max_mb) " MB" }
				p class="text-sm text-muted-foreground" { "Only the administrator of this podkit instance can change it." }
			}
		}))
	})
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadSignals {
	uploadmb: String,
}

async fn save_uploads(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<UploadSignals>,
) -> Response {
	let saved = match sig.uploadmb.trim().parse() {
		Ok(mb) => uploads::service::set_max_mb(&s, ctx.user.id, mb).await,
		Err(_) => Err(ServerError::Validation(
			"The size is a whole number of MB.".to_owned(),
		)),
	};
	match saved {
		Ok(()) => {
			shell::flash(&cookies, Tone::Success, "Saved.");
			sse::signals(&json!({ "_uploads_error": "" }))
				.and(save_bar_saved_in("uploads"))
				.and(sse::redirect(&url(ctx.team.id)))
				.into_response()
		}
		Err(e) => sse::signals(&json!({ "_uploads_error": error::message(&e) })).into_response(),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct OutboundSignals {
	outbound: bool,
}

async fn save_outbound(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<OutboundSignals>,
) -> Response {
	match net::set_private(&s, ctx.user.id, ctx.team.id, sig.outbound).await {
		Ok(()) => {
			shell::flash(&cookies, Tone::Success, "Saved.");
			sse::signals(&json!({ "_error": "" }))
				.and(save_bar_saved())
				.and(sse::redirect(&url(ctx.team.id)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}
