//! One volume's own page: who mounts it, what it is, its backups and its removal. A volume
//! belongs to one application today, so attaching it elsewhere, browsing its files and file
//! volumes are designed and coming later.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use maud::{Markup, html};
use serde_json::json;

use crate::components::{
	BUTTON_OUTLINE, INPUT, LABEL, Size, TEXTAREA, TabItem, Tone, Variant, badge, button_class,
	card, card_content, card_section, dialog, dialog_cancel, dialog_open_button, icon,
	later_controls, later_empty, later_notice, soon_tag, table, tabs_with_soon,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::databases::{project_url, resource_head, when};
use crate::pages::volume_backups::{self as vb, Kind};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, TeamId, VolumeId};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;
use podkit_core::volume_backups::subject::Owner;
use podkit_core::volumes::service::{self as volumes, Placed};

const VOLUME: &str = "/teams/{team_id}/projects/{project_id}/volumes/{volume_id}";

pub fn router() -> Router<AppState> {
	Router::new()
		.route(VOLUME, get(overview))
		.route(&format!("{VOLUME}/files"), get(files))
		.route(&format!("{VOLUME}/backups"), get(backups))
		.route(&format!("{VOLUME}/settings"), get(settings))
		.route(&format!("{VOLUME}/delete"), post(remove))
}

/// The address of a volume's page.
pub(super) fn volume_url(team: TeamId, project: ProjectId, volume: VolumeId) -> String {
	format!("{}/volumes/{volume}", project_url(team, project))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
	Overview,
	Files,
	Backups,
	Settings,
}

impl Tab {
	const fn label(self) -> &'static str {
		match self {
			Self::Overview => "Overview",
			Self::Files => "Files",
			Self::Backups => "Backups",
			Self::Settings => "Settings",
		}
	}

	const fn path(self) -> &'static str {
		match self {
			Self::Overview => "",
			Self::Files => "/files",
			Self::Backups => "/backups",
			Self::Settings => "/settings",
		}
	}

	fn allowed(self, ctx: &TeamCtx) -> bool {
		self != Self::Backups || ctx.perms.can(Action::Read, Resource::Backup)
	}
}

type VolumePath = Path<(TeamId, ProjectId, VolumeId)>;

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	volume: VolumeId,
) -> Result<(Project, Placed), Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let found = volumes::find_in_project(&s.db, ctx.user.id, ctx.team.id, project.id, volume)
		.await
		.map_err(fail)?;
	Ok((project, found))
}

/// The last part of the mount path, which is what people call the volume.
fn short_name(volume: &Placed) -> &str {
	volume
		.mount_path
		.rsplit('/')
		.find(|part| !part.is_empty())
		.unwrap_or(&volume.mount_path)
}

