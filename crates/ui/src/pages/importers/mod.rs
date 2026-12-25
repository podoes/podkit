//! Settings → Import: bring projects over from Coolify, Dokploy or CapRover.
//!
//! One screen, three steps on it: pick the platform and give its address and credential, read it
//! and see what would be made (the report of what did not map, then the plan against this team),
//! apply. Everything goes through [`podkit_core::importers::service`], which authorizes as the JSON API
//! does, so a forged POST is refused the same way.
//!
//! The credential is read once, by the plan. It is cleared from the form as soon as the plan
//! answers and is never stored; the secrets the source held wait, encrypted, in the preview the
//! page keeps an id for, and nothing here ever puts a value on a page.

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::{Checkbox, RadioCards};
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, InputKind, PasswordField, SelectField};
use chadcn_components::icon as icons;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use super::iac::plan_view;
use super::settings::{settings_body, settings_crumbs};
use crate::act;
use crate::components::{LogoSize, logo};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::iac::service::ImportOutcome;
use podkit_core::importers::service::{self, Request};
use podkit_core::importers::{Credentials, Source};
use podkit_core::servers::{self, ServerStatus};
use podkit_core::state::AppState;

#[cfg(test)]
mod tests;
mod view;

const DIALOG: Id<'static> = Id::new("import-apply");
const TITLE: &str = "Import";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/import", get(page))
		.route("/teams/{team_id}/settings/import/plan", post(plan))
		.route("/teams/{team_id}/settings/import/apply", post(apply))
}

/// What the form sends. `imp_id` is the preview a plan made; the underscore signals stay in the
/// browser.
#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the `imp_` prefix names the page's signals"
)]
struct Signals {
	imp_source: String,
	imp_url: String,
	imp_token: String,
	imp_server: String,
	imp_deploy: bool,
	imp_id: String,
}

impl Signals {
	fn source(&self) -> Result<Source, ServerError> {
		Source::parse(&self.imp_source).ok_or_else(|| {
			ServerError::Validation("Choose the platform to import from.".to_owned())
		})
	}
}

fn can_import(ctx: &TeamCtx) -> bool {
	ctx.perms.can(Action::Create, Resource::Project)
}

fn blurb(source: Source) -> &'static str {
	match source {
		Source::Coolify => "v4, with an API token",
		Source::Dokploy => "with an API key",
		Source::Caprover => "with the dashboard password",
	}
}

fn start_card(mark: &Markup, title: &str, hint: &str, start: &Markup) -> Markup {
	let body = html! {
		(mark)
		div {
			h2 { (title) }
			p { (hint) }
		}
		(start)
	};
	html! { li { (Card::new().flush().class("ui-import-card").body(body)) } }
}

/// One card per place to bring things from. A platform's card picks it in the form below and
/// puts the keyboard in the address field.
fn sources(ctx: &TeamCtx, ready: bool) -> Markup {
	let projects = format!("/teams/{}/projects", ctx.team.id);
	let start = |from: &str, href: &str| {
		Button::link("Start", href)
			.attr("aria-label", format_args!("Start with {from}"))
			.render()
	};
	html! {
		ul class="ui-import-cards" aria-label="Import from" {
			@for source in Source::ALL {
				@let pick = format!(
					"$imp_source = '{}'; const f = document.getElementById('imp-url'); f?.scrollIntoView({{ block: 'center' }}); f?.focus()",
					source.as_str()
				);
				(start_card(&logo(source.as_str(), LogoSize::Md), source.label(), blurb(source), &Button::new("Start")
					.disabled(!ready)
					.attr("aria-label", format_args!("Start with {}", source.label()))
					.attr("data-on:click", &pick)
					.render()))
			}
			(start_card(&logo("Compose", LogoSize::Md), "Compose file", "Paste it into a project",
				&start("a Compose file", &projects)))
			(start_card(&logo("podkit", LogoSize::Md), "podkit export", "A podkit.toml from another podkit",
				&start("a podkit export", &format!("/teams/{}/import", ctx.team.id))))
		}
	}
}

