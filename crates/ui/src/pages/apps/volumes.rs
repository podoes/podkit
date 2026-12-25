//! The Volumes page: what is mounted into the container.
//!
//! A volume made here that nothing else mounts is deleted with its data when its row goes, so
//! that row has a confirmation dialog that says so and starts on Cancel. Any other row only
//! detaches. A failure (the agent unreachable, the application still running) is shown inside
//! the dialog, which stays open, and the row stays.

use crate::pages::project_url;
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
	INPUT, LABEL, SELECT, Size, Tone, Variant, badge, button_class, card, card_content,
	card_section, dialog, dialog_cancel, dialog_open_button, empty_state, icon, table,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::volume_backups::{self as vb, Kind, Listing};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::{self as applications, ApplicationView};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId, VolumeId};
use podkit_core::state::AppState;
use podkit_core::volumes::VolumeKind;
use podkit_core::volumes::service::{self as volumes, Summary};

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/volumes",
			get(volumes_page).post(volume_add),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/volumes/attach",
			post(volume_attach),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/volumes/{volume_id}/delete",
			post(volume_remove),
		)
}

/// The add dialog's id.
const ADD: &str = "volume-add";

/// Whether the application's page deploys it after a change to what it mounts: it runs, and
/// the caller may deploy.
async fn redeploys(s: &AppState, ctx: &TeamCtx, app: ApplicationId) -> bool {
	ctx.perms.can(Action::Create, Resource::Deployment)
		&& deployments::latest_running(&s.db, app)
			.await
			.is_ok_and(|d| d.is_some())
}

/// Redeploys each of `apps` that runs, for a caller who may deploy. How many were.
///
/// # Errors
/// The deploy was refused.
pub(crate) async fn redeploy(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	apps: &[ApplicationId],
) -> Result<usize, ServerError> {
	let mut deployed = 0;
	for app in apps {
		if redeploys(s, ctx, *app).await {
			podkit_core::deployments::service::deploy(s, ctx.user.id, ctx.team.id, project, *app)
				.await?;
			deployed += 1;
		}
	}
	Ok(deployed)
}

/// What the page is drawn from.
#[allow(
	clippy::struct_excessive_bools,
	reason = "what the caller may do, and whether it redeploys, each asked once"
)]
struct View {
	app: ApplicationView,
	/// The volumes of the application's environment.
	all: Vec<Summary>,
	can_add: bool,
	can_delete: bool,
	can_attach: bool,
	redeploys: bool,
}

impl View {
	async fn load(
		s: &AppState,
		ctx: &TeamCtx,
		project: ProjectId,
		app: ApplicationView,
	) -> Result<Self, ServerError> {
		let all = volumes::list_in_project(
			&s.db,
			ctx.user.id,
			ctx.team.id,
			project,
			Some(app.environment_id),
		)
		.await?;
		Ok(Self {
			can_add: ctx.perms.can(Action::Create, Resource::Volume),
			can_delete: ctx.perms.can(Action::Delete, Resource::Volume),
			can_attach: ctx.perms.can(Action::Update, Resource::Application),
			redeploys: redeploys(s, ctx, app.id).await,
			app,
			all,
		})
	}

	/// The volumes the application mounts, by mount path.
	fn mounted(&self) -> Vec<(&Summary, &str, bool)> {
		let mut rows: Vec<_> = self
			.all
			.iter()
			.flat_map(|v| {
				v.mounted_by
					.iter()
					.filter(|m| m.application_id == self.app.id)
					.map(move |m| (v, m.mount_path.as_str(), m.read_only))
			})
			.collect();
		rows.sort_by_key(|r| r.1);
		rows
	}

	/// Whether removing the row deletes the volume: it was made here and nothing else mounts it.
	fn owned(&self, v: &Summary) -> bool {
		!v.volume.standalone && v.mounted_by.iter().all(|m| m.application_id == self.app.id)
	}

	fn removable(&self, v: &Summary) -> bool {
		if self.owned(v) {
			self.can_delete
		} else {
			self.can_attach
		}
	}
}

