//! The Advanced page: the limits and health check, identifiers for the API, and the danger zone.
//!
//! The runtime form posts its own route: it lays what was typed over the stored settings, so
//! the application's source and credentials stay as they are.
//!
//! Deleting an application stops and removes its containers and volumes, so it sits behind
//! a dialog that asks for the slug to be typed. The dialog itself is part of every page's
//! frame (the header's menu opens it too); this page holds the explanation and a button.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::create::copy_row;
use super::form::{AppSignals, HELP, prefilled_signals};
use super::{
	AppPath, Tab, app_url, forbid_unless_allowed, health, load, page, project_url, saved_slot,
	toast_ok,
};
use crate::components::{
	INPUT, LABEL, Size, Variant, button_class, card, card_content, card_section,
	dialog_open_button, icon, later_controls, later_table, save_bar, save_bar_saved, soon_tag,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::health_gate::{self, HealthConfig};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/advanced",
			get(advanced_page).post(save_runtime),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/delete",
			post(remove),
		)
}

/// The signals of the runtime form that are not the health check's.
const LIMITS: &[&str] = &["memory_limit_mb", "cpu_limit"];

/// Memory, processor and the health check. The stop timeout is designed and not built.
fn runtime_form(base: &str, limits: &(String, String), config: Option<&HealthConfig>) -> Markup {
	let mut signals = health::signals(config);
	signals.insert("memory_limit_mb".to_owned(), json!(limits.0));
	signals.insert("cpu_limit".to_owned(), json!(limits.1));
	signals.insert("_error".to_owned(), json!(""));
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/advanced"))
	);
	let watched: Vec<&str> = LIMITS.iter().chain(health::FIELDS).copied().collect();
	html! {
		form class="flex flex-col gap-6" data-signals=(Value::Object(signals).to_string()) "data-on:submit"=(save) {
			(card(&html! {
				(card_section("Runtime", Some("Applies from the next deploy."), None))
				(card_content(&html! {
					div class="flex flex-col gap-4" {
						div class="grid grid-cols-1 items-start gap-4 sm:grid-cols-3" {
							label class=(LABEL) {
								"Memory limit (MB)"
								input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]+" placeholder="No limit" autocomplete="off" "data-bind:memory_limit_mb";
							}
							label class=(LABEL) {
								"CPU limit (cores)"
								input class=(INPUT) type="text" inputmode="decimal" pattern="[0-9]*\\.?[0-9]+" placeholder="No limit" autocomplete="off" "data-bind:cpu_limit";
							}
							(later_controls("stop-timeout", &html! {
								label class=(LABEL) {
									span class="flex items-center gap-2" { "Stop timeout" (soon_tag()) }
									input class=(INPUT) type="text" placeholder="30 s";
								}
							}))
						}
						p class=(HELP) { "Deploys wait for the new container to be healthy before it takes over." }
						p class="text-sm font-medium" { "Health check" }
						(health::fields())
					}
				}))
			}))
			(save_bar(&watched))
		}
	}
}

/// Files podkit would write into the container: designed, with nothing behind it yet.
fn file_overrides() -> Markup {
	card(&html! {
		(card_section(
			"File overrides",
			Some("Files podkit writes into the container at start, over what the image has. Use a volume for anything bigger."),
			Some(&soon_tag()),
		))
		(card_content(&later_controls("file-overrides", &html! {
			div class="flex flex-col gap-4" {
				div { button type="button" class=(button_class(Variant::Outline, Size::Sm)) { (icon("plus")) "Add file" } }
				(later_table("File overrides", &["Path", "Size"], "No files."))
			}
		})))
	})
}

