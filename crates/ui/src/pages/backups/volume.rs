//! One volume's own page: who mounts it, what it is, a file volume's content, a data volume's
//! backups, and its removal. Browsing the files of a data volume is designed and coming later.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{
	BUTTON_OUTLINE, INPUT, LABEL, SELECT, Size, TEXTAREA, TabItem, Tone, Variant, badge,
	button_class, card, card_content, card_section, dialog, dialog_cancel, dialog_open_button,
	icon, later_empty, later_notice, table, tabs_with_soon,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::apps::redeploy;
use crate::pages::databases::{project_url, resource_head, when};
use crate::pages::volume_backups::{self as vb, Kind, Listing};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{
	ApplicationId, EnvironmentId, ProjectId, ServerId, TeamId, VolumeId, VolumeSourceId,
};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;
use podkit_core::volumes::service::{self as volumes, Change, Detail, NewStandalone};
use podkit_core::volumes::{Volume, VolumeKind};

const VOLUME: &str = "/teams/{team_id}/projects/{project_id}/volumes/{volume_id}";

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/volumes/new",
			post(new_volume),
		)
		.route(VOLUME, get(overview))
		.route(&format!("{VOLUME}/files"), get(files))
		.route(&format!("{VOLUME}/backups"), get(backups))
		.route(&format!("{VOLUME}/settings"), get(settings))
		.route(&format!("{VOLUME}/delete"), post(remove))
		.route(&format!("{VOLUME}/attach"), post(attach))
		.route(&format!("{VOLUME}/detach/{{app_id}}"), post(detach))
		.route(&format!("{VOLUME}/content"), post(save_content))
		.route(&format!("{VOLUME}/redeploy"), post(save_and_redeploy))
		.route(&format!("{VOLUME}/new-file"), post(new_file))
		.route(&format!("{VOLUME}/rename"), post(rename))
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

	/// Only a Podman volume has files to browse and something to back up.
	fn allowed(self, ctx: &TeamCtx, volume: &Volume) -> bool {
		let podman = volume.kind == VolumeKind::Data && volume.source_id.is_none();
		match self {
			Self::Overview | Self::Settings => true,
			Self::Files => podman,
			Self::Backups => podman && ctx.perms.can(Action::Read, Resource::Backup),
		}
	}
}

/// What a volume is, in one word of its heading, and its glyph.
pub(crate) fn kind_of(kind: VolumeKind, sourced: bool) -> (&'static str, &'static str) {
	match kind {
		VolumeKind::File => ("file", "file-text"),
		VolumeKind::Tmpfs => ("tmpfs", "layers"),
		VolumeKind::Data if sourced => ("folder", "hard-drive"),
		VolumeKind::Data => ("data", "hard-drive"),
	}
}

type VolumePath = Path<(TeamId, ProjectId, VolumeId)>;

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	volume: VolumeId,
) -> Result<(Project, Detail), Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let found = volumes::get(s, ctx.user.id, ctx.team.id, project.id, volume)
		.await
		.map_err(fail)?;
	Ok((project, found))
}

fn apps_word(n: usize) -> String {
	format!("{n} app{}", if n == 1 { "" } else { "s" })
}

