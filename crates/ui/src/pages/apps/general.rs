//! The General tab: the application's source, build, port and limits. Someone who may update
//! it gets the form; anyone else gets the same facts as text. Changes apply on the next
//! deploy, and credentials are write-only: the hints say whether one is stored.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde_json::json;

use super::form::{
	AppSignals, build_fields, clear_credentials, deploy_key_field, git_source_fields,
	git_token_hint, identity_fields, image_source_fields, load_keys, prefilled_signals,
	registry_hint, runtime_fields,
};
use super::header::header;
use super::health;
use super::provider_source::{provider_fields, provider_label};
use super::replicas;
use super::{AppPath, Tab, app_url, load, page, toast_ok};
use crate::components::{card, card_content, card_section, save_bar, save_bar_saved};
use crate::extract::TeamCtx;
use crate::pages::server_pick::{placed, placed_note};
use crate::{error, sse};
use podkit_core::applications::service::{self, ApplicationView};
use podkit_core::applications::{BuildStrategy, SourceKind};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::git_providers;
use podkit_core::health_gate::{self, HealthConfig};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::placement::Policy;
use podkit_core::placement::service::Kind;
use podkit_core::registries::Registry;
use podkit_core::replicas::ReplicaConfig;
use podkit_core::replicas::service::Settings;
use podkit_core::ssh_keys::service::KeyView;
use podkit_core::state::AppState;

/// The signals the form's fields are bound to (`prefilled_signals` has the same names); the
/// save bar watches all of them.
const SAVE_FIELDS: &[&str] = &[
	"name",
	"slug",
	"repo_url",
	"git_ref",
	"deploy_key",
	"git_token",
	"build_strategy",
	"dockerfile_path",
	"image",
	"registry_username",
	"registry_password",
	"container_port",
	"memory_limit_mb",
	"cpu_limit",
];

pub fn router() -> Router<AppState> {
	// The application's own page is its deployments; its configuration is this tab.
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/settings",
		get(general_page).post(save),
	)
}

fn fact(label: &str, value: &Markup) -> Markup {
	html! {
		div class="flex flex-col gap-1" {
			dt class="text-muted-foreground" { (label) }
			dd class="font-medium break-words" { (value) }
		}
	}
}

/// The source, build and limits as text, for someone who may not change them.
fn summary(
	app: &ApplicationView,
	provider: Option<&str>,
	health_config: Option<&HealthConfig>,
	replica_config: &ReplicaConfig,
	why: Option<&(Policy, String)>,
) -> Markup {
	html! {
		(card(&html! {
			(card_section("Source", None, None))
			(card_content(&html! {
				dl class="grid grid-cols-1 gap-x-6 gap-y-4 text-sm sm:grid-cols-2" {
					(fact("Server", &html! { (app.server_name) (placed_note(why)) }))
					@match app.source_kind {
						SourceKind::Image => {
							(fact("Image", &html! { code class="font-mono" { (app.image.as_deref().unwrap_or_default()) } }))
							(fact("Registry login", &html! { @if app.has_registry_auth { "Stored" } @else { "None" } }))
						}
						SourceKind::Git => {
							(fact("Repository", &html! {
								@if let Some(repo) = &app.git_repo { code class="font-mono break-all" { (repo) } }
								@else { code class="font-mono break-all" { (app.repo_url.as_deref().unwrap_or_default()) } }
							}))
							(fact("Ref", &html! { code class="font-mono" { (app.git_ref) } }))
							(fact("Source access", &html! {
								@if app.git_provider_id.is_some() { "Git provider " (provider_label(provider)) }
								@else if app.has_deploy_key { "Deploy key stored" }
								@else if app.has_git_token { "Access token stored" }
								@else { "Public repository" }
							}))
						}
					}
				}
			}))
		}))
		@if app.source_kind == SourceKind::Git {
			(card(&html! {
				(card_section("Build", None, None))
				(card_content(&html! {
					dl class="grid grid-cols-1 gap-x-6 gap-y-4 text-sm sm:grid-cols-2" {
						(fact("Strategy", &html! {
							@match app.build_strategy {
								BuildStrategy::Dockerfile => { "Dockerfile (" (app.dockerfile_path) ")" }
								BuildStrategy::Nixpacks => { "Nixpacks" }
								BuildStrategy::Railpack => { "Railpack" }
								BuildStrategy::Static => { "Static site" }
							}
						}))
					}
				}))
			}))
		}
		(card(&html! {
			(card_section("Runtime", None, None))
			(card_content(&html! {
				dl class="grid grid-cols-1 gap-x-6 gap-y-4 text-sm sm:grid-cols-3" {
					(fact("Container port", &html! { (app.container_port) }))
					(fact("Memory limit", &html! {
						@if let Some(mb) = app.memory_limit_mb { (mb) " MB" } @else { "No limit" }
					}))
					(fact("CPU limit", &html! {
						@if let Some(cpu) = app.cpu_limit { (cpu) " cores" } @else { "No limit" }
					}))
				}
			}))
		}))
		div id="replicas" {
			(card(&html! {
				(card_section("Replicas", None, None))
				(card_content(&replicas::summary(replica_config)))
			}))
		}
		(card(&html! {
			(card_section("Health", None, None))
			(card_content(&health::summary(health_config)))
		}))
	}
}