fn delete_dialog(base: &str, view: &View, v: &Summary, path: &str) -> Markup {
	let id = format!("volume-delete-{}", v.volume.id);
	let post = format!(
		"@post({})",
		js_string(&format!("{base}/volumes/{}/delete", v.volume.id))
	);
	let owned = view.owned(v);
	let (title, confirm) = if owned {
		("Delete this volume?", "Delete volume and its data")
	} else if view.redeploys {
		("Detach this volume?", "Detach and redeploy")
	} else {
		("Detach this volume?", "Detach")
	};
	dialog(
		&id,
		title,
		None,
		&html! {
			div class="flex flex-col gap-3" {
				p {
					@if owned {
						strong { "This permanently deletes all data in " (path) "." }
						" The files are removed from the server and can't be recovered. The application must be stopped first."
					} @else {
						"This removes the mount at " (path) ". The volume and its data stay."
					}
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_error" "data-text"="$_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" { button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Cancel" } }
			button type="button" class=(button_class(if owned { Variant::Destructive } else { Variant::Default }, Size::Md)) "data-on:click"=(post)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" data-busy-label="Working\u{2026}" { (confirm) }
		},
	)
}

/// Each row opens its own confirmation: the dialog names the path it removes.
fn volume_list(base: &str, project: &str, view: &View) -> Markup {
	let mounted = view.mounted();
	let rows: Vec<Vec<Markup>> = mounted
		.iter()
		.map(|(v, path, read_only)| {
			let file = v.volume.kind == VolumeKind::File;
			let others: Vec<&str> = v
				.mounted_by
				.iter()
				.filter(|m| m.application_id != view.app.id)
				.map(|m| m.application.as_str())
				.collect();
			let kind = if file {
				"File \u{b7} encrypted".to_owned()
			} else if v.volume.kind == VolumeKind::Tmpfs {
				"tmpfs".to_owned()
			} else if let Some(source) = &v.volume.source {
				format!("{source} \u{b7} {}", view.app.server_name)
			} else {
				format!("Data \u{b7} {}", view.app.server_name)
			};
			let podman = v.volume.kind == VolumeKind::Data && v.volume.source.is_none();
			vec![
				html! {
					a class="ui-link break-all" href={ (project) "/volumes/" (v.volume.id) } { (v.volume.label) }
					@if podman { span class="ui-row-sub font-mono" { (v.volume.name) } }
				},
				html! { (badge(Tone::Neutral, &kind)) },
				html! { code class="font-mono break-all" { (path) } },
				html! { (badge(Tone::Neutral, if *read_only || file { "Read only" } else { "Read and write" })) },
				html! { @if others.is_empty() { "no one" } @else { (others.join(", ")) } },
				html! {
					@if view.removable(v) {
						(dialog_open_button(
							&format!("volume-delete-{}", v.volume.id),
							&button_class(Variant::Ghost, Size::Sm),
							&html! {
								@if view.owned(v) { (icon("trash-2")) "Delete" } @else { "Detach" }
								span class="sr-only" { " " (path) }
							},
						))
					}
				},
			]
		})
		.collect();
	html! {
		div id="volume-list" {
			@if mounted.is_empty() {
				(empty_state(
					"hard-drive",
					"No volumes yet.",
					Some("Without one, files written by the application are lost on every deploy."),
					None,
				))
			} @else {
				div class="ui-card-table" {
					(table("volume-table", "Volumes of this application", &["Volume", "Kind", "Mount path", "Access", "Shared with", ""], &rows))
				}
				@for (v, path, _) in mounted.iter().filter(|(v, ..)| view.removable(v)) {
					(delete_dialog(base, view, v, path))
				}
			}
		}
	}
}