fn page(ctx: &TeamCtx, project: &Project, detail: &Detail, tab: Tab, content: &Markup) -> Markup {
	let volume = &detail.summary.volume;
	let base = volume_url(ctx.team.id, project.id, volume.id);
	let name = volume.label.as_str();
	let file = volume.kind == VolumeKind::File;
	let (word, glyph) = kind_of(volume.kind, volume.source_id.is_some());
	let hrefs: Vec<(Tab, String)> = [Tab::Overview, Tab::Files, Tab::Backups, Tab::Settings]
		.into_iter()
		.filter(|t| t.allowed(ctx, volume))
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
	let mounts = detail.summary.mounted_by.len();
	let body = html! {
		div class="flex flex-col gap-6" {
			(resource_head(
				&html! { span class="ui-pick-icon" aria-hidden="true" { (icon(glyph)) } },
				&html! { "Volume \u{b7} " (word) },
				name,
				&html! { (badge(Tone::Neutral, &format!("{mounts} mount{}", if mounts == 1 { "" } else { "s" }))) },
				&html! {
					@if let Some(server) = &detail.server {
						span { (server) }
						@if let Some(source) = &volume.source {
							span class="ui-head-ref" { (source) "/" (volume.subpath) }
						} @else {
							span class="ui-head-ref" { (volume.name) }
						}
					} @else if let Some(mb) = volume.size_mb {
						span { (mb) " MB of memory, any server" }
					} @else {
						span { (volume.content_size) " bytes, any server" }
					}
				},
				None,
				&html! {
					div class="ui-app-actions" {
						@if !file && ctx.perms.can(Action::Create, Resource::Volume) && tab == Tab::Overview {
							a class=(BUTTON_OUTLINE) href="#new-file-volume" { (icon("file-text")) "New file volume" }
						}
						@if ctx.perms.can(Action::Update, Resource::Application) && tab == Tab::Overview {
							(dialog_open_button("attach-volume-dialog", &button_class(Variant::Default, Size::Md), &html! { (icon("plus")) "Attach to an app" }))
						}
					}
				},
			))
			(tabs_with_soon("Volume sections", &items, &["Files"]))
			(content)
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

fn dialog_error() -> Markup {
	html! {
		p class="text-sm text-destructive" role="alert" "data-show"="$_error" "data-text"="$_error" style="display: none" {}
	}
}

fn delete_dialog(base: &str, detail: &Detail) -> Markup {
	let post = format!("@post({})", js_string(&format!("{base}/delete")));
	let file = detail.summary.volume.kind == VolumeKind::File;
	dialog(
		"delete-volume-dialog",
		"Delete this volume?",
		None,
		&html! {
			div class="flex flex-col gap-3" {
				p {
					@if let Some(source) = &detail.summary.volume.source {
						strong { "This removes " (detail.summary.volume.label) " from podkit." }
						" The files in " (source) " are not deleted."
					} @else if detail.summary.volume.kind == VolumeKind::Tmpfs {
						strong { "This removes " (detail.summary.volume.label) "." }
					} @else if file {
						strong { "This permanently deletes the content of " (detail.summary.volume.label) "." }
					} @else {
						strong { "This permanently deletes all data in " (detail.summary.volume.label) "." }
						" The files are removed from " (detail.server.as_deref().unwrap_or("its server")) " and can't be recovered."
					}
				}
				(dialog_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(post)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" data-busy-label="Deleting\u{2026}" {
				@if detail.summary.volume.source.is_some() || detail.summary.volume.kind == VolumeKind::Tmpfs { "Delete volume" } @else { "Delete volume and its data" }
			}
		},
	)
}

fn danger(ctx: &TeamCtx, base: &str, detail: &Detail) -> Markup {
	let mounts = detail.summary.mounted_by.len();
	let name = &detail.summary.volume.label;
	html! {
		@if ctx.perms.can(Action::Delete, Resource::Volume) {
			div class="ui-danger-zone" {
				(card(&html! {
					(card_section("Danger zone", None, None))
					(card_content(&html! {
						div class="flex flex-wrap items-center justify-between gap-4" {
							div class="flex max-w-prose flex-col gap-1" {
								p class="text-sm font-medium" { "Delete " (name) }
								p class="text-sm text-muted-foreground" {
									@if mounts > 0 {
										(apps_word(mounts)) " still " (if mounts == 1 { "mounts" } else { "mount" }) " it. Detach first."
									} @else {
										@if detail.summary.volume.source.is_some() {
											"Nothing mounts it. The files stay in the source."
										} @else {
											"Nothing mounts it. Its content is deleted with it."
										}
									}
								}
							}
							@if mounts > 0 {
								button type="button" class=(button_class(Variant::Destructive, Size::Md)) disabled { (icon("trash-2")) "Delete volume" }
							} @else {
								(dialog_open_button(
									"delete-volume-dialog",
									&button_class(Variant::Destructive, Size::Md),
									&html! { (icon("trash-2")) "Delete volume" },
								))
							}
						}
					}))
				}))
			}
			@if mounts == 0 { (delete_dialog(base, detail)) }
		}
	}
}

fn mounted_by(ctx: &TeamCtx, project: &Project, base: &str, detail: &Detail) -> Markup {
	let can_detach = ctx.perms.can(Action::Update, Resource::Application);
	let project_base = project_url(ctx.team.id, project.id);
	let rows: Vec<Vec<Markup>> = detail
		.summary
		.mounted_by
		.iter()
		.map(|m| {
			let post = format!(
				"if (confirm({})) @post({})",
				js_string(&format!(
					"Detach {} from {}? The data stays; a running app is redeployed.",
					detail.summary.volume.label, m.application
				)),
				js_string(&format!("{base}/detach/{}", m.application_id))
			);
			let read_only = m.read_only || detail.summary.volume.kind == VolumeKind::File;
			vec![
				html! { a class="ui-link" href=(format!("{project_base}/apps/{}/volumes", m.application_id)) { (m.application) } },
				html! { span class="ui-mono break-all" { (m.mount_path) } },
				html! { (badge(Tone::Neutral, if read_only { "Read only" } else { "Read and write" })) },
				html! {
					@if can_detach {
						button type="button" class=(button_class(Variant::Ghost, Size::Sm)) "data-on:click"=(post) {
							"Detach" span class="sr-only" { " " (m.application) }
						}
					}
				},
			]
		})
		.collect();
	card(&html! {
		(card_section("Mounted by", Some("Detaching redeploys the app. The data stays."), None))
		(card_content(&html! {
			@if rows.is_empty() {
				p class="ui-lede" { "No application mounts this volume." }
			} @else {
				(table("volume-mounts", "Applications that mount this volume", &["App", "Mount path", "Access", ""], &rows))
			}
			@if detail.summary.volume.kind == VolumeKind::Data && rows.len() > 1 {
				p class="ui-hint" { "Several applications writing one volume can corrupt its data: mount it read only where an application only reads." }
			}
			(form_error())
		}))
	})
}

/// A text card for a file volume: the content of this one (`existing`), or a new one.
fn file_card(ctx: &TeamCtx, base: &str, detail: &Detail) -> Markup {
	let file = detail.summary.volume.kind == VolumeKind::File;
	if !file {
		if !ctx.perms.can(Action::Create, Resource::Volume) {
			return html! {};
		}
		let post = format!(
			"evt.preventDefault(); @post({})",
			js_string(&format!("{base}/new-file"))
		);
		return html! {
			div id="new-file-volume" {
				(card(&html! {
					(card_section("New file volume", Some("A file volume holds text, encrypted at rest, and mounts read only. It has no server, so apps anywhere can share it."), None))
					(card_content(&html! {
						form class="flex flex-col gap-4" "data-on:submit"=(post) {
							label class=(LABEL) { "Name" input class=(INPUT) type="text" required maxlength="60" placeholder="nginx.conf" "data-bind:file_name"; }
							label class=(LABEL) { "Content" textarea class=(TEXTAREA) rows="5" spellcheck="false" "data-bind:file_content" {} }
							(form_error())
							div class="flex justify-end" { button type="submit" class=(BUTTON_OUTLINE) { "Create" } }
						}
					}))
				}))
			}
		};
	}
	let Some(_) = &detail.content else {
		return card(&html! {
			(card_section("Content", None, None))
			(card_content(&html! { p class="ui-lede" { "Reading the content needs the permission to update volumes: it may hold secrets." } }))
		});
	};
	let save = format!("@post({})", js_string(&format!("{base}/content")));
	let save_and_redeploy = format!("@post({})", js_string(&format!("{base}/redeploy")));
	let mounts = detail.summary.mounted_by.len();
	card(&html! {
		(card_section("Content", Some("Encrypted at rest and mounted read only. A save changes what the next deploy of each app writes."), None))
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				label class=(LABEL) { "Content" textarea class={ (TEXTAREA) " font-mono" } rows="12" spellcheck="false" "data-bind:content" {} }
				(form_error())
				div class="flex flex-wrap justify-end gap-2" {
					button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(save) { "Save" }
					@if mounts > 0 && ctx.perms.can(Action::Create, Resource::Deployment) {
						button type="button" class=(button_class(Variant::Default, Size::Md)) "data-on:click"=(save_and_redeploy) { "Save and redeploy " (apps_word(mounts)) }
					}
				}
			}
		}))
	})
}

