//! The head of an application's page: name, status, public URL and source, and the actions
//! Deploy, Roll back, Stop and a menu with Restart, Promote, Move to another server and Delete.
//! Delete, Rollback, Promote and Move open dialogs; deleting asks for the slug to be typed.
//! The application's other views (Deployments, Logs, ...) have a head with the view's name.
//!
//! Every action comes back as an SSE stream. A refusal ("not running", "no previous build")
//! lands in the `_action_error` signal, which the header shows, so no tab needs its own line.
//! While the newest deployment is in flight the overview's header polls itself.

use crate::fmt;
use crate::pages::public_link;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::field::Input;
use chadcn_components::icon as glyph;
use chadcn_components::menu::{Item, Menu};
use maud::{Markup, Render, html};
use serde_json::json;

use super::icons::{ARROW_UP_RIGHT, REFRESH, ROCKET, SERVER, SQUARE, UNDO};
use super::{AppPath, app_url, chrome, phone_head};
use crate::components::{Status as Shape, dialog, icon, signal_error};
use crate::extract::TeamCtx;
use crate::pages::security;
use crate::sse::js_string;
use crate::status::{Status, poll};
use crate::{error, sse};
use podkit_core::applications::SourceKind;
use podkit_core::applications::service::{self, ApplicationView};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments::DeploymentStatus;
use podkit_core::deployments::service::{self as deployments, DeploymentView};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::scanning::Subject;
use podkit_core::state::AppState;

const APP: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}";

pub fn router() -> Router<AppState> {
	let at = |path: &str| format!("{APP}{path}");
	Router::new()
		.route(&at("/header"), get(fragment))
		.route(&at("/deploy"), post(deploy))
		.route(&at("/restart"), post(restart))
		.route(&at("/stop"), post(stop))
}

/// A signal update that shows `msg` in the header's action error line.
pub(super) fn action_error(msg: &str) -> sse::Events {
	sse::signals(&json!({ "_action_error": msg }))
}

pub(super) fn fail(e: &ServerError) -> Response {
	action_error(&error::message(e)).into_response()
}

pub(super) fn deployment_url(base: &str, id: podkit_core::ids::DeploymentId) -> String {
	format!("{base}/deployments/{id}")
}

// --- the header ---------------------------------------------------------------------------

/// The button that opens the deploy dialog. Only for someone who may deploy.
fn deploy_button(base: &str) -> Markup {
	Button::new("Deploy")
		.variant(Variant::Primary)
		.icon(ROCKET)
		.opens(Id::new(super::deploy_diff::DIALOG))
		.attr("data-on:click", super::deploy_diff::open_action(base))
		.render()
}

fn open_dialog(id: &str) -> String {
	format!(
		"el.commandForElement || document.getElementById({}).showModal()",
		js_string(id)
	)
}

/// Rolls back to `target`, the newest build that is not live; disabled when there is none.
fn roll_back_button(target: Option<&DeploymentView>) -> Markup {
	let button = Button::new("Roll back").icon(UNDO);
	match target {
		Some(target) => button
			.opens(Id::new("rollback-dialog"))
			.attr(
				"data-on:click",
				format!(
					"$_action_error = ''; $_rb = '{}'; {}",
					target.id,
					open_dialog("rollback-dialog")
				),
			)
			.render(),
		None => button.disabled(true).render(),
	}
}

