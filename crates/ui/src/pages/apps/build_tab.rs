//! The Build page: how this application's image is built. Its strategy, whether a build may
//! reuse the layers of earlier ones, and which server builds it. Applies from the next deploy.
//!
//! An application that runs a registry image has nothing to build, and the source card says so. The
//! service authorizes and scopes: reading needs `read application`, saving `update
//! application`; someone who may not save sees the same facts as text.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::form::HELP;
use super::{AppPath, Tab, app_url, choice_card, header, load, page, switch_row, toast_ok};
use crate::components::{
	CHECKBOX, INPUT, LABEL, SELECT, TEXTAREA, card, card_content, card_section, later_controls,
	save_bar, save_bar_saved, soon_tag,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::ApplicationView;
use podkit_core::applications::{BuildStrategy, SourceKind};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::builds::StaticSettings;
use podkit_core::builds::service::{self, AppInput, AppView};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::predeploy;
use podkit_core::servers::ServerStatus;
use podkit_core::state::AppState;

/// The signals of the form; the save bar watches them.
const FIELDS: &[&str] = &[
	"b_server",
	"b_cache",
	"b_strategy",
	"b_dockerfile",
	"b_static_image",
	"b_static_command",
	"b_static_output",
	"b_static_spa",
	"b_predeploy",
	"b_predeploy_timeout",
];

/// The signals of an image application's form.
const IMAGE_FIELDS: &[&str] = &["b_predeploy", "b_predeploy_timeout"];

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/build",
			get(build_page).post(save),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/build/predeploy",
			post(save_predeploy),
		)
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the names are the form's signals, which share the b_ prefix"
)]
struct Signals {
	b_server: String,
	b_cache: bool,
	b_strategy: String,
	b_dockerfile: String,
	b_static_image: String,
	b_static_command: String,
	b_static_output: String,
	b_static_spa: bool,
	b_predeploy: String,
	b_predeploy_timeout: String,
}

fn strategy_word(strategy: BuildStrategy, path: &str) -> String {
	match strategy {
		BuildStrategy::Dockerfile => format!("Dockerfile ({path})"),
		BuildStrategy::Nixpacks => "Nixpacks".to_owned(),
		BuildStrategy::Railpack => "Railpack".to_owned(),
		BuildStrategy::Static => "Static site".to_owned(),
	}
}

/// Who builds when the application does not choose: the team's server, or its own.
fn team_default(view: &AppView, app: &ApplicationView) -> String {
	let named = |id| {
		view.servers
			.iter()
			.find(|s| s.id == id)
			.map_or_else(|| "the server it runs on".to_owned(), |s| s.name.clone())
	};
	named(view.team_server.unwrap_or(app.server_id))
}

fn builder_name(view: &AppView, app: &ApplicationView) -> String {
	match view.settings.build_server_id {
		Some(id) => view
			.servers
			.iter()
			.find(|s| s.id == id)
			.map_or_else(|| "a removed server".to_owned(), |s| s.name.clone()),
		None => format!("{} (the team's setting)", team_default(view, app)),
	}
}

/// Where the application's code comes from. Which one is fixed when it is created, so the other
/// choices are shown but cannot be picked.
fn source_card(app: &ApplicationView) -> Markup {
	let kind = app.source_kind;
	let (repo, _) = header::source_ref(app);
	let git_hint = if kind == SourceKind::Git {
		format!("{repo}, built from source.")
	} else {
		"Build from a repository.".to_owned()
	};
	let image_hint = if kind == SourceKind::Image {
		repo
	} else {
		"Pull a tag from a registry.".to_owned()
	};
	let upload_hint = if kind == SourceKind::Upload {
		format!("{}.", header::upload_line(app))
	} else {
		"Push a folder from your terminal. The last upload is what runs.".to_owned()
	};
	card(&html! {
		(card_section("Source", None, None))
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				fieldset class="ui-choice-grid" disabled {
					legend class="sr-only" { "Source" }
					@for (value, title, hint, checked) in [
						("git", "Git repository", git_hint.as_str(), kind == SourceKind::Git),
						("image", "Container image", image_hint.as_str(), kind == SourceKind::Image),
						("upload", "Upload with podkit up", upload_hint.as_str(), kind == SourceKind::Upload),
					] {
						label class="ui-choice" {
							input type="radio" name="source" value=(value) checked[checked];
							span class="flex min-w-0 flex-col gap-0.5" {
								span class="text-sm font-semibold break-words" { (title) }
								span class="cn-help break-words" { (hint) }
							}
						}
					}
				}
				p class="cn-help" {
					"The source is chosen when an application is created and can't be changed."
					@if kind == SourceKind::Upload { " `podkit up` deploys this one: it has no webhook, auto-deploy or previews." }
					@if kind == SourceKind::Image { " This application runs a registry image, so there is nothing to build: pulling it is part of the deploy." }
				}
			}
		}))
	})
}