async fn attach_dialog(
	s: &AppState,
	ctx: &TeamCtx,
	base: &str,
	detail: &Detail,
) -> Result<Markup, ServerError> {
	if !ctx.perms.can(Action::Update, Resource::Application) {
		return Ok(html! {});
	}
	let volume = &detail.summary.volume;
	let apps: Vec<_> = applications::list_by_environment(&s.db, volume.environment_id)
		.await?
		.into_iter()
		.filter(|a| volume.server_id.is_none_or(|server| server == a.server_id))
		.filter(|a| {
			detail
				.summary
				.mounted_by
				.iter()
				.all(|m| m.application_id != a.id)
		})
		.collect();
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/attach"))
	);
	Ok(dialog(
		"attach-volume-dialog",
		"Attach to an app",
		None,
		&html! {
			form id="attach-volume-form" class="flex flex-col gap-4" "data-on:submit"=(post) {
				label class=(LABEL) {
					"App"
					select class=(SELECT) required "data-bind:attach_app" {
						button { selectedcontent {} }
						option value="" { "Choose an app" }
						@for app in &apps {
							option value=(app.id.to_string()) { (app.name) }
						}
					}
				}
				label class=(LABEL) {
					"Mount path"
					input class={ (INPUT) " font-mono" } type="text" required autocomplete="off" spellcheck="false" "data-bind:attach_path";
				}
				div class="ui-check-row" {
					input id="attach-volume-ro" type="checkbox" class="ui-checkbox" "data-bind:attach_ro";
					label for="attach-volume-ro" class="ui-check-title" { "Read only" }
				}
				p class="text-sm text-muted-foreground" {
					"A running app is redeployed. An app of another environment or, for a data volume, another server is not offered."
				}
				(dialog_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="attach-volume-form" class=(button_class(Variant::Default, Size::Md)) { "Attach" }
		},
	))
}

async fn overview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, detail) = load(&s, &ctx, project, volume).await?;
	let v = &detail.summary.volume;
	let base = volume_url(ctx.team.id, project.id, v.id);
	let file = v.kind == VolumeKind::File;
	let attach = attach_dialog(&s, &ctx, &base, &detail)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let signals = json!({
		"_error": "", "attach_app": "", "attach_ro": false,
		"attach_path": detail.summary.mounted_by.first().map_or("/data", |m| m.mount_path.as_str()),
		"content": detail.content.as_deref().unwrap_or_default(),
		"file_name": "", "file_content": "",
	});
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(mounted_by(&ctx, &project, &base, &detail))
			div class="ui-two" {
				(card(&html! {
					(card_section("About", None, None))
					(card_content(&html! {
						dl class="ui-facts ui-facts-col" {
							div { dt { "Kind" } dd {
								@match v.kind {
									VolumeKind::File => "File, encrypted at rest",
									VolumeKind::Tmpfs => "Memory that dies with the container",
									VolumeKind::Data if v.source_id.is_some() => "Folder of a volume source, on one server",
									VolumeKind::Data => "Data volume on one server",
								}
							} }
							@if let Some(source) = &v.source {
								div { dt { "Source" } dd { (source) } }
								div { dt { "Folder" } dd { code class="font-mono break-all" { "/" (v.subpath) } } }
								div { dt { "Backups" } dd { "None: the storage is the administrator's to back up." } }
							}
							@if let Some(mb) = v.size_mb { div { dt { "Size cap" } dd { (mb) " MB" } } }
							@if let Some(server) = &detail.server { div { dt { "Server" } dd { (server) } } }
							@if file { div { dt { "Size" } dd { (v.content_size) " bytes" } } }
							div { dt { "Created" } dd { (when(v.created_at)) } }
							div { dt { "Standalone" } dd { (if v.standalone { "Yes, kept when an app is deleted" } else { "No, it goes with its app unless another mounts it" }) } }
						}
					}))
				}))
				(file_card(&ctx, &base, &detail))
			}
			(danger(&ctx, &base, &detail))
			(attach)
		}
	};
	Ok(page(&ctx, &project, &detail, Tab::Overview, &content))
}

