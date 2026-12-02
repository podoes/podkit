//! DNS providers (team settings): how an ACME challenge gets answered by DNS, for the wildcard
//! and internal-only certificates HTTP-01 cannot get. A table of the team's providers and one
//! form that adds a provider or, after **Edit**, changes it.
//!
//! The secret is write-only: the form posts it once, and no page, signal or response carries it
//! back. Left empty on an edit it keeps the stored one. A provider is sent to the team's servers
//! when it is saved; when one is not reachable the page says which, and **Send again** repeats it.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use proto::DnsConfig;
use serde::Deserialize;
use serde_json::json;

use crate::components::{
	BUTTON, BUTTON_OUTLINE, INPUT, LABEL, SELECT, Size, TEXTAREA, Variant, button_class, card,
	card_content, card_footer, card_section, dialog, empty_state, icon, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::dns_providers::service::{self, Input};
use podkit_core::dns_providers::{DnsProvider, PushFailure};
use podkit_core::ids::{DnsProviderId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/dns-providers", get(page).post(create))
		.route("/teams/{team_id}/dns-providers/resend", post(resend))
		.route("/teams/{team_id}/dns-providers/{id}", post(update))
		.route("/teams/{team_id}/dns-providers/{id}/delete", post(remove))
}

fn url(team: TeamId) -> String {
	format!("/teams/{team}/dns-providers")
}

const ALGORITHMS: [&str; 3] = ["hmac-sha256", "hmac-sha384", "hmac-sha512"];

/// What the form starts with, and what **Cancel** puts back.
fn blank() -> serde_json::Value {
	json!({
		"name": "", "kind": "rfc2136", "zones": "", "ns_server": "", "key_name": "",
		"algorithm": "hmac-sha256", "url": "", "secret": "", "_edit_id": "", "_error": "",
	})
}

/// `$field = "value"; ...` for every string field: how a button sets signals. Values go through
/// `js_string`, so a name or a zone cannot end the expression.
fn assign(fields: &serde_json::Value) -> String {
	fields
		.as_object()
		.into_iter()
		.flatten()
		.filter_map(|(key, value)| Some(format!("${key} = {}", js_string(value.as_str()?))))
		.collect::<Vec<_>>()
		.join("; ")
}

/// What an **Edit** button runs: the provider's settings go into the form, its secret does not.
fn editing(p: &DnsProvider) -> String {
	let mut fields = blank();
	fields["name"] = json!(p.name);
	fields["zones"] = json!(p.zones.join("\n"));
	fields["_edit_id"] = json!(p.id.0.to_string());
	match &p.config.0 {
		DnsConfig::Rfc2136 {
			server,
			key_name,
			algorithm,
		} => {
			fields["kind"] = json!("rfc2136");
			fields["ns_server"] = json!(server);
			fields["key_name"] = json!(key_name);
			fields["algorithm"] = json!(algorithm);
		}
		DnsConfig::Webhook { url } => {
			fields["kind"] = json!("webhook");
			fields["url"] = json!(url);
		}
	}
	format!(
		"{}; document.getElementById('dns-form').scrollIntoView({{ block: 'start' }})",
		assign(&fields)
	)
}

fn kind_label(config: &DnsConfig) -> &'static str {
	match config {
		DnsConfig::Rfc2136 { .. } => "RFC 2136 (TSIG)",
		DnsConfig::Webhook { .. } => "Webhook",
	}
}

fn rows(providers: &[DnsProvider], can_update: bool, can_delete: bool) -> Vec<Vec<Markup>> {
	providers
		.iter()
		.map(|p| {
			let open = format!(
				"$_del_id = {}; $_del_name = {}; $_delete_error = ''; el.commandForElement || document.getElementById('delete-dns-dialog').showModal()",
				js_string(&p.id.0.to_string()),
				js_string(&p.name)
			);
			vec![
				html! { strong { (p.name) } },
				html! { (kind_label(&p.config.0)) },
				html! { span class="ui-mono" { (p.zones.join(", ")) } },
				html! { (if p.secret.is_some() { "stored" } else { "none" }) },
				html! {
					div class="flex gap-1 justify-end" {
						@if can_update {
							button type="button" class=(button_class(Variant::Ghost, Size::Icon))
								aria-label={ "Edit " (p.name) } "data-on:click"=(editing(p)) {
								(icon("pencil"))
							}
						}
						@if can_delete {
							button type="button" class=(button_class(Variant::Ghost, Size::Icon))
								aria-label={ "Delete " (p.name) } command="show-modal" commandfor="delete-dns-dialog"
								aria-haspopup="dialog" "data-on:click"=(open) {
								(icon("trash-2"))
							}
						}
					}
				},
			]
		})
		.collect()
}