/// Which platform the form reads, under the cards.
fn source_picker() -> Markup {
	Source::ALL
		.into_iter()
		.fold(
			RadioCards::new(Label("Import from"), "source").hide_label(),
			|cards, source| cards.card(source.as_str(), source.label(), ""),
		)
		.attr("data-bind", "imp_source")
		.render()
}

/// The help under the credential: what to make on each platform, shown for the one picked.
fn credential_help() -> Markup {
	let line = |source: Source, text: &str| {
		html! {
			span "data-show"=(format!("$imp_source == '{}'", source.as_str())) style="display: none" {
				(text)
			}
		}
	};
	html! {
		(line(Source::Coolify, "A token with the read and read:sensitive abilities; without read:sensitive the variables come over without values."))
		(line(Source::Dokploy, "An API key from the profile page of a user who can read the projects."))
		(line(Source::Caprover, "The dashboard password. It is used to log in once; podkit only reads."))
		span { " It is used for this read only and is never stored." }
	}
}

fn form(servers: &[(String, String)]) -> Markup {
	let server = servers.iter().fold(
		SelectField::new(Label("Put everything on"), "server")
			.id("imp-server")
			.required()
			.help(
				"The server the applications and databases run on. Move them later if you need to.",
			)
			.flag("data-bind:imp_server"),
		|select, (name, _)| select.option(name, name),
	);
	html! {
		(source_picker())
		(Input::new(Label("Address"), "url")
			.id("imp-url")
			.kind(InputKind::Url)
			.required()
			.autocomplete("off")
			.placeholder("https://coolify.example.com")
			.help("Where you open the platform in a browser.")
			.attr("inputmode", "url")
			.attr("autocapitalize", "none")
			.attr("autocorrect", "off")
			.attr("spellcheck", "false")
			.flag("data-bind:imp_url"))
		(PasswordField::new(Label("Credential"), "token")
			.id("imp-token")
			.new_password()
			.required()
			.help(credential_help())
			.attr("autocapitalize", "none")
			.attr("autocorrect", "off")
			.attr("spellcheck", "false")
			.flag("data-bind:imp_token"))
		(server)
	}
}

fn apply_button() -> Markup {
	Button::new("Import\u{2026}")
		.variant(Variant::Primary)
		.icon(icons::CHECK)
		.opens(DIALOG)
		.render()
}

fn apply_dialog(post_to: &str) -> Markup {
	Dialog::new(DIALOG, "Import into this team?")
		.description("What the plan shows is made; nothing on the source is changed.")
		.body(html! {
			div class="flex flex-col gap-3" {
				p class="text-sm" {
					"Variables are stored encrypted, like the ones you type in. Databases start empty: dump the data on the source and restore it here."
				}
				(Checkbox::new(Label("Deploy after importing"), "deploy")
					.id("imp-deploy")
					.help("Queue a deploy of every application and stack that is made. Leave it off to look first.")
					.flag("data-bind:imp_deploy"))
			}
		})
		.footer(html! {
			(Button::new("Not yet").closes(DIALOG).flag("autofocus"))
			(Button::new("Import")
				.variant(Variant::Primary)
				.attr("data-on:click", act::post(post_to))
				.attr("data-busy-label", "Importing\u{2026}")
				.flag("data-indicator:_applying")
				.attr("data-attr:disabled", "$_applying"))
		})
		.render()
}

fn signals(first_server: &str) -> String {
	json!({
		"imp_source": "coolify", "imp_url": "", "imp_token": "", "imp_server": first_server,
		"imp_deploy": false, "imp_id": "",
		"_error": "", "_busy": false, "_applying": false,
	})
	.to_string()
}

