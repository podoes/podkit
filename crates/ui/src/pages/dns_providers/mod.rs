//! DNS providers (team settings): how an ACME challenge gets answered by DNS, for the wildcard
//! and internal-only certificates HTTP-01 cannot get. A table of the team's providers and one
//! dialog that adds a provider or, from **Edit**, changes it.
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
	card_content, card_heading, card_section, dialog, dialog_cancel, dialog_open_button,
	empty_state, icon, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::dns_providers::service::{self, Input, TestInput, Tested};
use podkit_core::dns_providers::{DnsProvider, PushFailure};
use podkit_core::ids::{DnsProviderId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/dns-providers", get(page).post(create))
		.route("/teams/{team_id}/dns-providers/resend", post(resend))
		.route("/teams/{team_id}/dns-providers/{id}", post(update))
		.route("/teams/{team_id}/dns-providers/{id}/delete", post(remove))
		.route("/teams/{team_id}/dns-providers/{id}/test", post(test))
}

pub(crate) fn url(team: TeamId) -> String {
	format!("/teams/{team}/dns-providers")
}

const FORM_DIALOG: &str = "dns-provider-dialog";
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
		"{}; el.commandForElement || document.getElementById('{FORM_DIALOG}').showModal()",
		assign(&fields)
	)
}

fn kind_label(config: &DnsConfig) -> &'static str {
	match config {
		DnsConfig::Rfc2136 { .. } => "RFC 2136 (TSIG)",
		DnsConfig::Webhook { .. } => "Webhook",
	}
}

/// What a **Test** button runs: the server publishes and removes a record, which takes a few
/// seconds, and the answer is patched into the page.
fn testing(team: TeamId, p: &DnsProvider) -> String {
	format!(
		"$_testing_name = {}; @post({})",
		js_string(&p.name),
		js_string(&format!("{}/{}/test", url(team), p.id.0))
	)
}

fn rows(
	team: TeamId,
	providers: &[DnsProvider],
	can_update: bool,
	can_delete: bool,
) -> Vec<Vec<Markup>> {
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
							button type="button" class=(button_class(Variant::Ghost, Size::Sm))
								aria-label={ "Test " (p.name) } "data-on:click"=(testing(team, p))
								"data-indicator:_testing" "data-attr:disabled"="$_testing" { "Test" }
							button type="button" class=(button_class(Variant::Ghost, Size::Icon))
								aria-label={ "Edit " (p.name) } command="show-modal" commandfor=(FORM_DIALOG)
								aria-haspopup="dialog" "data-on:click"=(editing(p)) {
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

fn form_dialog(team: TeamId) -> Markup {
	let base = js_string(&url(team));
	let save = format!(
		"evt.preventDefault(); $_edit_id ? @post({base} + '/' + $_edit_id) : @post({base})"
	);
	dialog(
		FORM_DIALOG,
		"DNS provider",
		Some(
			"Answers ACME DNS-01 challenges. The secret is stored encrypted and never shown again.",
		),
		&html! {
			form id="dns-form" class="flex flex-col gap-4" "data-on:submit"=(save) {
				label class=(LABEL) {
					"Name"
					input class=(INPUT) type="text" required maxlength="60" placeholder="internal-zone" autocomplete="off" "data-bind:name";
				}
				fieldset class="ui-choice-grid" {
					legend class="ui-visually-hidden" { "Kind" }
					label class="ui-choice" {
						input type="radio" name="kind" value="rfc2136" "data-bind:kind";
						span class="flex flex-col gap-0.5" {
							span class="text-sm font-medium" { "RFC 2136" }
							span class="text-xs text-muted-foreground" { "A dynamic update signed with a TSIG key" }
						}
					}
					label class="ui-choice" {
						input type="radio" name="kind" value="webhook" "data-bind:kind";
						span class="flex flex-col gap-0.5" {
							span class="text-sm font-medium" { "Webhook" }
							span class="text-xs text-muted-foreground" { "Your service adds and removes the TXT record" }
						}
					}
				}
				label class=(LABEL) {
					"Zones"
					textarea class=(TEXTAREA) rows="2" required spellcheck="false" placeholder="example.com" "data-bind:zones" {}
					span class="cn-help" { "One per line or separated by commas. A zone covers its subdomains." }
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
						span class="cn-help" { "Gets POST <url>/present and <url>/cleanup with {\"fqdn\", \"value\"} as JSON. Use https. Plain http is only accepted for localhost." }
					}
				}
				label class=(LABEL) {
					span "data-text"="$kind == 'rfc2136' ? 'TSIG secret (base64)' : 'Basic-auth password (optional, user podkit)'" {}
					input class={ (INPUT) " font-mono" } type="password" autocomplete="new-password" spellcheck="false" "data-bind:secret";
					span class="cn-help" "data-show"="$_edit_id" style="display: none" { "Leave empty to keep the stored secret." }
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="dns-form" class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
				span "data-text"="$_edit_id ? 'Save changes' : 'Add provider'" { "Add provider" }
			}
		},
	)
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
		("_testing_name", json!("")),
	] {
		signals[key] = value;
	}
	let resend = format!(
		"@post({})",
		js_string(&format!("{}/resend", url(ctx.team.id)))
	);
	// Closing the form dialog puts it back to "add", with no typed secret.
	let on_close = assign(&blank());
	let body = html! {
		div class="ui-page-body" "data-signals"=(signals.to_string()) "data-on:close__capture"=(on_close) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "DNS providers" }
					p class="ui-lede" {
						"For ACME DNS-01 certificates, wildcards and hosts that cannot be reached from the internet."
					}
				}
				div class="ui-page-actions" {
					@if can_update && !providers.is_empty() {
						button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(resend)
							"data-indicator:_resending" "data-attr:disabled"="$_resending" {
							(icon("refresh-cw")) "Send again"
						}
					}
					@if can_create {
						(dialog_open_button(FORM_DIALOG, BUTTON, &html! { (icon("plus")) "Add provider" }))
					}
				}
			}
			p class="text-sm" role="status" "data-show"="$_note" "data-text"="$_note" style="display: none" {}
			p class="text-sm text-muted-foreground" "data-show"="$_testing" style="display: none" {
				"Testing " strong "data-text"="$_testing_name" {} ": this publishes a TXT record, looks for it and removes it. It takes a few seconds."
			}
			div id="dns-test-result" {}
			section class="cn-card cn-card-flush" aria-labelledby="dns-title" {
				div class="cn-card-head" { h2 id="dns-title" class="cn-card-title" { "Providers" } }
				@if providers.is_empty() {
					(empty_state(
						"globe",
						"No DNS providers yet.",
						Some(if can_create { "Add one. Its credentials are sent to your servers and used for DNS challenges." } else { "Ask someone who can manage domains to set one up." }),
						None,
					))
				} @else {
					div class="cn-card-body" {
						(table(
							"dns-provider-table",
							"DNS providers",
							&["Provider", "Kind", "Zones", "Secret", ""],
							&rows(ctx.team.id, &providers, can_update, can_delete),
						))
					}
				}
			}
			(cloudflare_card(ctx.team.id))
			@if can_create || can_update { (form_dialog(ctx.team.id)) }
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