fn delete_dialog(team: TeamId) -> Markup {
	let action = format!(
		"@post({} + $_del_id + '/delete')",
		js_string(&format!("{}/", url(team)))
	);
	dialog(
		"delete-dns-dialog",
		"Delete this DNS provider?",
		Some(
			"Its credentials are removed from the servers. Certificates already issued stay valid until they expire.",
		),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" }
				p class="text-sm text-destructive" role="alert" "data-show"="$_delete_error" "data-text"="$_delete_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep it" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" { "Delete provider" }
		},
	)
}

fn form_card(team: TeamId) -> Markup {
	let base = js_string(&url(team));
	let save = format!(
		"evt.preventDefault(); $_edit_id ? @post({base} + '/' + $_edit_id) : @post({base})"
	);
	let reset = assign(&blank());
	card(&html! {
		form id="dns-form" "data-on:submit"=(save) {
			(card_section(
				"DNS provider",
				Some("Answers ACME DNS-01 challenges. The secret is stored encrypted and never shown again."),
				None,
			))
			(card_content(&html! {
				label class=(LABEL) {
					"Name"
					input class=(INPUT) type="text" required maxlength="60" placeholder="internal-zone" autocomplete="off" "data-bind:name";
				}
				fieldset class="ui-choice-grid" {
					legend class="ui-visually-hidden" { "Kind" }
					label class="ui-choice" {
						input type="radio" name="kind" value="rfc2136" "data-bind:kind";
						span class="ui-choice-check" aria-hidden="true" { (icon("circle-check")) }
						span class="flex flex-col gap-0.5" {
							span class="text-sm font-medium" { "RFC 2136" }
							span class="text-xs text-muted-foreground" { "A dynamic update signed with a TSIG key" }
						}
					}
					label class="ui-choice" {
						input type="radio" name="kind" value="webhook" "data-bind:kind";
						span class="ui-choice-check" aria-hidden="true" { (icon("circle-check")) }
						span class="flex flex-col gap-0.5" {
							span class="text-sm font-medium" { "Webhook" }
							span class="text-xs text-muted-foreground" { "Your service adds and removes the TXT record" }
						}
					}
				}
				label class=(LABEL) {
					"Zones"
					textarea class=(TEXTAREA) rows="2" required spellcheck="false" placeholder="example.com" "data-bind:zones" {}
					span class="ui-hint" { "One per line or separated by commas. A zone covers its subdomains." }
				}
				div class="flex flex-col gap-4" "data-show"="$kind == 'rfc2136'" {
					label class=(LABEL) {
						"Name server"
						input class={ (INPUT) " font-mono" } type="text" autocomplete="off" spellcheck="false" placeholder="ns1.example.com:53" "data-bind:ns_server";
					}
					div class="ui-pair" {
						label class=(LABEL) {
							"TSIG key name"
							input class={ (INPUT) " font-mono" } type="text" autocomplete="off" spellcheck="false" placeholder="acme." "data-bind:key_name";
						}
						label class=(LABEL) {
							"Algorithm"
							select class=(SELECT) "data-bind:algorithm" {
								button { selectedcontent {} }
								@for algorithm in ALGORITHMS { option value=(algorithm) { (algorithm) } }
							}
						}
					}
				}
				div class="flex flex-col gap-4" "data-show"="$kind == 'webhook'" {
					label class=(LABEL) {
						"Webhook URL"
						input class={ (INPUT) " font-mono" } type="text" inputmode="url" autocomplete="off" spellcheck="false" placeholder="https://dns.example.com/acme" "data-bind:url";
						span class="ui-hint" { "Use https. Plain http is only accepted for localhost." }
					}
				}
				label class=(LABEL) {
					span "data-text"="$kind == 'rfc2136' ? 'TSIG secret (base64)' : 'Bearer token (optional)'" {}
					input class={ (INPUT) " font-mono" } type="password" autocomplete="new-password" spellcheck="false" "data-bind:secret";
					span class="ui-hint" "data-show"="$_edit_id" style="display: none" { "Leave empty to keep the stored secret." }
				}
				(form_error())
			}))
			(card_footer(&html! {
				button type="button" class=(BUTTON_OUTLINE) "data-show"="$_edit_id" "data-on:click"=(reset) style="display: none" { "Cancel" }
				button type="submit" class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
					span "data-text"="$_edit_id ? 'Save changes' : 'Add provider'" { "Add provider" }
				}
			}))
		}
	})
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let providers = service::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_create = ctx.perms.can(Action::Create, Resource::Domain);
	let can_update = ctx.perms.can(Action::Update, Resource::Domain);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Domain);
	let mut signals = blank();
	for (key, value) in [
		("_note", json!("")),
		("_delete_error", json!("")),
		("_del_id", json!("")),
		("_del_name", json!("")),
	] {
		signals[key] = value;
	}
	let resend = format!(
		"@post({})",
		js_string(&format!("{}/resend", url(ctx.team.id)))
	);
	let body = html! {
		div class="ui-dests" "data-signals"=(signals.to_string()) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "DNS providers" }
					p class="ui-lede" {
						"How your servers answer ACME DNS-01 challenges, for wildcard certificates and for hosts that cannot be reached from the internet."
					}
				}
				@if can_update && !providers.is_empty() {
					button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(resend)
						"data-indicator:_resending" "data-attr:disabled"="$_resending" {
						(icon("refresh-cw")) "Send again"
					}
				}
			}
			p class="text-sm" role="status" "data-show"="$_note" "data-text"="$_note" style="display: none" {}
			@if providers.is_empty() {
				(empty_state(
					"globe",
					"No DNS providers yet.",
					Some(if can_create { "Add one below. Its credentials are sent to your servers and used for DNS challenges." } else { "Ask someone who can manage domains to set one up." }),
					None,
				))
			} @else {
				(card(&card_content(&table(
					"dns-provider-table",
					"DNS providers",
					&["Name", "Kind", "Zones", "Secret", ""],
					&rows(&providers, can_update, can_delete),
				))))
			}
			@if can_create || can_update { (form_card(ctx.team.id)) }
			@if can_delete { (delete_dialog(ctx.team.id)) }
		}
	};
	Ok(app_page(
		&ctx,
		"DNS providers",
		&[("DNS providers", None)],
		&body,
	))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	name: String,
	kind: String,
	zones: String,
	ns_server: String,
	key_name: String,
	algorithm: String,
	url: String,
	secret: String,
}