/// Stop, Roll back and Deploy, with the rest in a menu, each shown only to someone who may use
/// it and enabled only while it can work. Refusals the server still gives (a stale page, say)
/// show in the error line. Stop folds into the menu on a narrow screen.
fn actions(ctx: &TeamCtx, app: &ApplicationView, rollback_to: Option<&DeploymentView>) -> Markup {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let can_create = ctx.perms.can(Action::Create, Resource::Deployment);
	let can_stop = ctx.perms.can(Action::Update, Resource::Deployment);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Application);
	let busy = app.latest.is_some_and(Status::in_flight);
	let running = app.latest == Some(DeploymentStatus::Running);
	let can_restart = can_create && !busy && app.latest.is_some();
	let post = |action: &str| format!("@post({})", js_string(&format!("{base}/{action}")));
	let can_move = super::move_app::allowed(ctx);
	let has_menu = can_create || can_stop || can_delete || can_move;
	let label = format!("Actions for {}", app.name);
	let menu = has_menu.then(|| {
		let mut menu = Menu::new(Id::new("app-menu"), Label(&label))
			.icon_only(glyph::ELLIPSIS)
			.heading("Application");
		if can_create {
			let item = Item::button("Restart").icon(REFRESH);
			menu = menu.item(if can_restart {
				item.attr("data-on:click", post("restart"))
			} else {
				item.disabled(true)
			});
		}
		if can_stop && running {
			menu = menu.item(
				Item::button("Stop")
					.icon(SQUARE)
					.danger()
					.class("ui-app-collapsed")
					.attr("data-on:click", post("stop")),
			);
		}
		if can_create {
			let item = Item::button("Promote").icon(ARROW_UP_RIGHT);
			// Only a running release has an image to promote.
			menu = menu.item(if running {
				item.opens(Id::new(super::promote::DIALOG))
					.attr("data-on:click", super::promote::open_action(&base))
			} else {
				item.disabled(true)
			});
		}
		if can_move {
			menu = menu.item(
				Item::button("Move to another server")
					.icon(SERVER)
					.opens(Id::new(super::move_app::DIALOG))
					.attr("data-on:click", super::move_app::open_action(&base)),
			);
		}
		if can_delete {
			menu = menu.separator().item(
				Item::button("Delete")
					.icon(glyph::TRASH)
					.danger()
					.opens(Id::new("delete-dialog"))
					.attr(
						"data-on:click",
						format!(
							"$confirm = ''; $_delete_error = ''; $_force_offer = false; $force = false; {}",
							open_dialog("delete-dialog")
						),
					),
			);
		}
		menu
	});
	let stop = Button::new("Stop")
		.variant(Variant::Ghost)
		.icon(SQUARE)
		.class("ui-app-secondary");
	html! {
		div class="ui-app-actions" {
			@if let Some(menu) = menu {
				(menu)
			}
			@if can_stop {
				@if running {
					(stop.attr("data-on:click", post("stop")).attr("data-attr:disabled", "$_acting"))
				} @else {
					(stop.disabled(true))
				}
			}
			@if can_create {
				(roll_back_button(rollback_to))
				(deploy_button(&base))
			}
		}
	}
}

/// The archive `podkit up` sent last: `1.2 MB, uploaded 2026-11-17 20:03 UTC by Ada`.
pub(super) fn upload_line(app: &ApplicationView) -> String {
	app.upload.as_ref().map_or_else(
		|| "Nothing uploaded yet: run `podkit up` in its directory".to_owned(),
		|u| {
			format!(
				"{}, uploaded {}{}",
				fmt::decimal_size(u.size_bytes),
				fmt::utc(u.created_at),
				u.uploaded_by
					.as_deref()
					.map(|name| format!(" by {name}"))
					.unwrap_or_default()
			)
		},
	)
}

/// Where the source lives: `owner/repo` and the branch of a Git application, or the image.
pub(super) fn source_ref(app: &ApplicationView) -> (String, Option<&str>) {
	match app.source_kind {
		SourceKind::Git => {
			let repo = app.git_repo.clone().unwrap_or_else(|| {
				let url = app.repo_url.as_deref().unwrap_or_default();
				let url = url.trim_end_matches('/').trim_end_matches(".git");
				let mut parts = url.rsplit(['/', ':']);
				let name = parts.next().unwrap_or_default();
				parts
					.next()
					.map_or_else(|| name.to_owned(), |owner| format!("{owner}/{name}"))
			});
			(repo, Some(&app.git_ref))
		}
		SourceKind::Image => (app.image.clone().unwrap_or_default(), None),
		SourceKind::Upload => ("Uploaded with podkit up".to_owned(), None),
	}
}

/// What the health gate says about the live release: that it passes its check, or that it is
/// the previous image put back after a bad release. Nothing when the application has no gate
/// or no release is live.
fn live_health(rows: &[DeploymentView]) -> Markup {
	use podkit_core::health_gate::State;
	let Some(live) = rows.iter().find(|d| d.status == DeploymentStatus::Running) else {
		return html! {};
	};
	html! {
		@if let Some(replaced) = live.rollback_of {
			(chrome::dot(Shape::Stopped, &format!("Rolled back from #{replaced}")))
		} @else if live.gate.as_ref().is_some_and(|g| g.state == State::Healthy) {
			(chrome::dot(Shape::Running, "Healthy"))
		}
	}
}

