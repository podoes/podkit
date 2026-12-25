//! Secret providers (team settings): the table of Vault, `OpenBao` and Infisical servers the
//! team's variables may read from, one form that adds or (with `?edit=`) changes one, and the
//! suggestions the variable editors show while a `${{secret.…}}` reference is typed.
//!
//! The credential is write-only: the form posts it once, and no page, signal or response
//! carries it back.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input as TextInput, InputKind, PasswordField, SelectField};
use chadcn_components::icon as glyph;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::act;
use crate::components::{
	Confirm, code_block, empty_state, grid_main, icon, radio_card, radio_cards, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::external_resources::service as external;
use podkit_core::ids::{EnvironmentId, ProjectId, SecretProviderId, TeamId};
use podkit_core::secret_providers::service::{self, Input, View};
use podkit_core::secret_providers::{Assignment, Config, Kind};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/settings/secret-providers",
			get(page).post(create),
		)
		.route(
			"/teams/{team_id}/settings/secret-providers/test",
			post(test_draft),
		)
		.route(
			"/teams/{team_id}/settings/secret-providers/check",
			post(check),
		)
		.route(
			"/teams/{team_id}/settings/secret-providers/suggest",
			post(suggest),
		)
		.route(
			"/teams/{team_id}/settings/secret-providers/{id}",
			post(update),
		)
		.route(
			"/teams/{team_id}/settings/secret-providers/{id}/test",
			post(test),
		)
		.route(
			"/teams/{team_id}/settings/secret-providers/{id}/delete",
			post(remove),
		)
}

pub(crate) fn url(team: TeamId) -> String {
	format!("/teams/{team}/settings/secret-providers")
}

const DELETE_DIALOG: Id<'static> = Id::new("secret-delete");

/// A project of the team with its environments: what a provider can be assigned to.
type Places = Vec<(ProjectId, String, Vec<(EnvironmentId, String)>)>;

async fn places(s: &AppState, team: TeamId) -> Result<Places, ServerError> {
	let mut places = Places::new();
	for summary in podkit_core::projects::list_by_team(&s.db, team).await? {
		let project = summary.project;
		let environments = podkit_core::environments::list_by_project(&s.db, project.id)
			.await?
			.into_iter()
			.map(|e| (e.id, e.name))
			.collect();
		places.push((project.id, project.name, environments));
	}
	Ok(places)
}

/// The form's signals, filled from `edit` when one is being changed.
fn signals(places: &Places, edit: Option<&View>) -> Value {
	let blank = Config::default();
	let config = edit.map_or(&blank, |v| &v.config);
	let has = |project: ProjectId, environment: Option<EnvironmentId>| {
		edit.is_some_and(|v| {
			v.assignments.contains(&Assignment {
				project_id: project,
				environment_id: environment,
			})
		})
	};
	let mut used = serde_json::Map::new();
	for (project, _, environments) in places {
		used.insert(format!("p{project}"), json!(has(*project, None)));
		for (environment, _) in environments {
			used.insert(
				format!("e{environment}"),
				json!(has(*project, Some(*environment))),
			);
		}
	}
	json!({
		"name": edit.map_or("", |v| v.provider.name.as_str()),
		"kind": edit.map_or("vault", |v| v.provider.kind.as_str()),
		"url": config.url, "mount": config.mount, "prefix": config.prefix,
		"namespace": config.namespace, "role_id": config.role_id,
		"auth": if config.role_id.is_empty() && edit.is_some() { "token" } else { "approle" },
		"client_id": config.client_id, "project_id": config.project_id,
		"environment": config.environment, "path": config.path, "credential": "",
		"used": used, "ref_provider": "", "ref_text": "", "_error": "", "_note": "",
		"_busy": false, "_del_id": "", "_del_name": "",
	})
}

fn auth_label(view: &View) -> &'static str {
	match view.provider.kind {
		Kind::Infisical => "Machine identity",
		_ if view.config.role_id.is_empty() => "Token",
		_ => "AppRole",
	}
}

fn checked_mark(view: &View) -> Markup {
	html! {
		@if !view.has_credential {
			span class="text-warning" { "No stored credential" }
		} @else if let Some(failure) = &view.provider.check_failure {
			span class="text-destructive" { (failure) }
		} @else if view.provider.checked_at.is_some() {
			"OK"
		} @else {
			span class="text-muted-foreground" { "Not checked" }
		}
	}
}

