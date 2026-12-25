//! Infrastructure as code in the web UI: a project's page to export it, to plan a file against
//! it and to apply the file; and the team-level import that makes new projects from a file.
//!
//! A Configure surface: the person is here to bring a file and see what it would do before
//! it does it. The page is a form, then the plan under it as a diff, then one confirmed
//! button. Every action goes through [`podkit_core::iac::service`], which authorizes and scopes it
//! exactly as the JSON API does, so a forged POST is refused the same way.

use crate::pages::project_url;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use chadcn::{Attributes, Icon, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input as TextInput, PasswordField};
use chadcn_components::file_drop::FileDrop;
use chadcn_components::icon as icons;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use crate::act;
use crate::components::{glyph, later_notice, page_head};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::bundle;
use podkit_core::error::{AppResult, ServerError};
use podkit_core::iac::objects::Secrets;
use podkit_core::iac::service::{self, ImportOutcome, Input, Outcome};
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::state::AppState;

pub(super) mod plan_view;
#[cfg(test)]
mod tests;

/// The largest file taken from the form: a podkit.toml is text of a few kilobytes.
const MAX_FILE: usize = 2 * 1024 * 1024;

const APPLY_DIALOG: Id<'static> = Id::new("iac-apply");

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/iac",
			get(project_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/iac/export",
			get(download),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/iac/plan",
			post(project_plan),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/iac/apply",
			post(project_apply),
		)
		// Under `iac` so that it cannot shadow an environment's slug.
		.route(
			"/teams/{team_id}/projects/{project_id}/iac/bundle",
			get(bundle_page).post(bundle_download),
		)
		.route("/teams/{team_id}/import", get(import_page))
		.route("/teams/{team_id}/import/plan", post(import_plan))
		.route("/teams/{team_id}/import/apply", post(import_apply))
}

fn iac_url(team: TeamId, project: ProjectId) -> String {
	format!("{}/iac", project_url(team, project))
}

/// What the form sends: the files as Datastar reads them (name, base64 contents), and the
/// two options.
#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the names are the Datastar signals of the form"
)]
struct Signals {
	iac_file: Vec<Upload>,
	iac_secrets: Vec<Upload>,
	iac_prune: bool,
	iac_deploy: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Upload {
	contents: String,
}

fn text_of(files: &[Upload], what: &str) -> AppResult<Option<String>> {
	let Some(file) = files.first() else {
		return Ok(None);
	};
	let bytes = base64::engine::general_purpose::STANDARD
		.decode(file.contents.trim())
		.map_err(|_| ServerError::Validation(format!("The {what} could not be read.")))?;
	if bytes.len() > MAX_FILE {
		return Err(ServerError::Validation(format!("The {what} is too large.")));
	}
	String::from_utf8(bytes)
		.map(Some)
		.map_err(|_| ServerError::Validation(format!("The {what} is not UTF-8 text.")))
}

impl Signals {
	fn input(&self) -> AppResult<Input> {
		let text = text_of(&self.iac_file, "file")?
			.ok_or_else(|| ServerError::Validation("Choose a podkit.toml first.".to_owned()))?;
		let secrets = match text_of(&self.iac_secrets, "secrets file")? {
			Some(t) => Secrets::parse(&t).map_err(ServerError::Validation)?,
			None => Secrets::default(),
		};
		Ok(Input {
			text,
			secrets,
			prune: self.iac_prune,
			deploy: self.iac_deploy,
			reuse_networks: Vec::new(),
		})
	}
}

fn can_apply(ctx: &TeamCtx) -> bool {
	ctx.perms.can(Action::Update, Resource::Application)
		|| ctx.perms.can(Action::Create, Resource::Application)
}

/// The signals of the form; underscore ones stay in the browser.
fn signals() -> String {
	json!({
		"iac_file": [], "iac_secrets": [], "iac_prune": false, "iac_deploy": false,
		"_error": "", "_busy": false, "_applying": false,
	})
	.to_string()
}

/// The two file pickers and the options: the same on both pages.
fn form_fields(prune_hint: &str) -> Markup {
	let file = |label: &'static str, name: &'static str, id: &'static str| {
		FileDrop::new(Label(label), name)
			.id(id)
			.accept(".toml,application/toml,text/plain")
	};
	html! {
		(file("File", "file", "iac-file")
			.required()
			.help("A podkit.toml, for instance one you exported and edited.")
			.flag("data-bind:iac_file"))
		(file("Secrets file (optional)", "secrets", "iac-secrets")
			.help("A flat TOML table of NAME = \"value\" for the ${secret:NAME} placeholders. It is read once and never stored.")
			.flag("data-bind:iac_secrets"))
		fieldset class="ui-iac-options" {
			legend { "Options" }
			(Checkbox::new(Label("Prune"), "prune")
				.id("iac-prune")
				.help(prune_hint)
				.flag("data-bind:iac_prune"))
			(Checkbox::new(Label("Deploy after applying"), "deploy")
				.id("iac-deploy")
				.help("Queue a deploy of every application and stack the apply creates or changes.")
				.flag("data-bind:iac_deploy"))
		}
	}
}