/// The timeouts the form offers, in seconds.
const TIMEOUTS: [(u32, &str); 5] = [
	(60, "1 minute"),
	(300, "5 minutes"),
	(600, "10 minutes"),
	(1800, "30 minutes"),
	(3600, "1 hour"),
];

/// The command run once before a release takes over; `editable` for someone who may save it.
fn pre_deploy_card(setting: &predeploy::Settings, editable: bool) -> Markup {
	let stored = setting.timeout_secs;
	// A value the API or a file set, which saving the form must keep.
	let other = (!TIMEOUTS.iter().any(|(secs, _)| *secs == stored))
		.then(|| (stored, format!("{stored} seconds")));
	card(&html! {
		(card_section("Pre-deploy", Some("For migrations and other one-time steps."), None))
		(card_content(&html! {
			@if editable {
				div class="flex flex-col gap-4" {
					label class=(LABEL) {
						"Pre-deploy command"
						textarea class={ (TEXTAREA) " font-mono" } rows="2" autocomplete="off" spellcheck="false"
							autocapitalize="none" placeholder="sqlx migrate run" "data-bind:b_predeploy" {}
						span class=(HELP) {
							"Runs with sh once per deploy, in a one-off container of the new image with the same variables and networks, "
							"before any replica starts. It mounts no volumes. For a pooled database, use the direct URL. A deploy may run it again, so it must be safe to repeat. "
							"If it fails the deploy stops and the live version keeps serving. Leave empty to skip."
						}
					}
					label class=(LABEL) {
						"Timeout"
						select class=(SELECT) "data-bind:b_predeploy_timeout" {
							button { selectedcontent {} }
							@for (secs, title) in TIMEOUTS.iter().map(|(s, t)| (*s, *t))
								.chain(other.as_ref().map(|(s, t)| (*s, t.as_str()))) {
								option value=(secs) selected[secs == stored] { (title) }
							}
						}
					}
				}
			} @else {
				dl class="grid grid-cols-1 gap-x-6 gap-y-4 text-sm sm:grid-cols-3" {
					div class="flex flex-col gap-1 sm:col-span-2" {
						dt class="text-muted-foreground" { "Pre-deploy command" }
						dd class="m-0 font-medium font-mono break-all" {
							@if setting.command.is_empty() { "None" } @else { (setting.command) }
						}
					}
					div class="flex flex-col gap-1" {
						dt class="text-muted-foreground" { "Timeout" }
						dd class="m-0 font-medium" { (stored) " seconds" }
					}
				}
			}
		}))
	})
}

/// The whole form of an application that runs a registry image: it has nothing to build.
fn image_form(base: &str, app: &ApplicationView, setting: &predeploy::Settings) -> Markup {
	let signals = json!({
		"b_predeploy": setting.command,
		"b_predeploy_timeout": setting.timeout_secs.to_string(),
		"_error": "",
	});
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/build/predeploy"))
	);
	html! {
		form class="flex flex-col gap-6" data-signals=(signals.to_string()) "data-on:submit"=(save) {
			(source_card(app))
			(pre_deploy_card(setting, true))
			(save_bar(IMAGE_FIELDS))
		}
	}
}