async fn files(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, detail) = load(&s, &ctx, project, volume).await?;
	let content = html! {
		div class="flex flex-col gap-6" {
			(later_notice("Browse, download and upload the files of a volume.", None))
			(card(&later_empty("file-text", "No files listed", "The folders and files of this volume will be listed here.")))
		}
	};
	Ok(page(&ctx, &project, &detail, Tab::Files, &content))
}

async fn backups(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, detail) = load(&s, &ctx, project, volume).await?;
	if !Tab::Backups.allowed(&ctx, &detail.summary.volume) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let (views, destinations) = vb::views_for(
		&s,
		&ctx,
		project.id,
		Listing::Volume(detail.summary.volume.id),
	)
	.await
	.map_err(|e| error::page(&ctx, &e))?;
	let base = format!("{}/volumes", project_url(ctx.team.id, project.id));
	let content = html! {
		div data-signals=(vb::signals().to_string()) {
			(vb::panel(&ctx, Kind::Volume, &base, &views, &destinations))
		}
	};
	Ok(page(&ctx, &project, &detail, Tab::Backups, &content))
}

async fn settings(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Markup, Response> {
	let (project, detail) = load(&s, &ctx, project, volume).await?;
	let v = &detail.summary.volume;
	let base = volume_url(ctx.team.id, project.id, v.id);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/rename"))
	);
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(json!({ "_error": "", "name": v.label }).to_string()) {
			(card(&html! {
				(card_section("Name", Some("Unique in its environment."), None))
				(card_content(&html! {
					form class="flex flex-col gap-4" "data-on:submit"=(post) {
						label class=(LABEL) { "Name" input class=(INPUT) type="text" required maxlength="60" "data-bind:name" disabled[!ctx.perms.can(Action::Update, Resource::Volume)]; }
						(form_error())
						@if ctx.perms.can(Action::Update, Resource::Volume) {
							div class="flex justify-end" { button type="submit" class=(BUTTON_OUTLINE) { "Save" } }
						}
					}
					@if v.kind == VolumeKind::Data && v.source_id.is_none() {
						dl class="ui-facts ui-facts-col" {
							div { dt { "Podman name" } dd { code { (v.name) } } }
						}
					}
				}))
			}))
			(danger(&ctx, &base, &detail))
		}
	};
	Ok(page(&ctx, &project, &detail, Tab::Settings, &content))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Signals {
	attach_app: String,
	attach_path: String,
	attach_ro: bool,
	content: String,
	file_name: String,
	file_content: String,
	name: String,
}