fn rows(
	team: TeamId,
	views: &[View],
	used: &BTreeMap<String, usize>,
	can_update: bool,
	can_delete: bool,
) -> Vec<Vec<Markup>> {
	let base = url(team);
	views
		.iter()
		.map(|v| {
			let id = v.provider.id;
			let name = v.provider.name.as_str();
			let ask = format!(
				"$_del_id = {}; $_del_name = {}; el.commandForElement || document.getElementById('secret-delete').showModal()",
				js_string(&id.to_string()),
				js_string(name)
			);
			vec![
				html! { strong class="break-all" { (name) } },
				html! { (v.provider.kind.label()) },
				html! { span class="ui-mono break-all" { @if can_update { (v.config.url) } @else { "\u{2014}" } } },
				html! { (auth_label(v)) },
				checked_mark(v),
				html! {
					@let n = used.get(name).copied().unwrap_or(0);
					(n) @if n == 1 { " variable" } @else { " variables" }
					@if v.assignments.is_empty() { br; span class="text-warning" { "Not assigned: usable nowhere" } }
				},
				html! {
					div class="flex gap-1 justify-end" {
						@if can_update {
							(Button::new("Test")
								.variant(Variant::Ghost)
								.size(Size::Small)
								.attr("aria-label", format_args!("Test {name}"))
								.attr("data-on:click", format_args!("@post({})", js_string(&format!("{base}/{id}/test")))))
							// An icon-only link: `IconButton` is only a button.
							(Button::link("", &format!("{base}?edit={id}#secret-form"))
								.variant(Variant::Ghost)
								.class("cn-button-square")
								.trailing(icon("pencil"))
								.attr("aria-label", format_args!("Edit {name}")))
						}
						@if can_delete {
							(IconButton::new(Label(&format!("Delete {name}")), glyph::TRASH)
								.variant(Variant::Ghost)
								.opens(DELETE_DIALOG)
								.attr("data-on:click", &ask))
						}
					}
				},
			]
		})
		.collect()
}

fn text_field<'a>(label: &'a str, signal: &'a str, placeholder: &'a str) -> TextInput<'a> {
	TextInput::new(Label(label), signal)
		.autocomplete("off")
		.placeholder(placeholder)
		.class("font-mono")
		.attr("spellcheck", "false")
		.attr("data-bind", signal)
}

fn assignments(places: &Places) -> Markup {
	let check = |key: String, label: &str, id: String| {
		let signal = format!("used.{key}");
		Checkbox::new(Label(label), &signal)
			.id(&id)
			.attr("data-bind", &signal)
			.render()
	};
	html! {
		fieldset class="flex flex-col gap-2" {
			legend class="text-sm font-medium" { "Where it may be used" }
			p class="cn-help" { "A provider with nothing ticked here is usable nowhere." }
			@if places.is_empty() { p class="text-sm text-muted-foreground" { "The team has no project yet." } }
			@for (project, name, environments) in places {
				(check(format!("p{project}"), &format!("{name}: every environment"), format!("use-p{project}")))
				div class="flex flex-col gap-2 pl-6" "data-show"={ "!$used.p" (project) } {
					@for (environment, env) in environments {
						(check(format!("e{environment}"), &format!("{name}: {env} only"), format!("use-e{environment}")))
					}
				}
			}
		}
	}
}

/// The credential, under the name the chosen kind and sign-in give it. A label is plain
/// text, so there is one field for each, all bound to the same signal.
fn credential(edit: Option<&View>) -> Markup {
	// The one the form starts with, so nothing flashes before the scripts run.
	let first = match edit {
		Some(v) if v.provider.kind == Kind::Infisical => "credential-client",
		Some(v) if v.config.role_id.is_empty() => "credential-token",
		_ => "credential-secret",
	};
	let field = |id: &str, label: &str, shown: &str| {
		let mut field = PasswordField::new(Label(label), "credential")
			.id(id)
			.new_password()
			.class("font-mono")
			.attr("spellcheck", "false")
			.flag("data-bind:credential");
		if edit.is_some() {
			field = field.help("Leave empty to keep the stored one. It is removed when the address or the way to sign in changes.");
		}
		html! {
			div "data-show"=(shown) style=[(id != first).then_some("display: none")] { (field) }
		}
	};
	html! {
		(field("credential-client", "Client secret", "$kind == 'infisical'"))
		(field("credential-secret", "Secret ID", "$kind != 'infisical' && $auth == 'approle'"))
		(field("credential-token", "Token", "$kind != 'infisical' && $auth != 'approle'"))
	}
}