fn section(title: &str, description: Option<&str>, fields: &Markup) -> Markup {
	card(&html! {
		(card_section(title, description, None))
		(card_content(&html! { div class="flex flex-col gap-4" { (fields) } }))
	})
}

/// Every signal the form's fields are bound to: the application's, the Replicas section's and
/// the Health section's.
fn form_signals(
	app: &ApplicationView,
	health: Option<&HealthConfig>,
	replica_config: &ReplicaConfig,
) -> String {
	let mut signals: serde_json::Map<String, serde_json::Value> =
		serde_json::from_str(&prefilled_signals(app)).unwrap_or_default();
	signals.extend(health::signals(health));
	signals.extend(replicas::signals(replica_config));
	serde_json::Value::Object(signals).to_string()
}

#[allow(
	clippy::too_many_arguments,
	reason = "the page hands the form what it loaded: the application, its vault and registries, its provider, its health and its replicas"
)]
fn edit_form(
	base: &str,
	app: &ApplicationView,
	keys: &[KeyView],
	can_create_key: bool,
	registries: &[Registry],
	team: TeamId,
	provider: Option<&str>,
	health_config: Option<&HealthConfig>,
	replica_settings: &Settings,
	why: Option<&(Policy, String)>,
) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		crate::sse::js_string(&format!("{base}/settings"))
	);
	let watched: Vec<&str> = SAVE_FIELDS
		.iter()
		.chain(health::FIELDS)
		.chain(replicas::FIELDS)
		.copied()
		.collect();
	html! {
		div class="flex flex-col gap-6" data-signals=(form_signals(app, health_config, &replica_settings.config)) {
			form class="flex flex-col gap-6" "data-on:submit"=(save) {
				(section(
					"Application",
					Some(&format!("It runs on {}. The server can't be changed.", app.server_name)),
					&html! { (identity_fields(None, false)) (placed_note(why)) },
				))
				@match app.source_kind {
					SourceKind::Image => {
						(section("Image", Some("Changes apply on the next deploy."), &image_source_fields(Some(app), registries, team)))
					}
					SourceKind::Git if app.git_provider_id.is_some() => {
						(section("Repository", Some("Changes apply on the next deploy."), &provider_fields(app, provider)))
						(section("Build", None, &build_fields()))
					}
					SourceKind::Git => {
						(section("Repository", Some("Changes apply on the next deploy."), &git_source_fields(Some(app), keys, can_create_key)))
						(section("Build", None, &build_fields()))
					}
				}
				(section("Runtime", None, &runtime_fields()))
				div id="replicas" {
					(section(
						"Replicas",
						Some(
							"Several copies of the application behind its one URL. Applies from the next deploy. \
							 The first time you go from one replica to several, or turn sticky sessions on or off, \
							 that deploy briefly interrupts the route.",
						),
						&replicas::fields(replica_settings),
					))
				}
				(section(
					"Health",
					Some("Deploys wait for the new container to be healthy before it takes over. Applies from the next deploy."),
					&health::fields(),
				))
				(save_bar(&watched))
			}
		}
	}
}

