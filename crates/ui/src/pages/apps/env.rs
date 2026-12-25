//! The Variables page: variable names, never values.
//!
//! Variables take effect on the next deploy, so every change shows the same "Saved" banner
//! with a Redeploy button. Values are write-only: the forms send them, and nothing here (HTML,
//! signal patch or SSE event) ever carries one back. The list shows each key, its scope and
//! whether the running containers have the stored value, which is compared by name.

use std::collections::{BTreeMap, HashSet};

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{AppPath, Tab, app_url, close_dialog, closer, load, page, saved_slot};
use crate::components::{
	BannerKind, INPUT, LABEL, MENU_ITEM, MENU_ITEM_DANGER, Size, TEXTAREA, Tone, Variant, badge,
	button_class, card, card_section, dialog, dialog_cancel, dialog_open_button, dropdown_menu,
	empty_state, icon, later_notice, link_button, notice, soon_tag, table,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::settings::secret_providers;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments::diff::{self, DeployDiff};
use podkit_core::env_vars::service::{self as env_vars, BulkReport, EnvVarKey};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, EnvVarId, EnvironmentId, ProjectId, TeamId};
use podkit_core::previews::service as previews;
use podkit_core::secret_providers::drift;
use podkit_core::shared_env;
use podkit_core::shared_env::service::Inherited;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env",
			get(env_page).post(env_set),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env/secrets",
			post(secrets_check),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env/secrets/redeploy/{on}",
			post(secrets_redeploy),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env/bulk",
			post(env_bulk),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env/{env_var_id}/preview/{on}",
			post(env_preview),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env/{env_var_id}/convert",
			post(env_convert),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/env/{env_var_id}/delete",
			post(env_remove),
		)
}

const ROW: &str = "ui-card-row";

/// The add dialog's id.
const ADD: &str = "env-add";

/// What the rows say besides their name: which variables previews may read, and which hold a
/// copy of a database's connection string; and what this reader may change of that.
struct Marks {
	available: HashSet<String>,
	can_mark: bool,
	/// Variable to the database whose connection string it holds.
	copies: BTreeMap<String, String>,
	can_convert: bool,
}

impl Marks {
	/// Empty (nothing marked, no buttons) when the reader may not see the setting.
	async fn load(s: &AppState, ctx: &TeamCtx, project: ProjectId, app: ApplicationId) -> Self {
		Self {
			available: previews::available_keys(s, ctx.user.id, ctx.team.id, project, app)
				.await
				.unwrap_or_default(),
			can_mark: ctx.perms.can(Action::Update, Resource::Application),
			copies: env_vars::copies(s, ctx.user.id, ctx.team.id, project, app)
				.await
				.unwrap_or_default(),
			can_convert: ctx.perms.can(Action::Create, Resource::EnvVar)
				&& ctx.perms.can(Action::Update, Resource::Database),
		}
	}
}

/// A row's menu: offer the variable to previews or withhold it, and delete it.
fn row_menu(base: &str, var: &EnvVarKey, on: bool, can_mark: bool, can_delete: bool) -> Markup {
	if !can_mark && !can_delete {
		return html! {};
	}
	let post = |path: &str| {
		format!(
			"@post({})",
			js_string(&format!("{base}/env/{}/{path}", var.id))
		)
	};
	dropdown_menu(
		&format!("env-menu-{}", var.id),
		&button_class(Variant::Ghost, Size::Icon),
		&format!("Actions for {}", var.key),
		&icon("ellipsis"),
		&html! {
			@if can_mark {
				button type="button" class=(MENU_ITEM) "data-on:click"=(post(if on { "preview/off" } else { "preview/on" })) {
					@if on { "Withhold from previews" } @else { "Allow in previews" }
				}
			}
			@if can_delete {
				button type="button" class=(MENU_ITEM_DANGER) "data-on:click"=(post("delete")) {
					(icon("trash-2")) "Delete"
				}
			}
		},
	)
}