fn apply_button() -> Markup {
	Button::new("Apply\u{2026}")
		.variant(Variant::Primary)
		.icon(icons::CHECK)
		.opens(APPLY_DIALOG)
		.render()
}

fn apply_dialog(post_to: &str, what: &str) -> Markup {
	Dialog::new(APPLY_DIALOG, &format!("Apply this file to {what}?"))
		.description("The file is planned again against what exists now, then applied. A change that fails stops the rest.")
		.body(html! {
			div class="flex flex-col gap-3" {
				p class="text-sm" { "Changes go through the same checks as the pages do, so anything you may not do is refused before it starts." }
				p class="text-sm text-destructive" "data-show"="$iac_prune" style="display: none" {
					"Prune is on: what the file leaves out is deleted."
				}
				p class="text-sm" "data-show"="$iac_deploy" style="display: none" {
					"Deploy is on: applications and stacks that change are deployed."
				}
			}
		})
		.footer(html! {
			(Button::new("Not yet").closes(APPLY_DIALOG).flag("autofocus"))
			(Button::new("Apply")
				.variant(Variant::Primary)
				.attr("data-on:click", act::post(post_to))
				.attr("data-busy-label", "Applying\u{2026}")
				.flag("data-indicator:_applying")
				.attr("data-attr:disabled", "$_applying"))
		})
		.render()
}

/// A form's submit, off while the request runs and saying what it does meanwhile.
fn plan_button(icon: Icon, busy: &str) -> Markup {
	Button::new("Plan")
		.variant(Variant::Primary)
		.submit()
		.icon(icon)
		.attr("data-busy-label", busy)
		.attr("data-attr:disabled", "$_busy")
		.render()
}

fn crumbs<'a>(ctx: &TeamCtx, project: Option<(&'a str, String)>) -> Vec<Crumb<'a>> {
	let mut crumbs = vec![("Projects", Some(format!("/teams/{}/projects", ctx.team.id)))];
	if let Some((name, url)) = project {
		crumbs.push((name, Some(url)));
		crumbs.push(("Infrastructure as code", None));
	} else {
		crumbs.push(("Import", None));
	}
	crumbs
}

// ----- a project

async fn project_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
) -> Result<Markup, Response> {
	let project = service::project(&s, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	// The same text as the download. A role that may not export still gets to see the page.
	let current = service::export(&s, ctx.user.id, ctx.team.id, project.id)
		.await
		.ok();
	let base = iac_url(ctx.team.id, project.id);
	let plan_post = act::submit(&format!("{base}/plan"));
	let body = html! {
		div class="ui-wide ui-page-body" data-signals=(signals()) {
			(page_head(
				"Infrastructure as code",
				Some("Describe this project in a podkit.toml you can keep in git. Plan a file to see what it would change, then apply it."),
				Some(&download_button(&base)),
			))
			div class="ui-two" {
				@if let Some(text) = &current {
					(Card::new()
						.flush()
						.title("podkit.toml")
						.description(&format!("What {} looks like as a file now.", project.name))
						.body(html! { pre class="ui-compose" tabindex="0" { (text) } }))
				}
				(Card::new()
					.flush()
					.title("Plan a file")
					.description("Nothing changes until you apply.")
					.body(html! {
						form id="iac-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(plan_post) "data-indicator:_busy" {
							(form_fields("Delete what the file leaves out. Without it nothing is ever deleted."))
							(form_error())
							div class="flex justify-end" { (plan_button(glyph("file-text"), "Planning\u{2026}")) }
						}
						(plan_view::empty())
					}))
			}
			(later_notice(
				"Planning and applying the file in your repository on every push.",
				Some(&html! { "plan and apply a file here." }),
			))
			@if can_apply(&ctx) {
				(apply_dialog(&format!("{base}/apply"), "this project"))
			}
		}
	};
	let name = project.name.clone();
	let url = project_url(ctx.team.id, project.id);
	Ok(app_page(
		&ctx,
		"Infrastructure as code",
		&crumbs(&ctx, Some((name.as_str(), url))),
		&body,
	))
}