/// Reloads the page, so every part of it shows the change.
fn reload(url: &str, message: &str) -> Response {
	sse::toast(message).and(sse::redirect(url)).into_response()
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Response {
	match volumes::remove(&s, ctx.user.id, ctx.team.id, project, volume).await {
		Ok(_) => sse::redirect(&project_url(ctx.team.id, project)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn attach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		let app = sig
			.attach_app
			.parse()
			.map(ApplicationId)
			.map_err(|_| ServerError::Validation("Choose an app.".to_owned()))?;
		volumes::attach(
			&s.db,
			ctx.user.id,
			ctx.team.id,
			project,
			app,
			volume,
			sig.attach_path.trim(),
			sig.attach_ro,
		)
		.await?;
		redeploy(&s, &ctx, project, &[app]).await
	}
	.await;
	match result {
		Ok(_) => reload(&volume_url(ctx.team.id, project, volume), "Volume attached"),
		Err(e) => error::action(&e),
	}
}

async fn detach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume, app)): Path<(TeamId, ProjectId, VolumeId, ApplicationId)>,
) -> Response {
	let result = async {
		volumes::unlink(&s.db, ctx.user.id, ctx.team.id, project, app, volume).await?;
		redeploy(&s, &ctx, project, &[app]).await
	}
	.await;
	match result {
		Ok(_) => reload(&volume_url(ctx.team.id, project, volume), "Volume detached"),
		Err(e) => error::action(&e),
	}
}