fn summary(view: &AppView, app: &ApplicationView) -> Markup {
	html! {
		(card(&html! {
			(card_section("Build", None, None))
			(card_content(&html! {
				dl class="grid grid-cols-1 gap-x-6 gap-y-4 text-sm sm:grid-cols-3" {
					div class="flex flex-col gap-1" {
						dt class="text-muted-foreground" { "Strategy" }
						dd class="m-0 font-medium" { (strategy_word(view.strategy, &view.dockerfile_path)) }
					}
					div class="flex flex-col gap-1" {
						dt class="text-muted-foreground" { "Layer cache" }
						dd class="m-0 font-medium" { @if view.settings.cache_enabled { "On" } @else { "Off" } }
					}
					div class="flex flex-col gap-1" {
						dt class="text-muted-foreground" { "Built on" }
						dd class="m-0 font-medium break-words" { (builder_name(view, app)) }
					}
				}
			}))
		}))
	}
}

/// What a static site is built with and how it is served; shown while the strategy is `static`.
fn static_fields() -> Markup {
	html! {
		div class="flex flex-col gap-4" "data-show"="$b_strategy === 'static'" {
			label class=(LABEL) {
				"Build image"
				input class={ (INPUT) " font-mono" } type="text" autocomplete="off" autocapitalize="none"
					spellcheck="false" "data-bind:b_static_image";
				span class=(HELP) { "The image the build command runs in, for example docker.io/library/node:lts-alpine." }
			}
			label class=(LABEL) {
				"Build command"
				textarea class=(TEXTAREA) rows="2" autocomplete="off" spellcheck="false" autocapitalize="none"
					"data-bind:b_static_command" {}
				span class=(HELP) {
					"Run with sh in the repository root. Leave it empty when the repository already holds the files."
				}
			}
			label class=(LABEL) {
				"Output directory"
				input class={ (INPUT) " font-mono" } type="text" autocomplete="off" autocapitalize="none"
					spellcheck="false" "data-bind:b_static_output";
				span class=(HELP) {
					"Relative to the repository root; the whole directory is served. Use . to serve the repository itself. "
					"The container listens on port 8080 (or on PORT), so set the application's port to match."
				}
			}
			label class="flex items-start gap-3 text-sm font-normal" {
				input type="checkbox" class=(CHECKBOX) "data-bind:b_static_spa";
				span class="flex flex-col gap-1" {
					span class="font-medium" { "Single-page app" }
					span class=(HELP) { "An unknown path answers with /index.html, so the app's own router takes it. Off: an unknown path is a 404." }
				}
			}
		}
	}
}

fn form(
	base: &str,
	view: &AppView,
	app: &ApplicationView,
	setting: &predeploy::Settings,
) -> Markup {
	let signals = json!({
		"b_server": view.settings.build_server_id.map(|s| s.0.to_string()).unwrap_or_default(),
		"b_cache": view.settings.cache_enabled,
		"b_strategy": view.strategy.as_str(),
		"b_dockerfile": view.dockerfile_path,
		"b_static_image": view.static_site.builder_image,
		"b_static_command": view.static_site.build_command,
		"b_static_output": view.static_site.output_dir,
		"b_static_spa": view.static_site.spa,
		"b_predeploy": setting.command,
		"b_predeploy_timeout": setting.timeout_secs.to_string(),
		"_error": "",
	});
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/build"))
	);
	html! {
		form class="flex flex-col gap-6" data-signals=(signals.to_string()) "data-on:submit"=(save) {
			(source_card(app))
			(card(&html! {
				(card_section("Build", Some("Applies from the next deploy."), None))
				(card_content(&html! {
					div class="flex flex-col gap-4" {
						fieldset class="ui-choice-grid ui-choice-fit" {
							legend class="sr-only" { "Build strategy" }
							@for (strategy, title, help) in [
								(BuildStrategy::Dockerfile, "Dockerfile", "The repository's own build file"),
								(BuildStrategy::Nixpacks, "Nixpacks", "Detects the language"),
								(BuildStrategy::Railpack, "Railpack", "Detects the language, built by BuildKit"),
								(BuildStrategy::Static, "Static site", "Serves a folder"),
							] {
								(choice_card("b_strategy", strategy.as_str(), strategy == view.strategy, title, help))
							}
						}
						div class="flex flex-col gap-4" "data-show"="$b_strategy === 'railpack'" {
							span class=(HELP) {
								"Railpack plans the build from the repository and BuildKit runs it. BuildKit runs in a privileged "
								"container on the server, which a Dockerfile or Nixpacks build does not need."
							}
						}
						(static_fields())
						div class="grid grid-cols-1 items-start gap-4 sm:grid-cols-2" {
							label class=(LABEL) "data-show"="$b_strategy === 'dockerfile'" {
								"Dockerfile path"
								input class={ (INPUT) " font-mono" } type="text" placeholder="Dockerfile" autocomplete="off"
									autocapitalize="none" spellcheck="false" "data-bind:b_dockerfile";
								span class=(HELP) { "Relative to the repository root." }
							}
							label class=(LABEL) {
								"Build on"
								select class=(SELECT) "data-bind:b_server" {
									button { selectedcontent {} }
									option value="" { "The team's setting (" (team_default(view, app)) ")" }
									@for server in view.servers.iter().filter(|s| s.status == ServerStatus::Active) {
										option value=(server.id) { (server.name) }
									}
								}
								span class=(HELP) {
									"A build on another server is sent to " (app.server_name) " when it is done, so it does not slow that server down."
								}
							}
						}
						(switch_row("b-cache", "b_cache", "Reuse layers from earlier builds",
							Some("A build then repeats only the steps whose inputs changed. Turn it off to build every step again, for example after a base image changed under a tag."), false))
						(later_controls("build-args", &html! {
							label class=(LABEL) {
								span class="flex items-center gap-2" { "Build arguments" (soon_tag()) }
								textarea class={ (TEXTAREA) " font-mono" } rows="3" placeholder="SQLX_OFFLINE=true" {}
							}
						}))
					}
				}))
			}))
			(pre_deploy_card(setting, true))
			(save_bar(FIELDS))
		}
	}
}

