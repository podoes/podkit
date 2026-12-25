//! Cloudflare accounts (team settings): the API token a server's tunnel is made with. A table of
//! the team's accounts and a dialog that adds one. The token is write-only: it is posted once,
//! checked with Cloudflare, stored encrypted, and no page, signal or response carries it back.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Variant};
use chadcn_components::card::Card;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, PasswordField};
use chadcn_components::icon;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use crate::act;
use crate::components::{empty_state, table};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::servers::kit::while_busy;
use crate::pages::settings::{head, settings_body_with, settings_crumbs};
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::cloudflare::{Account, service};
use podkit_core::ids::{CloudflareAccountId, TeamId};
use podkit_core::state::AppState;

const FORM_DIALOG: Id<'static> = Id::new("cloudflare-dialog");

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
			let delete = act::post(&format!("{}/{}/delete", url(team), a.id.0));
			let label = format!("Delete {}", a.name);
			vec![
				html! { strong { (a.name) } },
				html! { span class="ui-mono" { (a.account_id) } },
				html! {
					div class="flex gap-1 justify-end" {
						@if can_delete {
							(IconButton::new(Label(&label), icon::TRASH)
								.variant(Variant::Ghost)
								.attr("data-on:click", &delete))
						}
					}
				},
			]
		})
		.collect()
}

fn form_dialog(team: TeamId) -> Markup {
	let save = act::submit(&url(team));
	Dialog::new(FORM_DIALOG, "Cloudflare account")
		.description("Lets podkit make a tunnel and the DNS records of the domains served through it. The token, account-owned or user-owned, is checked, stored encrypted and never shown again.")
		.body(html! {
			form id="cloudflare-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
				(Input::new(Label("Name"), "name")
					.id("cloudflare-name")
					.required()
					.placeholder("production")
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("data-bind:name"))
				(Input::new(Label("Account id"), "account_id")
					.id("cloudflare-account-id")
					.required()
					.autocomplete("off")
					.placeholder("32 hexadecimal characters")
					.help("In the Cloudflare dashboard's address after /, and on the account's overview page.")
					.class("font-mono")
					.attr("spellcheck", "false")
					.flag("data-bind:account_id"))
				(PasswordField::new(Label("API token"), "api_token")
					.id("cloudflare-token")
					.new_password()
					.required()
					.help("Needs Account › Cloudflare Tunnel › Edit, Zone › DNS › Edit and Zone › Zone › Read.")
					.class("font-mono")
					.attr("spellcheck", "false")
					.flag("data-bind:api_token"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(FORM_DIALOG))
			(while_busy(Button::new("Add account")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "cloudflare-form")))
		})
		.render()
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
	let add = can_create.then(|| {
		Button::new("Add account")
			.variant(Variant::Primary)
			.icon(icon::PLUS)
			.opens(FORM_DIALOG)
			.render()
	});
	let list = Card::new()
		.flush()
		.title("Accounts")
		.attr("role", "region")
		.attr("aria-label", "Accounts")
		.body(if accounts.is_empty() {
			empty_state(
				"globe",
				"No Cloudflare accounts yet.",
				Some(if can_create {
					"Add one to make tunnels with it."
				} else {
					"Ask someone who can manage domains to set one up."
				}),
				None,
			)
		} else {
			table(
				"cloudflare-table",
				"Cloudflare accounts",
				&["Name", "Account id", ""],
				&rows(ctx.team.id, &accounts, can_delete),
			)
		});
	let content = html! {
		(list)
		@if can_create { (form_dialog(ctx.team.id)) }
	};
	let (title, lede) = head(&ctx);
	let body = html! {
		div class="ui-page-body" "data-signals"=(signals.to_string()) "data-on:close__capture"=(on_close) {
			(settings_body_with(title, &lede, add.as_ref(), &content))
		}
	};
	Ok(app_page(
		&ctx,
		"Cloudflare",
		&settings_crumbs(&ctx, "Cloudflare"),
		&body,
	))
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