/// The replicas of a running application set to run several copies; none otherwise.
async fn replica_status(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
	running: bool,
) -> Option<podkit_core::replicas::service::Live> {
	if !running {
		return None;
	}
	podkit_core::replicas::service::status(s, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.ok()
		.flatten()
}

/// The word and dot of the newest deployment, or of an application that is asleep.
pub(super) async fn state(
	s: &AppState,
	app: &ApplicationView,
	rows: &[DeploymentView],
) -> (String, Shape) {
	let newest = rows.first().filter(|d| Some(d.status) == app.latest);
	let (word, shape) = match (newest, app.latest) {
		(Some(d), _) => {
			let (shape, word) = chrome::deployment_state(d);
			(word, shape)
		}
		(None, Some(d)) => (d.label().to_owned(), chrome::deployment_shape(d)),
		(None, None) => ("Not deployed".to_owned(), Shape::Pending),
	};
	if app.latest == Some(DeploymentStatus::Running)
		&& podkit_core::sleep::is_sleeping(&s.db, app.id).await
	{
		("Sleeping".to_owned(), Shape::Stopped)
	} else {
		(word, shape)
	}
}

/// The newest build that is not live, which Roll back goes to.
fn rollback_target(rows: &[DeploymentView]) -> Option<&DeploymentView> {
	rows.iter().find(|d| d.can_rollback())
}

/// `#app-header` of the Deployments page: its name, Roll back and Deploy.
pub(super) fn deployments_header(
	ctx: &TeamCtx,
	app: &ApplicationView,
	rows: &[DeploymentView],
) -> Markup {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	html! {
		div id="app-header" class="flex flex-col gap-3" {
			div class="ui-apphead ui-apphead-view" {
				h1 { "Deployments" }
				@if ctx.perms.can(Action::Create, Resource::Deployment) {
					div class="ui-app-actions" {
						(roll_back_button(rollback_target(rows)))
						(deploy_button(&base))
					}
				}
			}
			(signal_error("_action_error"))
		}
	}
}

/// The head of a view that has no actions of its own: its name, and the line where a refused
/// "Redeploy now" says why.
pub(super) fn view_header(title: &str) -> Markup {
	html! {
		div class="ui-apphead ui-apphead-view" { h1 { (title) } }
		(signal_error("_action_error"))
	}
}

/// `#app-header`: what polling and the actions re-render. `rows` are the newest deployments
/// (newest first), for Roll back.
pub async fn header(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
	rows: &[DeploymentView],
) -> Markup {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let link = public_link(s, &app.url);
	// An MCP server is never routed, so its header points at its MCP page instead.
	let mcp_page = podkit_core::mcp_servers::service::is_server(&s.db, app.id)
		.await
		.then(|| crate::pages::mcp::mcp_url(ctx.team.id, app.project_id, app.id));
	let busy = app.latest.is_some_and(Status::in_flight);
	let security =
		security::header_badge(s, ctx, app.project_id, Subject::Application(app.id)).await;
	let running = app.latest == Some(DeploymentStatus::Running);
	let (word, shape) = state(s, app, rows).await;
	let health = live_health(rows);
	let (source, branch) = source_ref(app);
	// Only an application set to run several copies has a list; the others pay nothing here.
	let replicas = replica_status(s, ctx, app, running).await;
	let kind = podkit_core::templates::service::Kind::Application;
	let newer = podkit_core::templates::service::origin(&s.db, kind, app.id.0)
		.await
		.ok()
		.flatten()
		.filter(|o| o.newer)
		.map(|o| o.template);
	html! {
		div id="app-header" class="flex flex-col gap-4" {
			(poll(&format!("{base}/header"), busy))
			div class="ui-apphead" {
				div class="ui-apphead-id" {
					div class="ui-apphead-title" {
						h1 { (app.name) }
						(chrome::dot(shape, &word))
						(health)
						(security)
					}
					div class="ui-head-sub" {
						@if let Some(href) = &mcp_page {
							a href=(href) class="ui-head-url" {
								span class="truncate" { "MCP server page" }
								(icon("arrow-up-right"))
							}
						} @else {
							a href=(link) class="ui-head-url" target="_blank" rel="noopener noreferrer" {
								span class="truncate" { (address(&link)) }
								(icon("external-link"))
							}
						}
						span class="ui-head-ref" {
							(source)
							@if let Some(branch) = branch { ", " (branch) }
						}
						span { (app.server_name) }
					}
				}
				(actions(ctx, app, rollback_target(rows)))
			}
			@if let Some(t) = &newer {
				(crate::pages::templates::newer_banner(ctx.team.id, t))
			}
			(signal_error("_action_error"))
			@if let Some(live) = &replicas {
				(super::replica_list::chips(live))
			}
		}
	}
}

/// The address as people say it: without the scheme, which the link itself keeps.
fn address(link: &str) -> &str {
	link.split_once("://").map_or(link, |(_, rest)| rest)
}

// --- dialogs --------------------------------------------------------------------------------

/// Rollback, Promote, Move and Delete, opened from the menu (and Rollback from a deployment's
/// row). They sit outside the header so a poll never closes them.
pub fn dialogs(ctx: &TeamCtx, app: &ApplicationView) -> Markup {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let can_create = ctx.perms.can(Action::Create, Resource::Deployment);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Application);
	let rollback = format!(
		"@post({} + $_rb + {})",
		js_string(&format!("{base}/deployments/")),
		js_string("/rollback")
	);
	let delete = format!("@post({})", js_string(&format!("{base}/delete")));
	let delete_anyway = format!("$force = true; {delete}");
	let busy_or_unconfirmed = format!("$_deleting || $confirm !== {}", js_string(&app.slug));
	let confirm_label = format!("Type {} to confirm", app.slug);
	let (rollback_dialog, delete_dialog) =
		(Id::new("rollback-dialog"), Id::new("delete-dialog"));
	html! {
		(super::promote::dialog_for(ctx))
		(super::move_app::dialog_for(ctx))
		(super::deploy_diff::dialog_for(ctx, &base))
		@if can_create {
			(dialog(
				"rollback-dialog",
				"Roll back to an earlier build",
				Some("Nothing is rebuilt: podkit starts the image of that deployment and replaces the running container."),
				&html! {
					div class="flex flex-col gap-3" {
						p { "Roll back to deployment " strong class="font-mono" { "#" span "data-text"="$_rb" {} } "?" }
						(signal_error("_action_error"))
					}
				},
				&html! {
					(Button::new("Keep the current build").closes(rollback_dialog).flag("autofocus"))
					(Button::new("Roll back")
						.variant(Variant::Primary)
						.attr("data-on:click", rollback)
						.flag("data-indicator:_acting")
						.attr("data-attr:disabled", "$_acting")
						.attr("data-busy-label", "Rolling back\u{2026}"))
				},
			))
		}
		@if can_delete {
			(dialog(
				"delete-dialog",
				"Delete this application?",
				Some("Deleting stops and removes the application's containers and volumes. This can't be undone."),
				&html! {
					div class="flex flex-col gap-3" {
						(Input::new(Label(&confirm_label), "confirm")
							.id("delete-confirm")
							.autocomplete("off")
							.attr("spellcheck", "false")
							.attr("autocapitalize", "off")
							.attr("aria-label", "Application slug")
							.flag("data-bind:confirm"))
						(signal_error("_delete_error"))
						p class="text-sm" "data-show"="$_force_offer" style="display: none" {
							"The server does not answer, so its containers and volumes cannot be removed now. "
							"Delete anyway removes the application from podkit and leaves them on the server for you to remove there."
						}
					}
				},
				&html! {
					(Button::new("Cancel")
						.closes(delete_dialog)
						.flag("autofocus")
						.attr("data-on:click", "$confirm = ''; $_delete_error = ''; $_force_offer = false; $force = false"))
					(Button::new("Delete anyway")
						.disabled(true)
						.attr("data-show", "$_force_offer")
						.attr("style", "display: none")
						.attr("data-on:click", delete_anyway)
						.flag("data-indicator:_deleting")
						.attr("data-attr:disabled", &busy_or_unconfirmed))
					(Button::new("Delete application")
						.variant(Variant::DangerSolid)
						.disabled(true)
						.attr("data-on:click", delete)
						.flag("data-indicator:_deleting")
						.attr("data-attr:disabled", &busy_or_unconfirmed)
						.attr("data-busy-label", "Deleting\u{2026}"))
				},
			))
		}
	}
}