/// The form that mounts a volume which exists already. `elsewhere` names the data volumes
/// that cannot be mounted here, with their servers.
fn attach_form(base: &str, view: &View, elsewhere: &[(String, String)]) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/volumes/attach"))
	);
	let choices: Vec<&Summary> = view
		.all
		.iter()
		.filter(|v| v.mounted_by.iter().all(|m| m.application_id != view.app.id))
		.filter(|v| v.volume.server_id.is_none_or(|s| s == view.app.server_id))
		.collect();
	card(&html! {
		(card_section("Attach an existing volume", Some("A shared volume that several applications write can corrupt its data: mount it read only where the application only reads."), None))
		(card_content(&html! {
			div id="volume-attach" class="flex flex-col gap-4" {
				@if choices.is_empty() {
					p class="ui-lede" { "No volumes to attach in this environment." }
				} @else {
					form class="flex flex-col gap-4" "data-on:submit"=(post) {
						label class=(LABEL) {
							"Volume"
							select class=(SELECT) required "data-bind:attach_volume" {
								button { selectedcontent {} }
								option value="" { "Choose a volume" }
								@for v in &choices {
									option value=(v.volume.id.to_string()) {
										(v.volume.label) " \u{b7} "
										@match v.volume.kind {
											VolumeKind::File => "File",
											VolumeKind::Tmpfs => "tmpfs",
											VolumeKind::Data => { "Data \u{b7} " (view.app.server_name) }
										}
									}
								}
							}
						}
						label class=(LABEL) {
							"Mount path"
							input class={ (INPUT) " font-mono" } type="text" required placeholder="/data" autocomplete="off" spellcheck="false" "data-bind:attach_path";
							span class="text-xs font-normal text-muted-foreground" { "Where the volume appears inside the container." }
						}
						div class="ui-check-row" {
							input id="attach-read-only" type="checkbox" class="cn-checkbox" "data-bind:attach_ro";
							label for="attach-read-only" class="ui-check-title" { "Read only" }
						}
						@if view.redeploys {
							p class="text-sm text-muted-foreground" { "Mounting redeploys the application: a brief downtime for one with a data volume." }
						}
						(form_error())
						div class="flex justify-end" {
							button type="submit" class=(button_class(Variant::Outline, Size::Md)) "data-indicator:_attaching" "data-attr:disabled"="$_attaching" {
								@if view.redeploys { "Attach and redeploy" } @else { "Attach" }
							}
						}
					}
				}
				@for (volume, server) in elsewhere {
					p class="cn-help" role="note" {
						strong { (volume) } " lives on " (server) " and " (view.app.name) " runs on " (view.app.server_name) ". Use a file volume, or move the app."
					}
				}
			}
		}))
	})
}

fn add_dialog(base: &str) -> Markup {
	let add = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/volumes"))
	);
	dialog(
		ADD,
		"Add a volume",
		None,
		&html! {
			form id="volume-add-form" class="flex flex-col gap-4" "data-on:submit"=(add) {
				(closer(ADD))
				label class=(LABEL) {
					"Mount path"
					input class={ (INPUT) " font-mono" } type="text" required autofocus placeholder="/data" autocomplete="off" spellcheck="false" "data-bind:volume_path";
					span class="text-xs font-normal text-muted-foreground" { "An absolute path inside the container, such as /var/lib/app." }
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="volume-add-form" class=(button_class(Variant::Default, Size::Md))
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Add volume" }
		},
	)
}

async fn elsewhere(s: &AppState, view: &View) -> Vec<(String, String)> {
	let mut out = Vec::new();
	for v in &view.all {
		if let Some(server) = v.volume.server_id.filter(|id| *id != view.app.server_id) {
			let name = podkit_core::servers::find(&s.db, server)
				.await
				.ok()
				.flatten()
				.map_or_else(|| "another server".to_owned(), |x| x.name);
			out.push((v.volume.label.clone(), name));
		}
	}
	out
}

async fn volumes_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	let (project, app) = load(&s, &ctx, project, app).await?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let view = View::load(&s, &ctx, project.id, app.clone())
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let backups = if view.mounted().is_empty() || !ctx.perms.can(Action::Read, Resource::Backup) {
		html! {}
	} else {
		let (views, destinations) = vb::views_for(&s, &ctx, project.id, Listing::App(app.id))
			.await
			.map_err(|e| error::page(&ctx, &e))?;
		vb::panel(
			&ctx,
			Kind::App,
			&format!("{base}/volumes"),
			&views,
			&destinations,
		)
	};
	let attach = if view.can_attach {
		attach_form(&base, &view, &elsewhere(&s, &view).await)
	} else {
		html! {}
	};

	let content = html! {
		div class="flex flex-col gap-6" data-signals=(json!({ "volume_path": "", "attach_volume": "", "attach_path": "", "attach_ro": false, "_error": "" }).to_string()) {
			@if view.can_add {
				div class="ui-page-actions" {
					(dialog_open_button(ADD, &button_class(Variant::Default, Size::Md), &html! { (icon("plus")) "Add a volume" }))
				}
			}
			(saved_slot(&ctx, &base, false))
			(card(&html! {
				(card_section("Mounted here", Some("Persistent storage mounted into the container. A volume keeps its files across deploys and is mounted from the next deploy on."), None))
				div class="ui-card-list" {
					div class="ui-card-slot" { (form_error()) }
					(volume_list(&base, &project_url(ctx.team.id, project.id), &view))
				}
			}))
			(attach)
			(backups)
			@if view.can_add { (add_dialog(&base)) }
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Volumes, &content).await)
}