impl Signals {
	fn input(self) -> Result<Input, podkit_core::error::ServerError> {
		let config = match self.kind.as_str() {
			"rfc2136" => DnsConfig::Rfc2136 {
				server: self.ns_server.trim().to_owned(),
				key_name: self.key_name.trim().to_owned(),
				algorithm: self.algorithm,
			},
			"webhook" => DnsConfig::Webhook {
				url: self.url.trim().to_owned(),
			},
			_ => {
				return Err(podkit_core::error::ServerError::Validation(
					"pick a kind of provider".to_owned(),
				));
			}
		};
		Ok(Input {
			name: self.name,
			zones: self
				.zones
				.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
				.filter(|z| !z.is_empty())
				.map(str::to_owned)
				.collect(),
			config,
			secret: Some(self.secret).filter(|s| !s.is_empty()),
		})
	}
}

/// The servers that did not take a call, as one line.
fn which(failed: &[PushFailure]) -> String {
	failed
		.iter()
		.map(|f| format!("{} ({})", f.server, f.error))
		.collect::<Vec<_>>()
		.join("; ")
}

/// What follows a save: back to the list, or, when a server did not take the provider, a line
/// under the form that says which, because the list looks the same either way.
fn saved(team: TeamId, failed: &[PushFailure]) -> Response {
	if failed.is_empty() {
		return sse::redirect(&url(team)).into_response();
	}
	sse::error(&format!(
		"Saved, but not sent to: {}. Reload to see it, and use Send again once the server is reachable.",
		which(failed)
	))
	.into_response()
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async { service::create(&s, ctx.user.id, ctx.team.id, sig.input()?).await }.await;
	match result {
		Ok(done) => saved(ctx.team.id, &done.failed),
		Err(e) => error::action(&e),
	}
}

async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, DnsProviderId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result =
		async { service::update(&s, ctx.user.id, ctx.team.id, id, sig.input()?).await }.await;
	match result {
		Ok(done) => saved(ctx.team.id, &done.failed),
		Err(e) => error::action(&e),
	}
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, DnsProviderId)>,
) -> Response {
	match service::remove(&s, ctx.user.id, ctx.team.id, id).await {
		Ok(failed) if failed.is_empty() => sse::redirect(&url(ctx.team.id)).into_response(),
		Ok(failed) => sse::signals(&json!({
			"_delete_error": format!(
				"Deleted, but its files were not removed from: {}. Close this and reload.",
				which(&failed)
			)
		}))
		.into_response(),
		Err(e) => sse::signals(&json!({ "_delete_error": error::message(&e) })).into_response(),
	}
}