/// How the deployed containers compare with the stored variables, by name. `None` before a
/// first successful deploy or when the comparison cannot be made, which leaves the column blank
/// rather than guessing.
async fn deployed(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Option<DeployDiff> {
	diff::get(s, ctx.user.id, ctx.team.id, project, app)
		.await
		.ok()
		.filter(|d| d.previous.is_some() && d.env.is_some())
}

/// Whether the running containers have this variable's stored value.
fn deployed_mark(deployed: Option<&DeployDiff>, key: &str) -> Markup {
	let Some(env) = deployed.and_then(|d| d.env.as_ref()) else {
		return html! { span class="text-muted-foreground" { "\u{2014}" } };
	};
	if env.changed.iter().any(|k| k == key) {
		badge(Tone::Warning, "Changed since deploy")
	} else if env.added.iter().any(|k| k == key) {
		badge(Tone::Warning, "Not deployed yet")
	} else {
		badge(Tone::Neutral, "Current")
	}
}

/// What the running containers no longer match. Empty, but present for patches, when they do.
fn attention(ctx: &TeamCtx, base: &str, deployed: Option<&DeployDiff>) -> Markup {
	let env = deployed.and_then(|d| d.env.as_ref());
	let lines: Vec<(&str, &Vec<String>)> = env.map_or_else(Vec::new, |env| {
		[
			(
				"changed since the last deploy, so the running container has the old value",
				&env.changed,
			),
			(
				"new since the last deploy, so the running container does not have it",
				&env.added,
			),
			(
				"removed since the last deploy, so the running container still has it",
				&env.removed,
			),
		]
		.into_iter()
		.filter(|(_, names)| !names.is_empty())
		.collect()
	});
	let redeploy = format!("@post({})", js_string(&format!("{base}/deploy")));
	html! {
		div id="env-attention" {
			@if !lines.is_empty() {
				section class="ui-box" aria-labelledby="attention-title" {
					div class="ui-box-head" {
						h2 id="attention-title" class="ui-box-title" { "Needs attention" }
						@if ctx.perms.can(Action::Create, Resource::Deployment) {
							button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(redeploy) { "Redeploy" }
						}
					}
					@for (why, names) in &lines {
						(notice(BannerKind::Warning, &html! {
							@for (i, name) in names.iter().enumerate() {
								@if i > 0 { ", " }
								code { (name) }
							}
							": " (why) "."
						}, None))
					}
				}
			}
		}
	}
}

/// Whether the secrets the running containers were given are still the providers'. Empty when
/// the deployment read none.
fn secrets_box(ctx: &TeamCtx, base: &str, status: &drift::Status) -> Markup {
	let redeploy = format!("@post({})", js_string(&format!("{base}/deploy")));
	let again = format!("@post({})", js_string(&format!("{base}/env/secrets")));
	let auto = format!(
		"@post({} + (el.checked ? 'on' : 'off'))",
		js_string(&format!("{base}/env/secrets/redeploy/"))
	);
	let can_deploy = ctx.perms.can(Action::Create, Resource::Deployment);
	html! {
		div id="env-secrets" {
			@if !status.references.is_empty() {
				section class="ui-box" aria-labelledby="secrets-title" {
					div class="ui-box-head" {
						h2 id="secrets-title" class="ui-box-title" { "Secrets from providers" }
						div class="flex gap-1" {
							button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(again)
								"data-indicator:_checking" "data-attr:disabled"="$_checking" { "Check" }
							@if can_deploy && !status.changed.is_empty() {
								button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(redeploy) { "Redeploy" }
							}
						}
					}
					div role="status" {
						@if !status.changed.is_empty() {
							(notice(BannerKind::Warning, &html! {
								"A secret changed since this deploy: "
								@for (i, name) in status.changed.iter().enumerate() {
									@if i > 0 { ", " }
									code class="break-all" { (name) }
								}
								"."
							}, None))
						}
						@for failure in &status.failed {
							(notice(BannerKind::Warning, &html! { "Could not check " span class="break-all" { (failure) } "." }, None))
						}
						p class="text-sm text-muted-foreground" {
							(status.references.len()) @if status.references.len() == 1 { " reference" } @else { " references" }
							" in the running deployment. "
							@if status.checked_at.is_none() { "Not checked yet." }
							@else if status.changed.is_empty() && status.failed.is_empty() { "All current." }
						}
					}
					@if can_deploy {
						div class="ui-check-row" {
							input id="secrets-redeploy" type="checkbox" switch role="switch" class="cn-switch"
								checked[status.redeploy] "data-on:change"=(auto);
							label for="secrets-redeploy" { "Redeploy when a referenced secret changes" }
						}
					}
				}
			}
		}
	}
}

fn secrets_patch(
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	found: Result<drift::Status, ServerError>,
) -> Response {
	match found {
		Ok(status) => {
			let base = app_url(ctx.team.id, project, app);
			sse::patch(&secrets_box(ctx, &base, &status)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

/// The page asks after it has loaded, so a slow provider does not hold it up.
async fn secrets_check(State(s): State<AppState>, ctx: TeamCtx, path: AppPath) -> Response {
	let Path((_, project, app)) = path;
	let found = drift::check(&s, ctx.user.id, ctx.team.id, project, app).await;
	secrets_patch(&ctx, project, app, found)
}

async fn secrets_redeploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, on)): Path<(TeamId, ProjectId, ApplicationId, String)>,
) -> Response {
	let found = async {
		drift::set_redeploy(&s, ctx.user.id, ctx.team.id, project, app, on == "on").await?;
		drift::status(&s, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	secrets_patch(&ctx, project, app, found)
}

/// What a value can refer to; applications are still to come.
fn references() -> Markup {
	let now = [
		("${{shared.<NAME>}}", "a shared variable"),
		(
			"${{db.<name>.url}}",
			"the connection string of a database of this environment",
		),
		(
			"${{db.<name>.host}}",
			"its private address; also .port, .user, .password and .name",
		),
		(
			"${{ext.<name>.<KEY>}}",
			"a variable of an external resource of this environment",
		),
		(
			"${{secret.<provider>.<ref>}}",
			"a value from a secret provider of the team",
		),
	];
	let later = [("${{app.<name>.url}}", "another application's private URL")];
	html! {
		section class="ui-box" aria-labelledby="references-title" {
			h2 id="references-title" class="ui-box-title" { "What you can reference" }
			p class="text-sm text-muted-foreground" { "A reference in a value is replaced at each deploy." }
			(reference_list(&now))
			(later_notice("Variables will also be able to point at other applications.", Some(&html! { "paste the value itself, or set it once as a shared variable." })))
			(reference_list(&later))
		}
	}
}

fn reference_list(kinds: &[(&str, &str)]) -> Markup {
	html! {
		dl class="ui-env-refs" {
			@for (syntax, what) in kinds {
				div {
					dt { code { (syntax) } }
					dd { (what) }
				}
			}
		}
	}
}

fn env_list(
	base: &str,
	keys: &[EnvVarKey],
	can_delete: bool,
	marks: &Marks,
	deployed: Option<&DeployDiff>,
) -> Markup {
	let rows: Vec<Vec<Markup>> = keys
		.iter()
		.map(|var| {
			let on = marks.available.contains(&var.key);
			vec![
				name_cell(base, var, marks),
				html! {
					span aria-hidden="true" { "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}" }
					span class="sr-only" { "Value hidden" }
				},
				html! {
					(badge(Tone::Neutral, "Runtime"))
					@if on { " " (badge(Tone::Neutral, "In previews")) }
				},
				deployed_mark(deployed, &var.key),
				row_menu(base, var, on, marks.can_mark, can_delete),
			]
		})
		.collect();
	html! {
		div id="env-list" {
			@if keys.is_empty() {
				(empty_state(
					"key-round",
					"No environment variables yet.",
					Some("Add the settings and secrets your application reads at start. Values are encrypted and never shown again."),
					None,
				))
			} @else {
				div class="ui-card-table" {
					(table("env-table", "Variables of this application", &["Name", "Value", "Scope", "Deployed value", ""], &rows))
				}
			}
		}
	}
}

/// The name, and for a literal copy of a connection string whose it is, with the way to a
/// reference.
fn name_cell(base: &str, var: &EnvVarKey, marks: &Marks) -> Markup {
	let convert = format!(
		"@post({})",
		js_string(&format!("{base}/env/{}/convert", var.id))
	);
	html! {
		code class="font-mono break-all" { (var.key) }
		@if let Some(database) = marks.copies.get(&var.key) {
			div class="flex flex-wrap items-center gap-2" {
				span class="text-xs text-muted-foreground break-all" { "copy of " (database) }
				@if marks.can_convert {
					button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(convert)
						aria-label={ "Convert " (var.key) " to a reference to " (database) } { "Convert" }
				}
			}
		}
	}
}

/// The variables this application inherits from its team, project and environment: name,
/// where each comes from and whether the application's own variable replaces it. Never values.
fn inherited_card(inherited: &[Inherited]) -> Markup {
	html! {
		(card(&html! {
			(card_section(
				"Inherited variables",
				Some("Set once for the team, project or environment. A variable of the same name set here wins."),
				None,
			))
			div class="ui-card-list" {
				div id="inherited-list" {
					@if inherited.is_empty() {
						(empty_state("layers", "Nothing inherited.", Some("Shared variables set for the team, project or environment show up here."), None))
					} @else {
						ul class="ui-card-rows" aria-label="Inherited variables" {
							@for var in inherited {
								li class=(ROW) {
									div class="flex min-w-0 flex-col" {
										code class="font-mono text-sm font-medium break-all" { (var.key) }
										span class="text-xs text-muted-foreground" { "Value hidden" }
									}
									div class="ui-inherited-end" {
										(badge(Tone::Neutral, var.level.label()))
										@if var.overridden { (badge(Tone::Warning, "Overridden here")) }
									}
								}
							}
						}
					}
				}
			}
		}))
	}
}

fn bulk_report(report: Option<&BulkReport>) -> Markup {
	html! {
		div id="bulk-result" {
			@if let Some(report) = report {
				div class="flex flex-col gap-1 text-sm" role="status" {
					p {
						"Saved " (report.saved) @if report.saved == 1 { " variable." } @else { " variables." }
					}
					@if !report.errors.is_empty() {
						p class="text-destructive" { "These lines were skipped. Fix them and paste again:" }
						ul class="list-disc pl-5 text-destructive" {
							@for e in &report.errors {
								li { "Line " (e.line) ": " (e.message) "." }
							}
						}
					}
				}
			}
		}
	}
}

fn bulk_dialog(base: &str) -> Markup {
	let post = format!("@post({})", js_string(&format!("{base}/env/bulk")));
	dialog(
		"env-bulk",
		"Edit as .env",
		Some(
			"One KEY=VALUE per line. Blank lines and lines starting with # are ignored. Lines that don't parse are skipped and reported by number.",
		),
		&html! {
			div class="flex flex-col gap-4" {
				(closer("env-bulk"))
				textarea class={ (TEXTAREA) " min-h-56" } rows="10" autocomplete="off" spellcheck="false" autofocus
					aria-label="Contents of a .env file" placeholder="KEY=value" "data-bind:env_bulk" {}
				p class="text-sm text-destructive" role="alert" "data-show"="$_bulk_error" "data-text"="$_bulk_error" style="display: none" {}
				(bulk_report(None))
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(button_class(Variant::Default, Size::Md)) "data-on:click"=(post)
				"data-indicator:_bulk_busy" "data-attr:disabled"="$_bulk_busy" { "Import variables" }
		},
	)
}

/// The list and what needs attention, as they are after a change.
async fn patched(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	base: &str,
	keys: &[EnvVarKey],
	can_delete: bool,
) -> sse::Events {
	let marks = Marks::load(s, ctx, project, app).await;
	let deployed = deployed(s, ctx, project, app).await;
	sse::patch(&env_list(base, keys, can_delete, &marks, deployed.as_ref()))
		.and(sse::patch(&attention(ctx, base, deployed.as_ref())))
}

async fn env_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	let (project, app) = load(&s, &ctx, project, app).await?;
	let keys = env_vars::list(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let inherited =
		shared_env::service::inherited(&s, ctx.user.id, ctx.team.id, project.id, app.id)
			.await
			.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let can_create = ctx.perms.can(Action::Create, Resource::EnvVar);
	let can_delete = ctx.perms.can(Action::Delete, Resource::EnvVar);
	let marks = Marks::load(&s, &ctx, project.id, app.id).await;
	let deployed = deployed(&s, &ctx, project.id, app.id).await;

	let shared = format!("/teams/{}/settings/shared-variables", ctx.team.id);
	// What the last check found; the page asks for a new one once it has loaded.
	let drift = drift::status(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.unwrap_or_default();
	let check = format!("@post({})", js_string(&format!("{base}/env/secrets")));
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(json!({
			"env_key": "", "env_value": "", "env_bulk": "", "_error": "", "_bulk_error": "", "_bulk_busy": false,
		}).to_string()) {
			div class="ui-page-actions" {
				@if can_create {
					(dialog_open_button(ADD, &button_class(Variant::Default, Size::Md), &html! { (icon("plus")) "Add variable" }))
					(dialog_open_button("env-bulk", &button_class(Variant::Outline, Size::Md), &html! { (icon("file-text")) "Edit as .env" }))
				}
				(link_button(Variant::Outline, Size::Md, &shared, &html! { (icon("layers")) "Shared variables" }))
				// Values are write-only in this version, so there is nothing to reveal yet.
				label class="ui-env-reveal" {
					input type="checkbox" class="cn-checkbox" disabled;
					"Reveal values " (soon_tag())
				}
			}
			(saved_slot(&ctx, &base, false))
			@if !drift.references.is_empty() { div "data-init"=(check) {} }
			(secrets_box(&ctx, &base, &drift))
			(card(&html! {
				(card_section(
					"Variables",
					Some("Values are encrypted and never shown again. Setting a name that exists replaces its value."),
					None,
				))
				div class="ui-card-list" {
					div class="ui-card-slot" { (form_error()) }
					(env_list(&base, &keys, can_delete, &marks, deployed.as_ref()))
				}
			}))
			div class="ui-env-pair" {
				(references())
				(attention(&ctx, &base, deployed.as_ref()))
			}
			(inherited_card(&inherited))
			@if can_create {
				(add_dialog(&base, ctx.team.id, (project.id, app.environment_id)))
				(bulk_dialog(&base))
			}
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Env, &content).await)
}

fn add_dialog(base: &str, team: TeamId, place: (ProjectId, EnvironmentId)) -> Markup {
	let (suggest, suggestions) =
		secret_providers::suggestions(team, "env-value", "env_value", Some(place));
	let set = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/env"))
	);
	dialog(
		ADD,
		"Add or update a variable",
		None,
		&html! {
			form id="env-add-form" class="flex flex-col gap-4" "data-on:submit"=(set) {
				(closer(ADD))
				label class=(LABEL) {
					"Name"
					input class={ (INPUT) " font-mono" } type="text" required autofocus maxlength="255" placeholder="DATABASE_URL" autocomplete="off" spellcheck="false" "data-bind:env_key";
				}
				label class=(LABEL) {
					"Value"
					textarea id="env-value" class=(TEXTAREA) rows="3" autocomplete="off" spellcheck="false"
						"data-bind:env_value" "data-on:input__debounce.300ms"=(suggest) {}
				}
				(suggestions)
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="env-add-form" class=(button_class(Variant::Default, Size::Md))
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Save variable" }
		},
	)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EnvSignals {
	env_key: String,
	env_value: String,
}

async fn env_set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<EnvSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		env_vars::upsert(
			&s,
			ctx.user.id,
			ctx.team.id,
			project,
			app,
			sig.env_key.trim(),
			&sig.env_value,
		)
		.await?;
		env_vars::list(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(keys) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::EnvVar);
			patched(&s, &ctx, project, app, &base, &keys, can_delete)
				.await
				.and(sse::patch(&saved_slot(&ctx, &base, true)))
				.and(close_dialog(ADD))
				.and(sse::signals(
					&json!({ "env_key": "", "env_value": "", "_error": "" }),
				))
				.and(sse::toast("Variable saved"))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BulkSignals {
	env_bulk: String,
}

async fn env_bulk(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<BulkSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		let report =
			env_vars::bulk_set(&s, ctx.user.id, ctx.team.id, project, app, &sig.env_bulk).await?;
		let keys = env_vars::list(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
		Ok::<_, ServerError>((report, keys))
	}
	.await;
	match result {
		Ok((report, keys)) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::EnvVar);
			let mut events = sse::patch(&bulk_report(Some(&report)))
				.and(patched(&s, &ctx, project, app, &base, &keys, can_delete).await)
				.and(sse::signals(&json!({ "_bulk_error": "" })));
			if report.saved > 0 {
				events = events
					.and(sse::patch(&saved_slot(&ctx, &base, true)))
					.and(sse::toast("Variables imported"));
			}
			// Keep the text (and the dialog) when lines were skipped, so they can be fixed.
			if report.errors.is_empty() {
				events = events
					.and(sse::signals(&json!({ "env_bulk": "" })))
					.and(close_dialog("env-bulk"));
			}
			events.into_response()
		}
		Err(e) => sse::signals(&json!({ "_bulk_error": error::message(&e) })).into_response(),
	}
}

async fn env_remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, EnvVarId)>,
) -> Response {
	let result = async {
		env_vars::remove(&s.db, ctx.user.id, ctx.team.id, project, app, id).await?;
		env_vars::list(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(keys) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::EnvVar);
			patched(&s, &ctx, project, app, &base, &keys, can_delete)
				.await
				.and(sse::patch(&saved_slot(&ctx, &base, true)))
				.and(sse::signals(&json!({ "_error": "" })))
				.and(sse::toast("Variable deleted"))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

/// Swaps a literal copy of a connection string for the reference to its database.
async fn env_convert(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, EnvVarId)>,
) -> Response {
	let result = async {
		env_vars::convert(&s, ctx.user.id, ctx.team.id, project, app, id).await?;
		env_vars::list(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(keys) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::EnvVar);
			patched(&s, &ctx, project, app, &base, &keys, can_delete)
				.await
				.and(sse::patch(&saved_slot(&ctx, &base, true)))
				.and(sse::signals(&json!({ "_error": "" })))
				.and(sse::toast("Variable now refers to the database"))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

/// Marks a variable as available to previews of pull requests, or withholds it.
async fn env_preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, id, on)): Path<(TeamId, ProjectId, ApplicationId, EnvVarId, String)>,
) -> Response {
	let available = match on.as_str() {
		"on" => true,
		"off" => false,
		_ => return error::action(&ServerError::NotFound),
	};
	let result = async {
		previews::set_variable(&s, ctx.user.id, ctx.team.id, project, app, id, available).await?;
		env_vars::list(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(keys) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::EnvVar);
			patched(&s, &ctx, project, app, &base, &keys, can_delete)
				.await
				.and(sse::toast("Preview access updated"))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}