async fn build_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
) -> Result<Markup, Response> {
	let Path((_, project, app)) = path;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let view = service::app_view(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let setting = predeploy::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let content = match (
		view.git,
		ctx.perms.can(Action::Update, Resource::Application),
	) {
		(true, true) => form(&base, &view, &app, &setting),
		(false, true) => image_form(&base, &app, &setting),
		(true, false) => html! {
			(source_card(&app)) (summary(&view, &app)) (pre_deploy_card(&setting, false))
		},
		(false, false) => html! { (source_card(&app)) (pre_deploy_card(&setting, false)) },
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Build, &content).await)
}

/// The pre-deploy setting the signals describe.
fn predeploy_update(sig: &Signals) -> AppResult<predeploy::Update> {
	let timeout = sig
		.b_predeploy_timeout
		.parse()
		.map_err(|_| ServerError::Validation("Choose a pre-deploy timeout.".to_owned()))?;
	let setting = predeploy::Settings::new(&sig.b_predeploy, timeout)?;
	Ok(predeploy::Update {
		command: Some(setting.command),
		timeout_secs: Some(setting.timeout_secs),
	})
}

fn saved(result: AppResult<()>) -> Response {
	match result {
		Ok(()) => sse::signals(&json!({ "_error": "" }))
			.and(toast_ok("Build settings saved"))
			.and(save_bar_saved())
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)> = path;
	// Checked before anything is stored, so a refused command leaves the build settings alone.
	let update = match predeploy_update(&sig) {
		Ok(update) => update,
		Err(e) => return error::action(&e),
	};
	let input = AppInput {
		build_server: sig.b_server,
		cache: sig.b_cache,
		strategy: sig.b_strategy,
		dockerfile_path: sig.b_dockerfile,
		static_site: Some(StaticSettings {
			builder_image: sig.b_static_image.trim().to_owned(),
			build_command: sig.b_static_command.trim().to_owned(),
			output_dir: sig.b_static_output.trim().to_owned(),
			spa: sig.b_static_spa,
		}),
	};
	saved(
		async {
			service::save_app(&s, ctx.user.id, ctx.team.id, project, app, &input).await?;
			predeploy::set(&s, ctx.user.id, ctx.team.id, project, app, update).await?;
			Ok(())
		}
		.await,
	)
}

async fn save_predeploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)> = path;
	saved(
		async {
			let update = predeploy_update(&sig)?;
			predeploy::set(&s, ctx.user.id, ctx.team.id, project, app, update).await?;
			Ok(())
		}
		.await,
	)
}