async fn resend(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	match service::resend(&s, ctx.user.id, ctx.team.id).await {
		Ok(failed) if failed.is_empty() => sse::signals(&json!({ "_note": "" }))
			.and(sse::toast("Sent to your servers"))
			.into_response(),
		Ok(failed) => {
			sse::signals(&json!({ "_note": format!("Not sent to: {}.", which(&failed)) }))
				.into_response()
		}
		Err(e) => sse::signals(&json!({ "_note": error::message(&e) })).into_response(),
	}
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;
	use serde_json::json;

	use crate::testing::{
		assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
	};
	use crate::tests::{PgPool, app, count, db_test};

	const TSIG: &str = "c2VjcmV0LXRzaWctdmFsdWU=";

	fn form(name: &str, zones: &str) -> serde_json::Value {
		json!({
			"name": name, "kind": "rfc2136", "zones": zones, "ns_server": "ns.example.com:53",
			"key_name": "acme.", "algorithm": "hmac-sha256", "url": "", "secret": TSIG,
		})
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_provider_is_added_listed_edited_and_deleted_and_its_secret_never_comes_back(
		db: PgPool,
	) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let path = format!("/teams/{team}/dns-providers");

		let (s, _, body) = get_html(&app, &path, Some(&alice)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(page_main(&body), "No DNS providers yet.");
		assert_contains(page_main(&body), "id=\"dns-form\"");

		// Several zones, split on lines and commas; the agent is not running, so the save says so.
		let (s, _, body) = post_signals(
			&app,
			&path,
			Some(&alice),
			&form(
				"internal",
				"Example.com.\ncorp.example.org, lab.example.net",
			),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "Saved, but not sent to");
		assert_contains(&body, "_error");
		assert_not_contains(&body, TSIG);
		assert_eq!(count(&db, "dns_providers").await, 1);

		let (_, _, body) = get_html(&app, &path, Some(&alice)).await;
		let main = page_main(&body);
		assert_contains(main, "internal");
		assert_contains(main, "example.com, corp.example.org, lab.example.net");
		assert_contains(main, "RFC 2136");
		assert_contains(main, "stored");
		assert_not_contains(main, TSIG);
		assert_not_contains(main, "c2VjcmV0");

		let id: i64 = sqlx::query_scalar("SELECT id FROM dns_providers")
			.fetch_one(&db)
			.await
			.unwrap();
		let mut edit = form("internal", "example.com");
		edit["secret"] = json!("");
		let (s, _, _) = post_signals(&app, &format!("{path}/{id}"), Some(&alice), &edit).await;
		assert_eq!(s, StatusCode::OK);
		let (version, zones): (i64, Vec<String>) =
			sqlx::query_as("SELECT version, zones FROM dns_providers")
				.fetch_one(&db)
				.await
				.unwrap();
		assert_eq!((version, zones), (2, vec!["example.com".to_owned()]));
		let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM dns_providers")
			.fetch_one(&db)
			.await
			.unwrap();
		assert!(
			!stored.is_empty(),
			"an empty secret on an edit keeps the stored one"
		);

		let (s, _, _) = post_signals(
			&app,
			&format!("{path}/{id}/delete"),
			Some(&alice),
			&json!({}),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		assert_eq!(count(&db, "dns_providers").await, 0);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn bad_input_is_told_and_nothing_is_stored(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let path = format!("/teams/{team}/dns-providers");

		let mut bad = form("x", "not a zone");
		let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
		assert_contains(&body, "_error");
		bad = form("x", "example.com");
		bad["kind"] = json!("carrier-pigeon");
		let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
		assert_contains(&body, "pick a kind of provider");
		bad = form("x", "example.com");
		bad["secret"] = json!("");
		let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
		assert_contains(&body, "needs a secret");
		assert_eq!(count(&db, "dns_providers").await, 0);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_stranger_gets_no_page_and_no_save(db: PgPool) {
		let app = app(db.clone()).await;
		let (_, team) = ui_session(&app, "alice").await;
		let (bob, _) = ui_session(&app, "bob").await;
		let path = format!("/teams/{team}/dns-providers");

		let (s, _, _) = get_html(&app, &path, Some(&bob)).await;
		assert_eq!(s, StatusCode::NOT_FOUND);
		// An action answers with the error in its stream, as every action of the UI does.
		let (_, _, body) = post_signals(&app, &path, Some(&bob), &form("x", "example.com")).await;
		assert_contains(&body, "_error");
		assert_eq!(count(&db, "dns_providers").await, 0);
	}
}