// --- actions --------------------------------------------------------------------------------

/// What polling fetches: the header again, which drops its own poller once nothing is in
/// flight. A lost or foreign application is a real 404, so the poll stops.
async fn fragment(State(s): State<AppState>, ctx: TeamCtx, path: AppPath) -> Response {
	let Path((_, project, app)) = path;
	match service::get(&s.db, ctx.user.id, ctx.team.id, project, app).await {
		Ok(view) => {
			let rows = super::recent_deployments(&s, &ctx, &view).await;
			sse::patch(&header(&s, &ctx, &view, &rows).await)
				.and(sse::patch(&phone_head(&s, &view, &rows).await))
				.into_response()
		}
		Err(e) => error::page(&ctx, &e),
	}
}

async fn deploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Response {
	match deployments::deploy(&s, ctx.user.id, ctx.team.id, project, app).await {
		Ok(d) => sse::redirect(&deployment_url(&app_url(ctx.team.id, project, app), d.id))
			.into_response(),
		Err(e) => fail(&e),
	}
}

async fn restart(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Response {
	match deployments::restart(&s, ctx.user.id, ctx.team.id, project, app).await {
		Ok(d) => sse::redirect(&deployment_url(&app_url(ctx.team.id, project, app), d.id))
			.into_response(),
		Err(e) => fail(&e),
	}
}

async fn stop(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Response {
	// The header, the history and the status all change: start over.
	match deployments::stop(&s, ctx.user.id, ctx.team.id, project, app).await {
		Ok(_) => sse::reload().into_response(),
		Err(e) => fail(&e),
	}
}