/// The design's Cloudflare card: the tunnel settings live on their own page.
fn cloudflare_card(team: TeamId) -> Markup {
	card(&html! {
		(card_heading("Cloudflare", Some("podkit can publish an app through a Cloudflare Tunnel, so the server needs no open ports.")))
		(card_content(&html! {
			div {
				a class=(BUTTON_OUTLINE) href={ "/teams/" (team) "/cloudflare" } { "Set up Cloudflare" }
			}
		}))
	})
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
	let had_secret = podkit_core::dns_providers::find(&s.db, ctx.team.id, id)
		.await
		.ok()
		.flatten()
		.is_some_and(|p| p.secret.is_some());
	let typed_secret = !sig.secret.trim().is_empty();
	let result =
		async { service::update(&s, ctx.user.id, ctx.team.id, id, sig.input()?).await }.await;
	match result {
		Ok(done) if had_secret && !typed_secret && done.provider.secret.is_none() => {
			sse::error("Saved. The stored password was removed because the address changed; type it again to keep using it.")
				.into_response()
		}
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

/// One step of a test, in words a person can act on.
fn step_label(kind: proto::DnsTestStepKind) -> &'static str {
	match kind {
		proto::DnsTestStepKind::Reachable => "Reachable from containers",
		proto::DnsTestStepKind::Zone => "Find the zone",
		proto::DnsTestStepKind::Publish => "Publish the record",
		proto::DnsTestStepKind::Visible => "See it on the name server",
		proto::DnsTestStepKind::Remove => "Remove the record",
		proto::DnsTestStepKind::Gone => "See that it is gone",
		proto::DnsTestStepKind::Unknown => "A step this version does not know",
	}
}

fn result_card(name: &str, tested: &Tested) -> Markup {
	let report = &tested.report;
	let verdict = if report.ok() { "passed" } else { "failed" };
	html! {
		div id="dns-test-result" {
			(card(&html! {
				(card_section(
					&format!("Test of {name}: {verdict}"),
					Some(&format!("Run on {} in the zone {}.", tested.server, tested.zone)),
					None,
				))
				(card_content(&html! {
					ol class="flex flex-col gap-2 text-sm" role="status" {
						@for step in &report.steps {
							li {
								strong {
									(step_label(step.step)) ": "
									@match step.status {
										proto::DnsTestStatus::Ok => { "passed" }
										proto::DnsTestStatus::Warning => { span class="text-warning" { "warning" } }
										proto::DnsTestStatus::Failed => { span class="text-destructive" { "failed" } }
										proto::DnsTestStatus::Skipped => { "not checked" }
										proto::DnsTestStatus::Unknown => { span class="text-warning" { "unknown" } }
									}
								}
								br;
								span class="text-muted-foreground" { (step.detail) }
							}
						}
					}
					@if report.left_behind {
						p class="mt-3 text-sm text-destructive" role="alert" {
							"The record may still be in the zone. Remove the TXT record "
							span class="ui-mono" { (report.record) } " with the value "
							span class="ui-mono break-all" { (report.value) } " by hand."
						}
					}
				}))
			}))
		}
	}
}

async fn test(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, DnsProviderId)>,
) -> Response {
	let tested = service::test(&s, ctx.user.id, ctx.team.id, id, TestInput::default()).await;
	match tested {
		Ok(tested) => {
			let name = podkit_core::dns_providers::find(&s.db, ctx.team.id, id)
				.await
				.ok()
				.flatten()
				.map_or_else(|| "the provider".to_owned(), |p| p.name);
			sse::patch(&result_card(&name, &tested))
				.and(sse::signals(&json!({ "_note": "" })))
				.into_response()
		}
		Err(e) => sse::signals(&json!({ "_note": error::message(&e) })).into_response(),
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
mod tests;
