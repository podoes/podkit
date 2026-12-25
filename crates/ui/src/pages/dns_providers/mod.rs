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
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::RadioCards;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input as TextInput, PasswordField, SelectField, TextArea};
use chadcn_components::icon as chad;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use proto::DnsConfig;
use serde::Deserialize;
use serde_json::json;

use crate::act;
use crate::components::{Confirm, empty_state, glyph, table};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::servers::kit::while_busy;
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
const FORM_ID: Id<'static> = Id::new(FORM_DIALOG);
const DELETE_DIALOG: Id<'static> = Id::new("delete-dns-dialog");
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
			let test = format!("Test {}", p.name);
			let edit = format!("Edit {}", p.name);
			let delete = format!("Delete {}", p.name);
			vec![
				html! { strong { (p.name) } },
				html! { (kind_label(&p.config.0)) },
				html! { span class="ui-mono" { (p.zones.join(", ")) } },
				html! { (if p.secret.is_some() { "stored" } else { "none" }) },
				html! {
					div class="flex gap-1 justify-end" {
						@if can_update {
							(Button::new("Test")
								.variant(Variant::Ghost)
								.size(Size::Small)
								.attr("aria-label", &test)
								.attr("data-on:click", testing(team, p))
								.flag("data-indicator:_testing")
								.attr("data-attr:disabled", "$_testing"))
							(IconButton::new(Label(&edit), glyph("pencil"))
								.variant(Variant::Ghost)
								.opens(FORM_ID)
								.attr("data-on:click", editing(p)))
						}
						@if can_delete {
							(IconButton::new(Label(&delete), chad::TRASH)
								.variant(Variant::Ghost)
								.opens(DELETE_DIALOG)
								.attr("data-on:click", &open))
						}
					}
				},
			]
		})
		.collect()
}

fn delete_dialog(team: TeamId) -> Markup {
	let action = act::post_row(&url(team), "_del_id", "delete");
	Confirm::new(
		DELETE_DIALOG.as_str(),
		"Delete this DNS provider?",
		"Delete provider",
		action,
	)
	.description(
		"Its credentials are removed from the servers. Certificates already issued stay valid until they expire.",
	)
	.stacked()
	.body(html! { p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" } })
	.error("_delete_error")
	.render()
}

/// A field for a name, an address or a key: nothing corrected, nothing suggested.
fn typed<'a>(label: &'a str, id: &'a str, placeholder: &'a str) -> TextInput<'a> {
	TextInput::new(Label(label), id)
		.autocomplete("off")
		.placeholder(placeholder)
		.class("font-mono")
		.attr("spellcheck", "false")
}

/// The secret, under the name it has for one kind of provider. Both kinds bind one signal.
fn secret_field<'a>(label: &'a str, id: &'a str) -> PasswordField<'a> {
	PasswordField::new(Label(label), "secret")
		.id(id)
		.new_password()
		.help(html! { span "data-show"="$_edit_id" style="display: none" { "Leave empty to keep the stored secret." } })
		.class("font-mono")
		.attr("spellcheck", "false")
		.flag("data-bind:secret")
}

fn form_dialog(team: TeamId) -> Markup {
	let base = js_string(&url(team));
	let save = format!(
		"evt.preventDefault(); $_edit_id ? @post({base} + '/' + $_edit_id) : @post({base})"
	);
	let algorithm = ALGORITHMS.iter().fold(
		SelectField::new(Label("Algorithm"), "algorithm"),
		|select, algorithm| select.option(algorithm, algorithm),
	);
	Dialog::new(FORM_ID, "DNS provider")
		.description(
			"Answers ACME DNS-01 challenges. The secret is stored encrypted and never shown again.",
		)
		.body(html! {
			form id="dns-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
				(TextInput::new(Label("Name"), "name")
					.id("dns-name")
					.required()
					.placeholder("internal-zone")
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("data-bind:name"))
				(RadioCards::new(Label("Kind"), "kind")
					.card("rfc2136", "RFC 2136", "A dynamic update signed with a TSIG key")
					.card("webhook", "Webhook", "Your service adds and removes the TXT record")
					.flag("data-bind:kind"))
				(TextArea::new(Label("Zones"), "zones")
					.id("dns-zones")
					.rows(2)
					.required()
					.help("One per line or separated by commas. A zone covers its subdomains.")
					.class("font-mono text-sm")
					.attr("spellcheck", "false")
					.attr("placeholder", "example.com")
					.flag("data-bind:zones"))
				div class="flex flex-col gap-4" "data-show"="$kind == 'rfc2136'" {
					(typed("Name server", "ns_server", "ns1.example.com:53").flag("data-bind:ns_server"))
					div class="ui-pair" {
						(typed("TSIG key name", "key_name", "acme.").flag("data-bind:key_name"))
						(algorithm.flag("data-bind:algorithm"))
					}
					(secret_field("TSIG secret (base64)", "dns-secret-tsig"))
				}
				div class="flex flex-col gap-4" "data-show"="$kind == 'webhook'" {
					(typed("Webhook URL", "url", "https://dns.example.com/acme")
						.help("Gets POST <url>/present and <url>/cleanup with {\"fqdn\", \"value\"} as JSON. Use https. Plain http is only accepted for localhost.")
						.attr("inputmode", "url")
						.flag("data-bind:url"))
					(secret_field("Basic-auth password (optional, user podkit)", "dns-secret-webhook"))
				}
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(FORM_ID))
			(while_busy(Button::new("Add provider")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "dns-form")
				.attr("data-text", "$_edit_id ? 'Save changes' : 'Add provider'")))
		})
		.render()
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
						(Button::new("Send again")
							.icon(glyph("refresh-cw"))
							.attr("data-on:click", &resend)
							.flag("data-indicator:_resending")
							.attr("data-attr:disabled", "$_resending"))
					}
					@if can_create {
						(Button::new("Add provider").variant(Variant::Primary).icon(chad::PLUS).opens(FORM_ID))
					}
				}
			}
			p class="text-sm" role="status" "data-show"="$_note" "data-text"="$_note" style="display: none" {}
			p class="text-sm text-muted-foreground" "data-show"="$_testing" style="display: none" {
				"Testing " strong "data-text"="$_testing_name" {} ": this publishes a TXT record, looks for it and removes it. It takes a few seconds."
			}
			div id="dns-test-result" {}
			(Card::new().flush()
				.title("Providers")
				.attr("role", "region")
				.attr("aria-label", "Providers")
				.body(if providers.is_empty() {
					empty_state(
						"globe",
						"No DNS providers yet.",
						Some(if can_create { "Add one. Its credentials are sent to your servers and used for DNS challenges." } else { "Ask someone who can manage domains to set one up." }),
						None,
					)
				} else {
					table(
						"dns-provider-table",
						"DNS providers",
						&["Provider", "Kind", "Zones", "Secret", ""],
						&rows(ctx.team.id, &providers, can_update, can_delete),
					)
				}))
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
	let setup = format!("/teams/{team}/cloudflare");
	Card::new()
		.flush()
		.title("Cloudflare")
		.description(
			"podkit can publish an app through a Cloudflare Tunnel, so the server needs no open ports.",
		)
		.body(html! { div { (Button::link("Set up Cloudflare", &setup)) } })
		.render()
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
	let title = format!("Test of {name}: {verdict}");
	let run = format!("Run on {} in the zone {}.", tested.server, tested.zone);
	let card = Card::new()
		.flush()
		.title(&title)
		.description(&run)
		.body(html! {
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
		});
	html! { div id="dns-test-result" { (card) } }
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