async fn update_content(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	volume: VolumeId,
	content: String,
) -> Result<Detail, ServerError> {
	// A browser sends line ends as CRLF in forms; a config file wants them as typed.
	let change = Change {
		name: None,
		content: Some(content.replace("\r\n", "\n")),
	};
	volumes::update(s, ctx.user.id, ctx.team.id, project, volume, change).await
}

async fn save_content(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	match update_content(&s, &ctx, project, volume, sig.content).await {
		Ok(_) => sse::signals(&json!({ "_error": "" }))
			.and(sse::toast("Saved. Apps write it on their next deploy."))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn save_and_redeploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		let detail = update_content(&s, &ctx, project, volume, sig.content).await?;
		let apps: Vec<_> = detail
			.summary
			.mounted_by
			.iter()
			.map(|m| m.application_id)
			.collect();
		redeploy(&s, &ctx, project, &apps).await
	}
	.await;
	match result {
		Ok(n) => sse::signals(&json!({ "_error": "" }))
			.and(sse::toast(&format!("Saved. Redeploying {}.", apps_word(n))))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn new_file(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		let here = volumes::get(&s, ctx.user.id, ctx.team.id, project, volume).await?;
		let new = NewStandalone {
			environment_id: Some(here.summary.volume.environment_id),
			name: sig.file_name,
			kind: VolumeKind::File,
			server_id: None,
			content: Some(sig.file_content.replace("\r\n", "\n")),
			source_id: None,
			subpath: None,
			size_mb: None,
		};
		volumes::create_volume(&s, ctx.user.id, ctx.team.id, project, new).await
	}
	.await;
	match result {
		Ok(made) => reload(
			&volume_url(ctx.team.id, project, made.id),
			"File volume created",
		),
		Err(e) => error::action(&e),
	}
}

/// The environment page's "New volume": a Podman volume on a server, a folder of a granted
/// source, or memory.
pub(crate) async fn new_dialog(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	environment: EnvironmentId,
) -> Result<Markup, ServerError> {
	let team = ctx.team.id;
	let servers = podkit_core::servers::list_placeable(&s.db, team).await?;
	let offers = podkit_core::volume_sources::offers(&s.db, team).await?;
	let url = format!(
		"{}/volumes/new?environment={environment}",
		project_url(team, project)
	);
	let post = format!("evt.preventDefault(); @post({})", js_string(&url));
	let signals = json!({
		"nv_name": "", "nv_kind": "data", "nv_server": "", "nv_source": "",
		"nv_subpath": "", "nv_size": "64",
	});
	Ok(dialog(
		"new-volume-dialog",
		"New volume",
		None,
		&html! {
			form id="new-volume-form" class="flex flex-col gap-4" data-signals=(signals.to_string()) "data-on:submit"=(post) {
				label class=(LABEL) { "Name" input class=(INPUT) type="text" required maxlength="60" autocomplete="off" "data-bind:nv_name"; }
				label class=(LABEL) {
					"Kind"
					select class=(SELECT) "data-bind:nv_kind" {
						button { selectedcontent {} }
						option value="data" { "Data volume on a server" }
						@if !offers.is_empty() { option value="source" { "Folder of a volume source" } }
						option value="tmpfs" { "tmpfs: memory, gone with the container" }
					}
				}
				label class=(LABEL) data-show="$nv_kind === 'data'" {
					"Server"
					select class=(SELECT) "data-bind:nv_server" {
						button { selectedcontent {} }
						option value="" { "Choose a server" }
						@for server in &servers {
							option value=(server.id.to_string()) { (server.name) }
						}
					}
				}
				@if !offers.is_empty() {
					div class="flex flex-col gap-4" data-show="$nv_kind === 'source'" style="display: none" {
						label class=(LABEL) {
							"Source"
							select class=(SELECT) "data-bind:nv_source" {
								button { selectedcontent {} }
								option value="" { "Choose a source" }
								@for o in &offers {
									option value=(o.id.to_string()) {
										(o.name) " on " (o.server) @if o.read_only { ", read only" }
									}
								}
							}
						}
						label class=(LABEL) {
							"Subpath"
							input class={ (INPUT) " font-mono" } type="text" autocomplete="off" spellcheck="false" placeholder="uploads" "data-bind:nv_subpath";
						}
						p class="ui-hint" { "A folder inside the source, which you cannot leave. Empty only for a read-only source. The administrator backs it up." }
					}
				}
				label class=(LABEL) data-show="$nv_kind === 'tmpfs'" style="display: none" {
					"Size cap, MB"
					input class=(INPUT) type="number" min="1" max="65536" "data-bind:nv_size";
				}
				(dialog_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="new-volume-form" class=(button_class(Variant::Default, Size::Md)) { "Create" }
		},
	))
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(clippy::struct_field_names, reason = "the names of the page's signals")]
struct NewSignals {
	nv_name: String,
	nv_kind: String,
	nv_server: String,
	nv_source: String,
	nv_subpath: String,
	/// A number input's signal is a number once edited.
	nv_size: serde_json::Value,
}

#[derive(Deserialize)]
struct InEnvironment {
	environment: i64,
}

async fn new_volume(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(to): Query<InEnvironment>,
	ReadSignals(sig): ReadSignals<NewSignals>,
) -> Response {
	let mut new = NewStandalone {
		environment_id: Some(EnvironmentId(to.environment)),
		name: sig.nv_name,
		kind: VolumeKind::Data,
		server_id: None,
		content: None,
		source_id: None,
		subpath: None,
		size_mb: None,
	};
	match sig.nv_kind.as_str() {
		"tmpfs" => {
			new.kind = VolumeKind::Tmpfs;
			new.size_mb = sig
				.nv_size
				.as_i64()
				.and_then(|n| i32::try_from(n).ok())
				.or_else(|| sig.nv_size.as_str()?.parse().ok());
		}
		"source" => {
			new.source_id = sig.nv_source.parse().ok().map(VolumeSourceId);
			if new.source_id.is_none() {
				return error::action(&ServerError::Validation("Choose a source.".to_owned()));
			}
			new.subpath = Some(sig.nv_subpath);
		}
		_ => new.server_id = sig.nv_server.parse().ok().map(ServerId),
	}
	match volumes::create_volume(&s, ctx.user.id, ctx.team.id, project, new).await {
		Ok(made) => reload(&volume_url(ctx.team.id, project, made.id), "Volume created"),
		Err(e) => error::action(&e),
	}
}

async fn rename(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let change = Change {
		name: Some(sig.name),
		content: None,
	};
	match volumes::update(&s, ctx.user.id, ctx.team.id, project, volume, change).await {
		Ok(_) => reload(
			&format!("{}/settings", volume_url(ctx.team.id, project, volume)),
			"Saved",
		),
		Err(e) => error::action(&e),
	}
}