fn form(team: TeamId, places: &Places, edit: Option<&View>) -> Markup {
	let base = url(team);
	let target = edit.map_or_else(|| base.clone(), |v| format!("{base}/{}", v.provider.id));
	let save = format!("evt.preventDefault(); @post({})", js_string(&target));
	let test = format!("@post({})", js_string(&format!("{base}/test")));
	let title = edit.map_or_else(
		|| "New provider".to_owned(),
		|v| format!("Edit {}", v.provider.name),
	);
	let body = html! {
		// `method="post"` keeps the credential out of the address bar if the form is sent
		// before the scripts run.
		form id="secret-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
			(TextInput::new(Label("Name"), "name")
				.placeholder("vault")
				.autocomplete("off")
				.required()
				.help("References are written with it: letters, digits, _ and -.")
				.attr("maxlength", 60)
				.attr("pattern", "[A-Za-z0-9_-]+")
				.flag("data-bind:name"))
			(radio_cards("Kind", &html! {
				(radio_card("kind", "vault", "Vault", Some("KV v2, AppRole or token."), false, Some("kind")))
				(radio_card("kind", "openbao", "OpenBao", Some("Same API as Vault."), false, Some("kind")))
				(radio_card("kind", "infisical", "Infisical", Some("Machine identity."), false, Some("kind")))
			}))
			(TextInput::new(Label("Address"), "url")
				.kind(InputKind::Url)
				.autocomplete("off")
				.placeholder("https://vault.lan:8200")
				.help(html! { span "data-show"="$kind == 'infisical'" style="display: none" { "Empty for Infisical Cloud." } })
				.class("font-mono")
				.attr("spellcheck", "false")
				.flag("data-bind:url"))
			div class="flex flex-col gap-4" "data-show"="$kind != 'infisical'" {
				(SelectField::new(Label("Sign in with"), "auth")
					.option("approle", "AppRole")
					.option("token", "Token")
					.flag("data-bind:auth"))
				div "data-show"="$auth == 'approle'" { (text_field("Role ID", "role_id", "")) }
				div class="ui-pair" {
					(text_field("Mount", "mount", "secret"))
					(text_field("Prefix", "prefix", "podkit"))
				}
				(text_field("Namespace", "namespace", ""))
			}
			div class="flex flex-col gap-4" "data-show"="$kind == 'infisical'" style="display: none" {
				div class="ui-pair" {
					(text_field("Client ID", "client_id", ""))
					(text_field("Project ID", "project_id", ""))
				}
				div class="ui-pair" {
					(text_field("Environment", "environment", "prod"))
					(text_field("Folder", "path", "/"))
				}
			}
			(credential(edit))
			(assignments(places))
			(form_error())
			p class="text-sm" role="status" "data-show"="$_note" "data-text"="$_note" style="display: none" {}
			div class="ui-actions justify-end" {
				@if edit.is_some() {
					(Button::link("Cancel", &base))
				}
				(Button::new("Test")
					.attr("data-on:click", &test)
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", "$_busy"))
				(Button::new(if edit.is_some() { "Save changes" } else { "Add provider" })
					.variant(Variant::Primary)
					.submit()
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", "$_busy"))
			}
		}
	};
	Card::new().title(&title).body(body).render()
}

fn reference_card(team: TeamId, views: &[View]) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/check", url(team)))
	);
	let ids: Vec<String> = views.iter().map(|v| v.provider.id.to_string()).collect();
	let provider = ids.iter().zip(views).fold(
		SelectField::new(Label("Provider"), "ref_provider").option("", "Pick a provider"),
		|select, (id, v)| select.option(id, &v.provider.name),
	);
	let body = html! {
		form class="flex flex-col gap-3" method="post" "data-on:submit"=(post) {
			(provider.required().flag("data-bind:ref_provider"))
			(text_field("Reference", "ref_text", "payments/stripe:key"))
			div class="ui-actions justify-end" {
				(Button::new("Check").submit())
			}
			p id="secret-check" role="status" {}
		}
	};
	Card::new()
		.title("Check a reference")
		.description("Says whether the secret is there. The value is never shown.")
		.body(body)
		.render()
}

