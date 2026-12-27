//! Lending a server to other teams, a section of its page: who it is lent to, how much of
//! theirs runs on it, a form to lend it and a button to take it back. Taking it back leaves
//! what runs there running (`docs/placement.md`), and the page says so.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size};
use chadcn_components::field::Input;
use chadcn_components::list_item::{List, ListItem};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use super::detail_url;
use crate::components::signal_error;
use crate::extract::TeamCtx;
use crate::pages::projects::cards::relative_time;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::placement::grants::{self, Grant, Revoked};
use podkit_core::servers::Server;
use podkit_core::state::AppState;

const REGION: &str = "grants";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/servers/{server_id}/grants", post(lend))
		.route(
			"/teams/{team_id}/servers/{server_id}/grants/{grantee_id}/revoke",
			post(revoke),
		)
}

/// What a revoke leaves behind, in the words the page owes the owner.
fn kept_running(revoked: &Revoked) -> String {
	if revoked.still_running == 0 {
		format!(
			"Nothing of {} ran on this server. They can't place anything new on it.",
			revoked.team_name
		)
	} else {
		format!(
			"{} applications, databases, models and stacks of {} keep running there; they can't place anything new.",
			revoked.still_running, revoked.team_name
		)
	}
}

/// The list of grants and, after a revoke, the sentence about what keeps running.
fn region(
	ctx: &TeamCtx,
	server: ServerId,
	grants: &[Grant],
	notice: Option<&str>,
	can_update: bool,
) -> Markup {
	let now = OffsetDateTime::now_utc();
	html! {
		div id=(REGION) class="ui-stack" {
			@if let Some(notice) = notice {
				p class="text-sm" role="status" { (notice) }
			}
			@if grants.is_empty() {
				p class="ui-lede" { "Not lent to any team." }
			} @else {
				(grants.iter().fold(List::new(Label("Teams this server is lent to")), |list, g| {
					list.item(ListItem::new(&g.team_name)
						.detail(html! {
							(g.team_slug) " · lent " (relative_time(g.granted_at, now)) " · "
							(g.resources) @if g.resources == 1 { " resource" } @else { " resources" } " there"
						})
						.actions(html! {
							@if can_update {
								@let post = format!(
									"@post({})",
									js_string(&format!("{}/grants/{}/revoke", detail_url(ctx.team.id, server), g.team_id))
								);
								(Button::new("Revoke").size(Size::Small).attr("data-on:click", post))
							}
						}))
				}))
			}
		}
	}
}

/// The section for the server's page, for the team that owns it.
pub fn section(ctx: &TeamCtx, server: &Server, grants: &[Grant]) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Server);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/grants", detail_url(ctx.team.id, server.id)))
	);
	html! {
		section class="ui-stack" aria-labelledby="grants-title"
			data-signals=(json!({ "grant_slug": "", "_grant_error": "", "_grant_busy": false }).to_string()) {
			h2 id="grants-title" class="ui-sec-h" { "Lent to other teams" }
			p class="ui-lede" {
				"A team you lend this server to can place its applications, databases, models and stacks here, "
				"and nothing else: no terminal, firewall, bootstrap or settings."
			}
			(region(ctx, server.id, grants, None, can_update))
			@if can_update {
				form class="flex max-w-md flex-col gap-3" method="post" "data-on:submit"=(post) {
					(Input::new(Label("Team slug"), "grant_slug")
						.required()
						.autocomplete("off")
						.placeholder("acme")
						.class("font-mono")
						.attr("autocapitalize", "none")
						.attr("spellcheck", "false")
						.flag("data-bind:grant_slug"))
					(signal_error("_grant_error"))
					div {
						(Button::new("Lend this server")
							.submit()
							.flag("data-indicator:_grant_busy")
							.attr("data-attr:disabled", "$_grant_busy"))
					}
				}
			}
		}
	}
}

fn refuse(ctx: &TeamCtx, e: &ServerError) -> Response {
	match e {
		ServerError::ServerNotFound => error::page(ctx, e),
		_ => sse::signals(&json!({ "_grant_error": error::message(e) })).into_response(),
	}
}

#[derive(Deserialize)]
struct LendSignals {
	grant_slug: String,
}

async fn lend(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<LendSignals>,
) -> Response {
	match grants::grant(&s, ctx.user.id, ctx.team.id, id, &sig.grant_slug).await {
		Ok(list) => sse::patch(&region(&ctx, id, &list, None, true))
			.and(sse::signals(
				&json!({ "grant_slug": "", "_grant_error": "" }),
			))
			.and(sse::toast("Server lent."))
			.into_response(),
		Err(e) => refuse(&ctx, &e),
	}
}

async fn revoke(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, grantee)): Path<(TeamId, ServerId, TeamId)>,
) -> Response {
	let result = async {
		let revoked = grants::revoke(&s, ctx.user.id, ctx.team.id, id, grantee).await?;
		let list = grants::list(&s.db, ctx.user.id, ctx.team.id, id).await?;
		Ok::<_, ServerError>((revoked, list))
	}
	.await;
	match result {
		Ok((revoked, list)) => {
			let notice = revoked.as_ref().map(kept_running);
			sse::patch(&region(&ctx, id, &list, notice.as_deref(), true))
				.and(sse::signals(&json!({ "_grant_error": "" })))
				.into_response()
		}
		Err(e) => refuse(&ctx, &e),
	}
}
