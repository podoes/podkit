//! Cloudflare accounts (team settings): the API token a server's tunnel is made with. A table of
//! the team's accounts and a dialog that adds one. The token is write-only: it is posted once,
//! checked with Cloudflare, stored encrypted, and no page, signal or response carries it back.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{
	BUTTON, INPUT, LABEL, Size, Variant, button_class, dialog, dialog_cancel, dialog_open_button,
	empty_state, icon, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::cloudflare::{Account, service};
use podkit_core::ids::{CloudflareAccountId, TeamId};
use podkit_core::state::AppState;

const FORM_DIALOG: &str = "cloudflare-dialog";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/cloudflare", get(page).post(create))
		.route("/teams/{team_id}/cloudflare/{id}/delete", post(remove))
}

pub(crate) fn url(team: TeamId) -> String {
	format!("/teams/{team}/cloudflare")
}

fn rows(team: TeamId, accounts: &[Account], can_delete: bool) -> Vec<Vec<Markup>> {
	accounts
		.iter()
		.map(|a| {
			let delete = format!(
				"@post({})",
				js_string(&format!("{}/{}/delete", url(team), a.id.0))
			);
			vec![
				html! { strong { (a.name) } },
				html! { span class="ui-mono" { (a.account_id) } },
				html! {
					div class="flex gap-1 justify-end" {
						@if can_delete {
							button type="button" class=(button_class(Variant::Ghost, Size::Icon))
								aria-label={ "Delete " (a.name) } "data-on:click"=(delete) {
								(icon("trash-2"))
							}
						}
					}
				},
			]
		})
		.collect()
}

fn form_dialog(team: TeamId) -> Markup {
	let save = format!("evt.preventDefault(); @post({})", js_string(&url(team)));
	dialog(
		FORM_DIALOG,
		"Cloudflare account",
		Some(
			"Lets podkit make a tunnel and the DNS records of the domains served through it. The token, account-owned or user-owned, is checked, stored encrypted and never shown again.",
		),
		&html! {
			form id="cloudflare-form" class="flex flex-col gap-4" "data-on:submit"=(save) {
				label class=(LABEL) {
					"Name"
					input class=(INPUT) type="text" required maxlength="60" placeholder="production" autocomplete="off" "data-bind:name";
				}
				label class=(LABEL) {
					"Account id"
					input class={ (INPUT) " font-mono" } type="text" required autocomplete="off" spellcheck="false" placeholder="32 hexadecimal characters" "data-bind:account_id";
					span class="ui-hint" { "In the Cloudflare dashboard's address after /, and on the account's overview page." }
				}
				label class=(LABEL) {
					"API token"
					input class={ (INPUT) " font-mono" } type="password" required autocomplete="new-password" spellcheck="false" "data-bind:api_token";
					span class="ui-hint" {
						"Needs Account › Cloudflare Tunnel › Edit, Zone › DNS › Edit and Zone › Zone › Read."
					}
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="cloudflare-form" class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Add account" }
		},
	)
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let accounts = service::list_accounts(&s, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_create = ctx.perms.can(Action::Create, Resource::Domain);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Domain);
	let signals = json!({ "name": "", "account_id": "", "api_token": "", "_error": "" });
	// Closing the dialog forgets the typed token.
	let on_close = "$name = ''; $account_id = ''; $api_token = ''; $_error = ''";
	let body = html! {
		div class="ui-page-body" "data-signals"=(signals.to_string()) "data-on:close__capture"=(on_close) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Cloudflare" }
					p class="ui-lede" {
						"Serve domains through a Cloudflare Tunnel from servers with no open ports. Turn a tunnel on in a server's settings, then pick it for a domain."
					}
				}
				@if can_create {
					div class="ui-page-actions" {
						(dialog_open_button(FORM_DIALOG, BUTTON, &html! { (icon("plus")) "Add account" }))
					}
				}
			}
			section class="ui-card" aria-labelledby="accounts-title" {
				div class="ui-card-h" { h2 id="accounts-title" class="ui-card-title" { "Accounts" } }
				@if accounts.is_empty() {
					(empty_state(
						"globe",
						"No Cloudflare accounts yet.",
						Some(if can_create { "Add one to make tunnels with it." } else { "Ask someone who can manage domains to set one up." }),
						None,
					))
				} @else {
					div class="ui-card-b" {
						(table(
							"cloudflare-table",
							"Cloudflare accounts",
							&["Name", "Account id", ""],
							&rows(ctx.team.id, &accounts, can_delete),
						))
					}
				}
			}
			@if can_create { (form_dialog(ctx.team.id)) }
		}
	};
	Ok(app_page(&ctx, "Cloudflare", &[("Cloudflare", None)], &body))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	name: String,
	account_id: String,
	api_token: String,
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = service::create_account(
		&s,
		ctx.user.id,
		ctx.team.id,
		service::AccountInput {
			name: sig.name,
			account_id: sig.account_id,
			api_token: sig.api_token,
		},
	)
	.await;
	match result {
		Ok(_) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, CloudflareAccountId)>,
) -> Response {
	match service::delete_account(&s, ctx.user.id, ctx.team.id, id).await {
		Ok(()) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests;