async fn active_servers(s: &AppState, ctx: &TeamCtx) -> Result<Vec<(String, String)>, ServerError> {
	Ok(servers::service::list(&s.db, ctx.user.id, ctx.team.id)
		.await?
		.into_iter()
		.filter(|x| x.status == ServerStatus::Active)
		.map(|x| (x.name, x.hostname))
		.collect())
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	if !can_import(&ctx) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let servers = active_servers(&s, &ctx)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let first = servers.first().map(|(n, _)| n.as_str()).unwrap_or_default();
	let base = format!("/teams/{}/settings/import", ctx.team.id);
	let plan_post = act::submit(&format!("{base}/plan"));
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals(first)) {
			(sources(&ctx, !servers.is_empty()))
			(Card::new()
				.flush()
				.title("Import from another platform")
				.description("podkit reads the instance, shows what it would make and what it cannot, then imports. The source is only read.")
				.body(html! {
					@if servers.is_empty() {
						p class="text-sm" { "No server is ready yet. Add one under Servers, or wait until it answers." }
					} @else {
						form id="import-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(plan_post) "data-indicator:_busy" {
							(form(&servers))
							(form_error())
							div class="flex justify-end" {
								(Button::new("Read and plan")
									.variant(Variant::Primary)
									.submit()
									.icon(icons::UPLOAD)
									.attr("data-busy-label", "Reading\u{2026}")
									.attr("data-attr:disabled", "$_busy"))
							}
						}
					}
				}))
			(plan_view_empty())
			(apply_dialog(&format!("{base}/apply")))
		}
	};
	Ok(app_page(
		&ctx,
		TITLE,
		&settings_crumbs(&ctx, TITLE),
		&settings_body(&ctx, &content),
	))
}

fn plan_view_empty() -> Markup {
	html! { div id=(view::RESULT) aria-live="polite" {} }
}

/// The result region: the report, then the plan per project, then the button that imports.
fn previewed(preview: &service::Preview) -> Markup {
	let plans = plan_view::projects_inner(&preview.plans);
	let ok = !preview.has_issues() && preview.plans.iter().any(|p| !p.plan.changes.is_empty());
	html! {
		div id=(view::RESULT) aria-live="polite" class="flex flex-col gap-6" {
			(Card::new().flush().title("What was read").body(view::report(preview.source, &preview.report)))
			@if preview.plans.is_empty() {
				(Card::new().flush().body(html! { p class="text-sm" { "Nothing could be imported. The report above says why." } }))
			} @else {
				(Card::new()
					.flush()
					.title("What would be made")
					.description("Planned against this team. Nothing is made until you import.")
					.body(html! {
						(plans)
						@if ok { div class="ui-iac-foot" { (apply_button()) } }
					}))
			}
		}
	}
}

async fn plan(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let source = match sig.source() {
		Ok(source) => source,
		Err(e) => return error::action(&e),
	};
	let request = Request {
		source,
		credentials: Credentials {
			url: sig.imp_url.clone(),
			token: sig.imp_token.clone(),
		},
		server: sig.imp_server.clone(),
	};
	match service::preview(&s, ctx.user.id, ctx.team.id, &request).await {
		Ok(preview) => sse::patch(&previewed(&preview))
			.and(sse::signals(&json!({
				"imp_id": preview.id,
				// The credential has done its one job.
				"imp_token": "",
				"_error": "",
			})))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let source = match sig.source() {
		Ok(source) => source,
		Err(e) => return closing(sse::error(&error::message(&e))),
	};
	match service::apply(
		&s,
		ctx.user.id,
		ctx.team.id,
		source,
		&sig.imp_id,
		sig.imp_deploy,
	)
	.await
	{
		Ok(applied) => match applied.outcome {
			ImportOutcome::Done(done) => closing(
				sse::patch(&result(&plan_view::imported_inner(&done)))
					.and(sse::signals(&json!({ "imp_id": "", "_error": "" })))
					.and(sse::toast("Import finished.")),
			),
			ImportOutcome::Refused(plans) => {
				closing(sse::patch(&result(&plan_view::projects_inner(&plans))))
			}
		},
		Err(e) => closing(sse::error(&error::message(&e))),
	}
}

/// The result region with `inside` in it.
fn result(inside: &Markup) -> Markup {
	html! { div id=(view::RESULT) aria-live="polite" { (inside) } }
}

/// The confirm dialog closes whatever happened; the result is on the page.
fn closing(events: sse::Events) -> Response {
	events
		.and(sse::script(&format!(
			"document.getElementById({})?.close()",
			js_string(DIALOG.as_str())
		)))
		.into_response()
}