async fn general_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	let (project, app) = load(&s, &ctx, project, app).await?;
	let base = app_url(ctx.team.id, project.id, app.id);
	// The name of the provider the repository is cloned through, if the user may read it.
	let provider = match app.git_provider_id {
		Some(id) => git_providers::service::get(&s, ctx.user.id, ctx.team.id, id)
			.await
			.ok()
			.map(|p| p.name),
		None => None,
	};
	let health_config =
		health_gate::service::get(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
			.await
			.ok()
			.flatten();
	let why = placed(&s, Kind::Application, app.id.0).await;
	let replica_settings = podkit_core::replicas::service::settings(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		project.id,
		app.id,
	)
	.await
	.unwrap_or(Settings {
		config: ReplicaConfig::default(),
		volumes: 0,
	});
	let content = if ctx.perms.can(Action::Update, Resource::Application) {
		let (keys, can_create_key) = load_keys(&s, &ctx).await;
		let registries = podkit_core::registries::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.unwrap_or_default();
		edit_form(
			&base,
			&app,
			&keys,
			can_create_key,
			&registries,
			ctx.team.id,
			provider.as_deref(),
			health_config.as_ref(),
			&replica_settings,
			why.as_ref(),
		)
	} else {
		html! { div class="flex flex-col gap-6" { (summary(&app, provider.as_deref(), health_config.as_ref(), &replica_settings.config, why.as_ref())) } }
	};
	let failover = podkit_core::failover::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let sleep = podkit_core::sleep::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let canary = podkit_core::canary::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let content = html! {
		div class="flex flex-col gap-6" {
			(content)
			div id="failover" { (super::failover::card_for(&base, &failover, ctx.perms.can(Action::Update, Resource::Application))) }
			div id="sleep" { (super::sleep::card_for(&base, &sleep, ctx.perms.can(Action::Update, Resource::Application))) }
			div id="canary" { (super::canary::card_for(&base, &canary, ctx.perms.can(Action::Update, Resource::Application))) }
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Settings, &content).await)
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<AppSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		// The stored kind decides the fields; a client cannot change it.
		let current = service::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
		let input = sig.input(Some(current.source_kind))?;
		// The health fields are checked before anything is stored, so a bad number cannot
		// leave the application half saved.
		let health = health::input(&sig).map(|form| form.parse()).transpose()?;
		let replicas = replicas::input(&sig).map(|form| form.parse()).transpose()?;
		if let Some(parsed) = &replicas {
			// Refused up front, with the rest of the form: a replica setting the volumes
			// cannot carry must not leave the application half saved.
			let current = podkit_core::replicas::service::settings(
				&s.db,
				ctx.user.id,
				ctx.team.id,
				project,
				app,
			)
			.await?;
			parsed.check_volumes(current.volumes)?;
		}
		service::update(&s, ctx.user.id, ctx.team.id, project, app, input).await?;
		if let Some(parsed) = replicas {
			podkit_core::replicas::service::save(
				&s,
				ctx.user.id,
				ctx.team.id,
				project,
				app,
				&parsed,
			)
			.await?;
		}
		if let Some(parsed) = health {
			health_gate::service::save(
				&s.db,
				ctx.user.id,
				ctx.team.id,
				project,
				app,
				parsed.as_ref(),
			)
			.await?;
		}
		service::get(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(updated) => {
			let rows = super::recent_deployments(&s, &ctx, &updated).await;
			// Re-read the vault so a key made by this save is in the list, then point the
			// picker at the key the application now uses.
			let (keys, can_create_key) = load_keys(&s, &ctx).await;
			let picked = updated
				.deploy_key_id
				.map(|k| k.0.to_string())
				.unwrap_or_default();
			sse::patch(&header(&s, &ctx, &updated, &rows).await)
				.and(sse::patch(&deploy_key_field(
					Some(&updated),
					&keys,
					can_create_key,
				)))
				.and(sse::patch(&git_token_hint(Some(&updated))))
				.and(sse::patch(&registry_hint(Some(&updated))))
				.and(sse::signals(&clear_credentials()))
				.and(sse::signals(
					&json!({ "_error": "", "deploy_key_id": picked }),
				))
				.and(toast_ok("Settings saved"))
				.and(save_bar_saved())
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}
