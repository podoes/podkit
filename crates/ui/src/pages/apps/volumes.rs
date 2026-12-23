//! The Volumes page: persistent storage mounted into the container.
//!
//! Deleting a volume deletes its files, so each row has a confirmation dialog that says so
//! and starts on Cancel. A failure (the agent unreachable, the application still running) is
//! shown inside the dialog, which stays open, and the row stays.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{AppPath, Tab, app_url, close_dialog, closer, load, page, project_url, saved_slot};
use crate::components::{
	INPUT, LABEL, SELECT, Size, Tone, Variant, badge, button_class, card, card_section, dialog,
	dialog_cancel, dialog_open_button, empty_state, icon, later_controls, later_notice, table,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::volume_backups::{self as vb, Kind};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service as applications;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, ProjectId, TeamId, VolumeId};
use podkit_core::state::AppState;
use podkit_core::volume_backups::subject::Owner;
use podkit_core::volumes::Volume;
use podkit_core::volumes::service as volumes;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/volumes",
			get(volumes_page).post(volume_add),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/volumes/{volume_id}/delete",
			post(volume_remove),
		)
}

/// The add dialog's id.
const ADD: &str = "volume-add";

fn delete_dialog(base: &str, volume: &Volume) -> Markup {
	let id = format!("volume-delete-{}", volume.id);
	let post = format!(
		"@post({})",
		js_string(&format!("{base}/volumes/{}/delete", volume.id))
	);
	dialog(
		&id,
		"Delete this volume?",
		None,
		&html! {
			div class="flex flex-col gap-3" {
				p {
					strong { "This permanently deletes all data in " (volume.mount_path) "." }
					" The files are removed from the server and can't be recovered. The application must be stopped first."
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_error" "data-text"="$_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" { button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Cancel" } }
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(post)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" data-busy-label="Deleting\u{2026}" { "Delete volume and its data" }
		},
	)
}

/// Each row opens its own confirmation: the dialog names the path it deletes.
fn volume_list(
	base: &str,
	project: &str,
	volumes: &[Volume],
	server: &str,
	can_delete: bool,
) -> Markup {
	let rows: Vec<Vec<Markup>> = volumes
		.iter()
		.map(|volume| {
			vec![
				html! { a class="ui-link break-all" href={ (project) "/volumes/" (volume.id) } { (volume.name) } },
				// Every volume is a data volume on the application's own server, mounted to be
				// written to; file and shared volumes are still to come.
				html! { (badge(Tone::Neutral, &format!("Data \u{b7} {server}"))) },
				html! { code class="font-mono break-all" { (volume.mount_path) } },
				html! { (badge(Tone::Neutral, "Read and write")) },
				html! {
					@if can_delete {
						(dialog_open_button(
							&format!("volume-delete-{}", volume.id),
							&button_class(Variant::Ghost, Size::Sm),
							&html! { (icon("trash-2")) "Delete" span class="sr-only" { " " (volume.mount_path) } },
						))
					}
				},
			]
		})
		.collect();
	html! {
		div id="volume-list" {
			@if volumes.is_empty() {
				(empty_state(
					"hard-drive",
					"No volumes yet.",
					Some("Without one, files written by the application are lost on every deploy."),
					None,
				))
			} @else {
				div class="ui-card-table" {
					(table("volume-table", "Volumes of this application", &["Volume", "Kind", "Mount path", "Access", ""], &rows))
				}
				@if can_delete {
					@for volume in volumes { (delete_dialog(base, volume)) }
				}
			}
		}
	}
}