fn how_to_use() -> Markup {
	Card::new()
		.title("How to use it")
		.body(html! {
			p class="text-sm text-muted-foreground" { "In any variable:" }
			(code_block("secret references", "${{secret.vault.payments/stripe:key}}\n${{secret.infisical.SMTP_PASSWORD}}"))
			p class="cn-help" {
				"Vault and OpenBao: path:field, or path:field@3 for one version. Infisical: NAME or folder/NAME. A secret is fetched at deploy. If it changes later, the app's Variables tab says the deployed value is out of date."
			}
		})
		.render()
}

fn delete_dialog(team: TeamId) -> Markup {
	Confirm::new(
		DELETE_DIALOG.as_str(),
		"Delete this secret provider?",
		"Delete provider",
		act::post_row(&url(team), "_del_id", "delete"),
	)
	.description("Variables that reference it fail at their next deploy.")
	.body(html! { p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" } })
	.render()
}

#[derive(Deserialize)]
struct Edit {
	edit: Option<i64>,
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<Edit>,
) -> Result<Markup, Response> {
	let team = ctx.team.id;
	let fail = |e| error::page(&ctx, &e);
	let views = service::list(&s, ctx.user.id, team).await.map_err(fail)?;
	let used = service::usage(&s, ctx.user.id, team).await.map_err(fail)?;
	let can_create = ctx.perms.can(Action::Create, Resource::SecretProvider);
	let can_update = ctx.perms.can(Action::Update, Resource::SecretProvider);
	let can_delete = ctx.perms.can(Action::Delete, Resource::SecretProvider);
	let edit = views
		.iter()
		.find(|v| can_update && q.edit == Some(v.provider.id.0));
	let places = if can_create || can_update {
		places(&s, team).await.map_err(fail)?
	} else {
		Places::new()
	};

	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals(&places, edit).to_string()) {
			(Card::new().title("Providers").body(html! {
				@if views.is_empty() {
					(empty_state(
						"key-round",
						"No secret providers yet.",
						Some(if can_create { "Add one, assign it to a project, then reference its secrets from any variable." } else { "Ask an owner or admin of the team to add one." }),
						None,
					))
				} @else {
					(table(
						"secret-table",
						"Secret providers",
						&["Provider", "Kind", "Address", "Auth", "Check", "Used by", ""],
						&rows(team, &views, &used, can_update, can_delete),
					))
				}
			}))
			(grid_main(&html! {
				@if edit.is_some() || can_create { (form(team, &places, edit)) }
				div class="flex flex-col gap-6" {
					(how_to_use())
					@if can_update && !views.is_empty() { (reference_card(team, &views)) }
				}
			}))
			@if can_delete { (delete_dialog(team)) }
		}
	};
	let add = Button::link("Add provider", &format!("{}#secret-form", url(team)))
		.variant(Variant::Primary)
		.icon(glyph::PLUS)
		.render();
	let (title, lede) = head(&ctx);
	Ok(app_page(
		&ctx,
		title,
		&settings_crumbs(&ctx, title),
		&settings_body_with(title, &lede, can_create.then_some(&add), &content),
	))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Form {
	name: String,
	kind: String,
	url: String,
	mount: String,
	prefix: String,
	namespace: String,
	auth: String,
	role_id: String,
	client_id: String,
	project_id: String,
	environment: String,
	path: String,
	credential: String,
	used: BTreeMap<String, bool>,
}

impl Form {
	async fn input(self, s: &AppState, team: TeamId) -> Result<Input, ServerError> {
		let kind = match self.kind.as_str() {
			"vault" => Kind::Vault,
			"openbao" => Kind::Openbao,
			"infisical" => Kind::Infisical,
			_ => {
				return Err(ServerError::Validation(
					"pick a kind of provider".to_owned(),
				));
			}
		};
		let ticked = |key: String| self.used.get(&key) == Some(&true);
		let mut assignments = Vec::new();
		for (project, _, environments) in places(s, team).await? {
			if ticked(format!("p{project}")) {
				assignments.push(Assignment {
					project_id: project,
					environment_id: None,
				});
				continue;
			}
			assignments.extend(
				environments
					.into_iter()
					.filter(|(e, _)| ticked(format!("e{e}")))
					.map(|(e, _)| Assignment {
						project_id: project,
						environment_id: Some(e),
					}),
			);
		}
		let role_id = if self.auth == "token" {
			String::new()
		} else {
			self.role_id
		};
		Ok(Input {
			name: self.name,
			kind,
			config: Config {
				url: self.url,
				mount: self.mount,
				prefix: self.prefix,
				namespace: self.namespace,
				role_id,
				client_id: self.client_id,
				project_id: self.project_id,
				environment: self.environment,
				path: self.path,
				credential: Some(self.credential).filter(|c| !c.is_empty()),
			},
			assignments,
		})
	}
}

fn note(text: &str) -> Response {
	sse::signals(&json!({ "_note": text, "_error": "" })).into_response()
}

/// Back to the list, or the form's line saying the saved provider did not pass its test.
fn saved(team: TeamId, done: &service::Saved) -> Response {
	match done.test {
		Ok(()) => sse::redirect(&url(team)).into_response(),
		Err(failure) => sse::error(&format!(
			"Saved, but the connection test failed: {failure}."
		))
		.into_response(),
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(form): ReadSignals<Form>,
) -> Response {
	let team = ctx.team.id;
	let result =
		async { service::create(&s, ctx.user.id, team, form.input(&s, team).await?).await };
	match result.await {
		Ok(done) => saved(team, &done),
		Err(e) => error::action(&e),
	}
}

async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, SecretProviderId)>,
	ReadSignals(form): ReadSignals<Form>,
) -> Response {
	let team = ctx.team.id;
	let result =
		async { service::update(&s, ctx.user.id, team, id, form.input(&s, team).await?).await };
	match result.await {
		Ok(done) => saved(team, &done),
		Err(e) => error::action(&e),
	}
}