async fn save_runtime(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sent): ReadSignals<Map<String, Value>>,
) -> Response {
	let Path((_, project, app)) = path;
	let result =
		async {
			let current = service::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
			let mut all: Map<String, Value> = serde_json::from_str(&prefilled_signals(&current))
				.map_err(|_| ServerError::Validation("The form could not be read.".to_owned()))?;
			// Only this form's fields: nothing else a client sends can change the application.
			all.extend(sent.into_iter().filter(|(k, _)| {
				LIMITS.contains(&k.as_str()) || health::FIELDS.contains(&k.as_str())
			}));
			let sig: AppSignals = serde_json::from_value(Value::Object(all))
				.map_err(|_| ServerError::Validation("The form could not be read.".to_owned()))?;
			let input = sig.input(Some(current.source_kind))?;
			// The health fields are checked before anything is stored, so a bad number cannot
			// leave the application half saved.
			let health = health::input(&sig).map(|form| form.parse()).transpose()?;
			service::update(&s, ctx.user.id, ctx.team.id, project, app, input).await?;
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
			Ok::<_, ServerError>(())
		}
		.await;
	match result {
		Ok(()) => sse::patch(&saved_slot(&ctx, &app_url(ctx.team.id, project, app), true))
			.and(sse::signals(&json!({ "_error": "" })))
			.and(toast_ok("Settings saved"))
			.and(save_bar_saved())
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn advanced_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Advanced)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let can_delete = ctx.perms.can(Action::Delete, Resource::Application);
	let can_move = super::move_app::allowed(&ctx);
	let base = app_url(ctx.team.id, project.id, app.id);
	let runtime = if ctx.perms.can(Action::Update, Resource::Application) {
		let config = health_gate::service::get(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
			.await
			.ok()
			.flatten();
		Some(runtime_form(
			&base,
			&(
				app.memory_limit_mb
					.map(|m| m.to_string())
					.unwrap_or_default(),
				app.cpu_limit.map(|c| c.to_string()).unwrap_or_default(),
			),
			config.as_ref(),
		))
	} else {
		None
	};
	let content = html! {
		div class="flex flex-col gap-6" {
			(saved_slot(&ctx, &base, false))
			@if let Some(runtime) = &runtime { (runtime) (file_overrides()) }
			(card(&html! {
				(card_section("Identifiers", Some("What the JSON API and the webhook address this application by."), None))
				(card_content(&html! {
					div class="flex flex-col gap-4" {
						(copy_row("Application ID", &app.id.to_string()))
						(copy_row("Slug", &app.slug))
					}
				}))
			}))
			@if can_delete || can_move {
				div class="ui-danger-zone" {
					(card(&html! {
						(card_section("Danger zone", None, None))
						(card_content(&html! {
							@if can_move {
								div class="ui-danger-row" {
									div class="flex max-w-prose flex-col gap-1" {
										p class="flex items-center gap-2 text-sm font-medium" { "Move to another project" (soon_tag()) }
										p class="text-sm text-muted-foreground" { "Keeps its data, domains and history." }
									}
									button type="button" class=(button_class(Variant::Outline, Size::Md)) disabled { "Move" }
								}
								div class="ui-danger-row" {
									div class="flex max-w-prose flex-col gap-1" {
										p class="text-sm font-medium" { "Move to another server" }
										p class="text-sm text-muted-foreground" { "Its settings, variables, domains and history come with it." }
									}
									button type="button" class=(button_class(Variant::Outline, Size::Md)) command="show-modal" commandfor=(super::move_app::DIALOG)
										"data-on:click"=(super::move_app::open_action(&base)) {
										(icon("server")) "Move"
									}
								}
							}
							@if can_delete {
								div class="ui-danger-row" {
									div class="flex max-w-prose flex-col gap-1" {
										p class="text-sm font-medium" { "Delete " (app.name) }
										p class="text-sm text-muted-foreground" {
											"Stops and removes its containers, volumes, domains and deployment history. You will be asked to type "
											strong class="font-mono" { (app.slug) } " to confirm."
										}
									}
									(dialog_open_button(
										"delete-dialog",
										&button_class(Variant::Destructive, Size::Md),
										&html! { (icon("trash-2")) "Delete application" },
									))
								}
							}
						}))
					}))
				}
			}
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Advanced, &content).await)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DeleteSignals {
	confirm: String,
	/// Set by "Delete anyway", offered when the server is not active.
	force: bool,
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	ReadSignals(sig): ReadSignals<DeleteSignals>,
) -> Response {
	let result = async {
		// Check the slug after a read, so a mistyped one never reaches the delete; `remove`
		// still authorizes the delete itself.
		let found = service::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
		if sig.confirm != found.slug {
			return Ok(None);
		}
		let force = sig.force.then_some(found.slug.as_str());
		service::remove(&s, ctx.user.id, ctx.team.id, project, app, force).await?;
		Ok::<_, ServerError>(Some(found.environment_id))
	}
	.await;
	match result {
		Ok(Some(environment)) => sse::redirect(&format!(
			"{}?environment={environment}",
			project_url(ctx.team.id, project)
		))
		.into_response(),
		Ok(None) => sse::signals(&json!({
			"_delete_error": "The slug doesn't match. Type it exactly to confirm.",
		}))
		.into_response(),
		Err(e) => {
			// A refusal because the server cannot be asked offers the forced delete.
			let offer = matches!(e, ServerError::Conflict(_)) && !sig.force && {
				match service::get(&s.db, ctx.user.id, ctx.team.id, project, app).await {
					Ok(found) => match podkit_core::scope::resource_server(
						&s.db,
						ctx.team.id,
						found.server_id,
					)
					.await
					{
						Ok(server) => service::server_is_dead(&s, &server).await.unwrap_or(false),
						Err(_) => false,
					},
					Err(_) => false,
				}
			};
			sse::signals(&json!({
				"_delete_error": error::message(&e),
				"_force_offer": offer,
				"force": false,
			}))
			.into_response()
		}
	}
}