async fn download(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
) -> Response {
	match service::export(&s, ctx.user.id, ctx.team.id, project).await {
		Ok(text) => (
			[
				(header::CONTENT_TYPE, "application/toml; charset=utf-8"),
				(
					header::CONTENT_DISPOSITION,
					"attachment; filename=\"podkit.toml\"",
				),
			],
			text,
		)
			.into_response(),
		Err(e) => error::page(&ctx, &e),
	}
}

async fn project_plan(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let input = match sig.input() {
		Ok(input) => input,
		Err(e) => return error::action(&e),
	};
	match service::plan(&s, ctx.user.id, ctx.team.id, project, &input).await {
		Ok(plan) => {
			let apply = can_apply(&ctx).then(apply_button);
			sse::patch(&plan_view::planned(&plan, apply.as_ref()))
				.and(sse::signals(&json!({ "_error": "" })))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn project_apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let input = match sig.input() {
		Ok(input) => input,
		Err(e) => return closing(sse::error(&error::message(&e))),
	};
	match service::apply(&s, ctx.user.id, ctx.team.id, project, &input).await {
		Ok(Outcome::Done(done)) => closing(if done.report.failed.is_some() {
			sse::patch(&plan_view::applied(&done))
		} else {
			sse::patch(&plan_view::applied(&done)).and(sse::toast("File applied."))
		}),
		Ok(Outcome::Refused(plan)) => closing(sse::patch(&plan_view::planned(&plan, None))),
		Err(e) => closing(sse::error(&error::message(&e))),
	}
}

/// The confirm dialog closes whatever happened; the result is under the form.
fn closing(events: sse::Events) -> Response {
	events
		.and(sse::script(&format!(
			"document.getElementById({})?.close()",
			js_string(APPLY_DIALOG.as_str())
		)))
		.into_response()
}

// ----- export and import of a project

/// The bundle export: a plain form, so the browser writes the download straight to disk.
fn bundle_form(action: &str, can_stop: bool, buckets: &[String]) -> Markup {
	let passphrase = format!("Passphrase, at least {} characters", bundle::MIN_PASSPHRASE);
	html! {
		form method="post" action=(action) class="flex flex-col gap-4" {
			p {
				"One sealed file with the project, its secret values and the data of its volumes and databases. Nothing in it can be read without the key."
			}
			@if !buckets.is_empty() {
				p { "Left out: the buckets " (buckets.join(", ")) " and their objects. Make them again where you import." }
			}
			(PasswordField::new(Label(&passphrase), "passphrase")
				.new_password()
				.attr("minlength", bundle::MIN_PASSPHRASE))
			(TextInput::new(Label("Or an age public key"), "recipient")
				.autocomplete("off")
				.placeholder("age1…")
				.attr("spellcheck", "false"))
			@if can_stop {
				(Checkbox::new(Label("Stop the applications and stacks while their data is read"), "stop")
					.value("on"))
			}
			div class="flex justify-end" {
				(Button::new("Export bundle")
					.variant(Variant::Primary)
					.submit()
					.icon(glyph("download")))
			}
		}
	}
}

/// The project's file, as the browser downloads it.
fn download_button(base: &str) -> Markup {
	Button::link("Download podkit.toml", &format!("{base}/export"))
		.icon(glyph("download"))
		.attr("download", "podkit.toml")
		.render()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BundleForm {
	passphrase: String,
	recipient: String,
	/// A checkbox is absent when unticked.
	stop: Option<String>,
}

async fn bundle_download(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Form(form): Form<BundleForm>,
) -> Result<Response, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e).into_response();
	let options = bundle::export::Options {
		seal: bundle::seal_of(Some(form.passphrase), Some(form.recipient)).map_err(fail)?,
		stop: form.stop.is_some(),
	};
	bundle::download(&s, ctx.user.id, ctx.team.id, project, options)
		.await
		.map_err(fail)
}

async fn bundle_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
) -> Result<Markup, Response> {
	let project = service::project(&s, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_export = service::export(&s, ctx.user.id, ctx.team.id, project.id)
		.await
		.is_ok();
	let base = iac_url(ctx.team.id, project.id);
	let title = format!("Export {}", project.name);
	let can_bundle = can_export
		&& ctx.perms.can(Action::Read, Resource::Backup)
		&& [
			Resource::EnvVar,
			Resource::Application,
			Resource::Database,
			Resource::Model,
			Resource::Stack,
			Resource::Volume,
		]
		.into_iter()
		.all(|r| ctx.perms.can(Action::Update, r));
	let can_stop = ctx.perms.can(Action::Update, Resource::Deployment)
		&& ctx.perms.can(Action::Update, Resource::Stack);
	let buckets: Vec<String> = if can_bundle {
		podkit_core::buckets::list(&s.db, project.id, None)
			.await
			.map_err(|e| error::page(&ctx, &e.into()))?
			.into_iter()
			.map(|b| b.name)
			.collect()
	} else {
		Vec::new()
	};
	let body = html! {
		div class="ui-wide ui-page-body" {
			(page_head(
				&title,
				Some("The project and its data as one bundle, or its settings alone."),
				None,
			))
			div class="ui-two" {
				(Card::new().flush().title("Export").body(html! {
					div class="flex flex-col gap-4" {
						@if can_bundle {
							(bundle_form(&format!("{base}/bundle"), can_stop, &buckets))
						}
						@if can_export {
							p { "Without data: the project as a podkit.toml, with secrets left as placeholders, or as Podman Quadlet units." }
							div class="flex flex-wrap gap-3" {
								(download_button(&base))
								(Button::link("Eject to Quadlet", &crate::pages::quadlet::export_url(ctx.team.id, project.id))
									.icon(glyph("package")))
							}
						} @else {
							p { "Your role cannot export this project." }
						}
					}
				}))
				(Card::new().flush().title("Import").body(html! {
					div class="flex flex-col gap-4" {
						@if ctx.perms.can(Action::Create, Resource::Project) {
							p { "Bundles are imported on the command line, which shows the plan first and makes a new project only with --apply:" }
							pre class="whitespace-pre-wrap break-words text-sm" {
								code { "podkit project import " (project.slug) ".podkit --map-server local=local\n" }
								code { "podkit project import " (project.slug) ".podkit --map-server local=local --apply --deploy" }
							}
							p {
								"A podkit.toml alone: "
								a class="ui-link" href={ "/teams/" (ctx.team.id) "/import" } { "make new projects from it" }
								"."
							}
						} @else {
							p { "Your role cannot create projects." }
						}
					}
				}))
			}
		}
	};
	let mut crumbs = crumbs(
		&ctx,
		Some((project.name.as_str(), project_url(ctx.team.id, project.id))),
	);
	crumbs.pop();
	crumbs.push(("Export", None));
	Ok(app_page(&ctx, &title, &crumbs, &body))
}

// ----- the team import

async fn import_page(State(_s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	if !ctx.perms.can(Action::Create, Resource::Project) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let base = format!("/teams/{}/import", ctx.team.id);
	let plan_post = act::submit(&format!("{base}/plan"));
	let body = html! {
		div class="ui-page-body" data-signals=(signals()) {
			(page_head(
				"Import projects",
				Some("Make new projects from a podkit.toml. A project whose slug already exists is not touched: open it and apply the file there."),
				None,
			))
			(Card::new()
				.flush()
				.title("Plan an import")
				.description("Nothing is made until you import.")
				.body(html! {
					form id="iac-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(plan_post) "data-indicator:_busy" {
						(form_fields("Not used for new projects. An import still removes the empty production environment a new project starts with, if the file has none."))
						(form_error())
						div class="flex justify-end" { (plan_button(icons::UPLOAD, "Planning\u{2026}")) }
					}
				}))
			(plan_view::empty())
			(apply_dialog(&format!("{base}/apply"), "this team"))
		}
	};
	Ok(app_page(
		&ctx,
		"Import projects",
		&crumbs(&ctx, None),
		&body,
	))
}

async fn import_plan(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let input = match sig.input() {
		Ok(input) => input,
		Err(e) => return error::action(&e),
	};
	match service::import_plan(&s, ctx.user.id, ctx.team.id, &input).await {
		Ok(plans) => {
			let apply = apply_button();
			sse::patch(&plan_view::projects(&plans, Some(&apply)))
				.and(sse::signals(&json!({ "_error": "" })))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn import_apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let input = match sig.input() {
		Ok(input) => input,
		Err(e) => return closing(sse::error(&error::message(&e))),
	};
	match service::import_apply(&s, ctx.user.id, ctx.team.id, &input).await {
		Ok(ImportOutcome::Done(done)) => {
			closing(sse::patch(&plan_view::imported(&done)).and(sse::toast("Import finished.")))
		}
		Ok(ImportOutcome::Refused(plans)) => {
			closing(sse::patch(&plan_view::projects(&plans, None)))
		}
		Err(e) => closing(sse::error(&error::message(&e))),
	}
}