async fn test_draft(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(form): ReadSignals<Form>,
) -> Response {
	let team = ctx.team.id;
	let result =
		async { service::test_draft(&s, ctx.user.id, team, &form.input(&s, team).await?).await };
	match result.await {
		Ok(Ok(())) => note("The connection works."),
		Ok(Err(failure)) => note(&format!("The test failed: {failure}.")),
		Err(e) => error::action(&e),
	}
}

async fn test(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, SecretProviderId)>,
) -> Response {
	match service::test(&s, ctx.user.id, ctx.team.id, id, None).await {
		// The table shows what came of it.
		Ok(_) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CheckForm {
	ref_provider: String,
	ref_text: String,
}

async fn check(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(form): ReadSignals<CheckForm>,
) -> Response {
	let Ok(id) = form.ref_provider.parse() else {
		return error::action(&ServerError::Validation("Pick a provider.".to_owned()));
	};
	let id = SecretProviderId(id);
	let found = service::test(&s, ctx.user.id, ctx.team.id, id, Some(&form.ref_text)).await;
	match found {
		Ok(found) => sse::patch(&html! {
			p id="secret-check" role="status" {
				@match found {
					Ok(()) => { "Found." }
					Err(failure) => { "Not found: " (failure) "." }
				}
			}
		})
		.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, SecretProviderId)>,
) -> Response {
	match service::remove(&s, ctx.user.id, ctx.team.id, id).await {
		Ok(_) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

/// Where the suggestions for the textarea `#{input}`, bound to the signal `signal`, appear,
/// and the attribute that textarea asks for them with. `place` is the project and environment
/// of the resource, when the variable has one.
pub(crate) fn suggestions(
	team: TeamId,
	input: &str,
	signal: &str,
	place: Option<(ProjectId, EnvironmentId)>,
) -> (String, Markup) {
	let mut query = format!("signal={signal}&input={input}");
	if let Some((project, environment)) = place {
		query = format!("{query}&project={project}&environment={environment}");
	}
	// Only while a reference is open, so typing an ordinary value asks nothing.
	let ask = format!(
		"${signal}.lastIndexOf('{{{{') > ${signal}.lastIndexOf('}}}}') && @post({})",
		js_string(&format!("{}/suggest?{query}", url(team)))
	);
	let slot = html! {
		div "data-show"=(format!("${signal}.lastIndexOf('{{{{') > ${signal}.lastIndexOf('}}}}')")) style="display: none" {
			ul id={ (input) "-suggest" } class="flex flex-wrap gap-1" aria-label="Reference suggestions" {}
		}
	};
	(ask, slot)
}

#[derive(Deserialize)]
struct SuggestQuery {
	signal: String,
	input: String,
	project: Option<i64>,
	environment: Option<i64>,
}

/// The completions of an open reference `typed` (what follows the last `{{`): the label and
/// what replaces `typed`.
async fn completions(
	s: &AppState,
	ctx: &TeamCtx,
	typed: &str,
	place: Option<(ProjectId, EnvironmentId)>,
) -> Result<Vec<(String, String)>, ServerError> {
	let typed = typed.trim_start();
	let (user, team) = (ctx.user.id, ctx.team.id);
	// An external resource is of one environment, so only an editor with a place offers it.
	if let (Some(rest), Some((project, environment))) = (typed.strip_prefix("ext."), place) {
		return Ok(
			external::list_in_project(s, user, team, project, Some(environment))
				.await?
				.iter()
				.flat_map(|x| {
					let name = &x.resource.name;
					x.variables.iter().map(move |v| (name, &v.key))
				})
				.map(|(name, key)| format!("{name}.{key}"))
				.filter(|found| found.starts_with(rest))
				.take(20)
				.map(|found| {
					let text = format!("ext.{found}}}}}");
					(found, text)
				})
				.collect(),
		);
	}
	let Some(rest) = typed.strip_prefix("secret.") else {
		return Ok(["secret.", "ext."]
			.into_iter()
			.filter(|scope| (place.is_some() || *scope != "ext.") && scope.starts_with(typed))
			.map(|scope| (scope.to_owned(), scope.to_owned()))
			.collect());
	};
	let Some((provider, path)) = rest.split_once('.') else {
		return Ok(service::usable(s, user, team, place)
			.await?
			.into_iter()
			.filter(|name| name.starts_with(rest))
			.map(|name| (name.clone(), format!("secret.{name}.")))
			.collect());
	};
	if !service::usable(s, user, team, place)
		.await?
		.iter()
		.any(|name| name == provider)
	{
		return Ok(Vec::new());
	}
	let (dir, start) = path.rsplit_once('/').map_or(("", path), |(d, n)| (d, n));
	let vault = podkit_core::secret_providers::service::list(s, user, team)
		.await?
		.iter()
		.any(|v| v.provider.name == provider && v.provider.kind != Kind::Infisical);
	let prefix = if dir.is_empty() {
		String::new()
	} else {
		format!("{dir}/")
	};
	Ok(service::names(s, user, team, provider, dir)
		.await?
		.into_iter()
		.filter(|name| name.starts_with(start))
		.take(20)
		.map(|name| {
			// A folder is opened further; a Vault secret still needs its field.
			let end = match (name.ends_with('/'), vault) {
				(true, _) => "",
				(false, true) => ":",
				(false, false) => "}}",
			};
			let text = format!("secret.{provider}.{prefix}{name}{end}");
			(format!("{prefix}{name}"), text)
		})
		.collect())
}

async fn suggest(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<SuggestQuery>,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	// Both names end up in expressions: only the editors' own.
	let plain = |name: &str| {
		!name.is_empty()
			&& name
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
	};
	if !plain(&q.signal) || !plain(&q.input) {
		return error::action(&ServerError::NotFound);
	}
	let typed = sent[&q.signal]
		.as_str()
		.and_then(|value| value.rsplit_once("{{"))
		.map(|(_, typed)| typed)
		.filter(|typed| !typed.contains("}}"));
	let place = q
		.project
		.zip(q.environment)
		.map(|(p, e)| (ProjectId(p), EnvironmentId(e)));
	let found = match typed {
		// Someone without the right to see providers gets none, without an error.
		Some(typed) => completions(&s, &ctx, typed, place)
			.await
			.unwrap_or_default(),
		None => Vec::new(),
	};
	let (signal, input) = (&q.signal, &q.input);
	sse::patch(&html! {
		ul id={ (input) "-suggest" } class="flex flex-wrap gap-1" aria-label="Reference suggestions" {
			@for (label, text) in &found {
				li {
					(Button::new(label)
						.size(Size::Small)
						.attr("data-on:click", format_args!(
							"${signal} = ${signal}.slice(0, ${signal}.lastIndexOf('{{{{') + 2) + {}; const t = document.getElementById('{input}'); t.focus(); t.value = ${signal}; t.dispatchEvent(new Event('input', {{bubbles: true}}))",
							js_string(text)
						)))
				}
			}
		}
	})
	.into_response()
}

#[cfg(test)]
mod tests;