fn page(ctx: &TeamCtx, project: &Project, volume: &Placed, tab: Tab, content: &Markup) -> Markup {
	let base = volume_url(ctx.team.id, project.id, volume.id);
	let name = short_name(volume);
	let hrefs: Vec<(Tab, String)> = [Tab::Overview, Tab::Files, Tab::Backups, Tab::Settings]
		.into_iter()
		.filter(|t| t.allowed(ctx))
		.map(|t| (t, format!("{base}{}", t.path())))
		.collect();
	let items: Vec<TabItem<'_>> = hrefs
		.iter()
		.map(|(t, href)| TabItem {
			label: t.label(),
			href,
			current: *t == tab,
		})
		.collect();
	let can_delete = ctx.perms.can(Action::Delete, Resource::Volume);
	// The dialog's buttons start on Cancel, and a refusal (the application is running) stays
	// inside it.
	let body = html! {
		div class="flex flex-col gap-6" data-signals=(json!({ "_error": "" }).to_string()) {
			(resource_head(
				&html! { span class="ui-pick-icon" aria-hidden="true" { (icon("hard-drive")) } },
				&html! { "Volume \u{b7} data" },
				name,
				&html! { (badge(Tone::Neutral, "1 mount")) },
				&html! {
					span { (volume.server) }
					span class="ui-head-ref" { (volume.name) }
				},
				None,
				&html! {
					div class="ui-app-actions" {
						button type="button" class=(BUTTON_OUTLINE) disabled { (icon("file-text")) "New file volume" (soon_tag()) }
						button type="button" class=(BUTTON_OUTLINE) disabled { (icon("plus")) "Attach to an app" (soon_tag()) }
					}
				},
			))
			(tabs_with_soon("Volume sections", &items, &["Files"]))
			(content)
			@if can_delete { (delete_dialog(&base, volume)) }
		}
	};
	let title = match tab {
		Tab::Overview => name.to_owned(),
		tab => format!("{} · {name}", tab.label()),
	};
	app_page(
		ctx,
		&title,
		&[
			("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
			(
				project.name.as_str(),
				Some(project_url(ctx.team.id, project.id)),
			),
			(name, None),
		],
		&body,
	)
}

fn delete_dialog(base: &str, volume: &Placed) -> Markup {
	let post = format!("@post({})", js_string(&format!("{base}/delete")));
	dialog(
		"delete-volume-dialog",
		"Delete this volume?",
		None,
		&html! {
			div class="flex flex-col gap-3" {
				p {
					strong { "This permanently deletes all data in " (volume.mount_path) " of " (volume.application) "." }
					" The files are removed from " (volume.server) " and can't be recovered. Stop " (volume.application) " first."
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_error" "data-text"="$_error" style="display: none" {}
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(post)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" data-busy-label="Deleting\u{2026}" { "Delete volume and its data" }
		},
	)
}

fn danger(ctx: &TeamCtx, volume: &Placed) -> Markup {
	html! {
		@if ctx.perms.can(Action::Delete, Resource::Volume) {
			div class="ui-danger-zone" {
				(card(&html! {
					(card_section("Danger zone", None, None))
					(card_content(&html! {
						div class="flex flex-wrap items-center justify-between gap-4" {
							div class="flex max-w-prose flex-col gap-1" {
								p class="text-sm font-medium" { "Delete " (short_name(volume)) }
								p class="text-sm text-muted-foreground" {
									(volume.application) " mounts it. Its files are deleted with it, and " (volume.application) " must be stopped first."
								}
							}
							(dialog_open_button(
								"delete-volume-dialog",
								&button_class(Variant::Destructive, Size::Md),
								&html! { (icon("trash-2")) "Delete volume" },
							))
						}
					}))
				}))
			}
		}
	}
}

async fn overview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, v) = load(&s, &ctx, project, volume).await?;
	let app = format!(
		"{}/apps/{}/volumes",
		project_url(ctx.team.id, project.id),
		v.application_id
	);
	let rows = vec![vec![
		html! { a class="ui-link" href=(app) { (v.application) } },
		html! { span class="ui-mono break-all" { (v.mount_path) } },
		html! { (badge(Tone::Neutral, "Read and write")) },
		html! {
			span class="inline-flex items-center gap-2" {
				button type="button" class=(button_class(Variant::Ghost, Size::Sm)) disabled { "Detach" }
				(soon_tag())
			}
		},
	]];
	let content = html! {
		div class="flex flex-col gap-6" {
			(card(&html! {
				(card_section("Mounted by", Some("A volume keeps its files across deploys."), None))
				(card_content(&table("volume-mounts", "Applications that mount this volume", &["App", "Mount path", "Access", ""], &rows)))
			}))
			div class="ui-two" {
				(card(&html! {
					(card_section("About", None, None))
					(card_content(&html! {
						dl class="ui-facts ui-facts-col" {
							div { dt { "Kind" } dd { "Data volume on one server" } }
							div { dt { "Server" } dd { (v.server) } }
							div { dt { "Created" } dd { (when(v.created_at)) } }
							div { dt { "Standalone" } dd { "No, it is deleted with " (v.application) } }
						}
					}))
				}))
				(card(&html! {
					(card_section("New file volume", Some("A file volume will hold text, encrypted at rest, and mount read only on any server."), Some(&soon_tag())))
					(card_content(&later_controls("file-volume", &html! {
						label class=(LABEL) { "Name" input class=(INPUT) type="text" disabled; }
						label class=(LABEL) { "Content" textarea class=(TEXTAREA) rows="5" disabled {} }
						div class="flex justify-end" { button type="button" class=(BUTTON_OUTLINE) disabled { "Save" } }
					})))
				}))
			}
			(danger(&ctx, &v))
		}
	};
	Ok(page(&ctx, &project, &v, Tab::Overview, &content))
}

async fn files(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, v) = load(&s, &ctx, project, volume).await?;
	let content = html! {
		div class="flex flex-col gap-6" {
			(later_notice("Browse, download and upload the files of a volume.", None))
			(card(&later_empty("file-text", "No files listed", "The folders and files of this volume will be listed here.")))
		}
	};
	Ok(page(&ctx, &project, &v, Tab::Files, &content))
}

async fn backups(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	if !Tab::Backups.allowed(&ctx) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let (project, v) = load(&s, &ctx, project, volume).await?;
	let (views, destinations) = vb::views_for(&s, &ctx, project.id, Owner::App(v.application_id))
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let views: Vec<_> = views
		.into_iter()
		.filter(|view| view.subject.volume_id == Some(v.id))
		.collect();
	// The application's own Volumes tab owns the section's routes, so its address is the base.
	let base = format!(
		"{}/apps/{}/volumes",
		project_url(ctx.team.id, project.id),
		v.application_id
	);
	let content = html! {
		div data-signals=(vb::signals().to_string()) {
			(vb::panel(&ctx, Kind::App, &base, &views, &destinations))
		}
	};
	Ok(page(&ctx, &project, &v, Tab::Backups, &content))
}

async fn settings(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, v) = load(&s, &ctx, project, volume).await?;
	let content = html! {
		div class="flex flex-col gap-6" {
			(card(&html! {
				(card_section("Name and path", Some("A volume is named by its mount path, which is set when it is added."), None))
				(card_content(&html! {
					dl class="ui-facts ui-facts-col" {
						div { dt { "Mount path" } dd { code { (v.mount_path) } } }
						div { dt { "Podman name" } dd { code { (v.name) } } }
					}
				}))
			}))
			(danger(&ctx, &v))
		}
	};
	Ok(page(&ctx, &project, &v, Tab::Settings, &content))
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Response {
	let result = async {
		let found =
			volumes::find_in_project(&s.db, ctx.user.id, ctx.team.id, project, volume).await?;
		volumes::remove(
			&s,
			ctx.user.id,
			ctx.team.id,
			project,
			found.application_id,
			volume,
		)
		.await?;
		Ok::<_, ServerError>(found)
	}
	.await;
	match result {
		Ok(found) => sse::redirect(&format!(
			"{}/apps/{}/volumes",
			project_url(ctx.team.id, project),
			found.application_id
		))
		.into_response(),
		Err(e) => sse::signals(&json!({ "_error": error::message(&e) })).into_response(),
	}
}