/// The design's way to mount a volume that already exists, shown and not yet working.
fn attach_later() -> Markup {
	html! {
		section class="ui-box" aria-labelledby="attach-title" {
			h2 id="attach-title" class="ui-box-title" { "Attach an existing volume" }
			(later_notice(
				"Volumes will be created on their own and mounted into several applications, read and write or read only.",
				Some(&html! { "add a volume here; it belongs to this application." }),
			))
			(later_controls("volume-attach", &html! {
				div class="flex flex-col gap-4" {
					label class=(LABEL) {
						"Volume"
						select class=(SELECT) {
							button { selectedcontent {} }
							option { "No volumes to attach" }
						}
					}
					label class=(LABEL) {
						"Mount path"
						input class={ (INPUT) " font-mono" } type="text" placeholder="/data/cache";
					}
					div class="ui-check-row" {
						input id="attach-read-only" type="checkbox" class="ui-checkbox";
						label for="attach-read-only" class="ui-check-title" { "Read only" }
					}
					div class="flex justify-end" {
						button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Attach and redeploy" }
					}
				}
			}))
		}
	}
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

/// The name of the server the application, and so its volumes, live on. Blank if the lookup
/// fails, which must not undo the change that was just made.
async fn server_of(s: &AppState, ctx: &TeamCtx, project: ProjectId, app: ApplicationId) -> String {
	applications::get(&s.db, ctx.user.id, ctx.team.id, project, app)
		.await
		.map(|a| a.server_name)
		.unwrap_or_default()
}

async fn volumes_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	let (project, app) = load(&s, &ctx, project, app).await?;
	let list = volumes::list(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let can_create = ctx.perms.can(Action::Create, Resource::Volume);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Volume);
	let backups = if list.is_empty() || !ctx.perms.can(Action::Read, Resource::Backup) {
		html! {}
	} else {
		let (views, destinations) = vb::views_for(&s, &ctx, project.id, Owner::App(app.id))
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

	let content = html! {
		div class="flex flex-col gap-6" data-signals=(json!({ "volume_path": "", "_error": "" }).to_string()) {
			@if can_create {
				div class="ui-page-actions" {
					(dialog_open_button(ADD, &button_class(Variant::Default, Size::Md), &html! { (icon("plus")) "Add a volume" }))
				}
			}
			(saved_slot(&ctx, &base, false))
			(card(&html! {
				(card_section("Mounted here", Some("Persistent storage mounted into the container. A volume keeps its files across deploys and is mounted from the next deploy on."), None))
				div class="ui-card-list" {
					div class="ui-card-slot" { (form_error()) }
					(volume_list(&base, &project_url(ctx.team.id, project.id), &list, &app.server_name, can_delete))
				}
			}))
			(backups)
			@if can_create { (attach_later()) }
			@if can_create { (add_dialog(&base)) }
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Volumes, &content).await)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct VolumeSignals {
	volume_path: String,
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
		volumes::list(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(list) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::Volume);
			let server = server_of(&s, &ctx, project, app).await;
			sse::patch(&volume_list(
				&base,
				&project_url(ctx.team.id, project),
				&list,
				&server,
				can_delete,
			))
			.and(sse::patch(&saved_slot(&ctx, &base, true)))
			.and(close_dialog(ADD))
			.and(sse::signals(&json!({ "volume_path": "", "_error": "" })))
			.and(sse::toast("Volume added"))
			.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn volume_remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, VolumeId)>,
) -> Response {
	let result = async {
		volumes::remove(&s, ctx.user.id, ctx.team.id, project, app, id).await?;
		volumes::list(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(list) => {
			let base = app_url(ctx.team.id, project, app);
			let can_delete = ctx.perms.can(Action::Delete, Resource::Volume);
			let server = server_of(&s, &ctx, project, app).await;
			sse::patch(&volume_list(
				&base,
				&project_url(ctx.team.id, project),
				&list,
				&server,
				can_delete,
			))
			.and(sse::patch(&saved_slot(&ctx, &base, true)))
			.and(sse::signals(&json!({ "_error": "" })))
			.and(sse::toast("Volume deleted"))
			.into_response()
		}
		// The dialog stays open and shows the reason; the row stays.
		Err(e) => sse::signals(&json!({ "_error": error::message(&e) })).into_response(),
	}
}