/// The list and the form again, after a change.
async fn refreshed(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Result<(Markup, Markup), ServerError> {
	let view = applications::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
	let view = View::load(s, ctx, project, view).await?;
	let base = app_url(ctx.team.id, project, app);
	let list = volume_list(&base, &project_url(ctx.team.id, project), &view);
	let form = attach_form(&base, &view, &elsewhere(s, &view).await);
	Ok((list, form))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct VolumeSignals {
	volume_path: String,
	attach_volume: String,
	attach_path: String,
	attach_ro: bool,
}

/// The events of a change that went through.
fn changed(
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	(list, form): &(Markup, Markup),
	deployed: bool,
	message: &str,
) -> Response {
	let base = app_url(ctx.team.id, project, app);
	sse::patch(list)
		.and(sse::patch(form))
		.and(sse::patch(&saved_slot(ctx, &base, !deployed)))
		.and(sse::signals(
			&json!({ "volume_path": "", "attach_volume": "", "attach_path": "", "attach_ro": false, "_error": "" }),
		))
		.and(sse::toast(message))
		.into_response()
}

async fn volume_add(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<VolumeSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		volumes::create(
			&s.db,
			ctx.user.id,
			ctx.team.id,
			project,
			app,
			sig.volume_path.trim(),
		)
		.await?;
		refreshed(&s, &ctx, project, app).await
	}
	.await;
	match result {
		Ok(parts) => sse::patch(&parts.0)
			.and(sse::patch(&parts.1))
			.and(sse::patch(&saved_slot(
				&ctx,
				&app_url(ctx.team.id, project, app),
				true,
			)))
			.and(close_dialog(ADD))
			.and(sse::signals(&json!({ "volume_path": "", "_error": "" })))
			.and(sse::toast("Volume added"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn volume_attach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<VolumeSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		let id = sig
			.attach_volume
			.parse()
			.map(VolumeId)
			.map_err(|_| ServerError::Validation("Choose a volume.".to_owned()))?;
		volumes::attach(
			&s.db,
			ctx.user.id,
			ctx.team.id,
			project,
			app,
			id,
			sig.attach_path.trim(),
			sig.attach_ro,
		)
		.await?;
		let deployed = redeploy(&s, &ctx, project, &[app]).await? > 0;
		Ok::<_, ServerError>((refreshed(&s, &ctx, project, app).await?, deployed))
	}
	.await;
	match result {
		Ok((parts, deployed)) => changed(&ctx, project, app, &parts, deployed, "Volume attached"),
		Err(e) => error::action(&e),
	}
}

async fn volume_remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, VolumeId)>,
) -> Response {
	let result = async {
		let deleted = volumes::detach(&s, ctx.user.id, ctx.team.id, project, app, id).await?;
		let deployed = !deleted && redeploy(&s, &ctx, project, &[app]).await? > 0;
		Ok::<_, ServerError>((refreshed(&s, &ctx, project, app).await?, deployed, deleted))
	}
	.await;
	match result {
		Ok((parts, deployed, deleted)) => {
			let message = if deleted {
				"Volume deleted"
			} else {
				"Volume detached"
			};
			changed(&ctx, project, app, &parts, deployed, message)
		}
		// The dialog stays open and shows the reason; the row stays.
		Err(e) => sse::signals(&json!({ "_error": error::message(&e) })).into_response(),
	}
}
