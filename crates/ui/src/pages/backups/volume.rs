//! One volume's own page: who mounts it, what it is, a file volume's content, a data volume's
//! backups, and its removal. Browsing the files of a data volume is designed and coming later.

use crate::act;
use crate::error::Fail;
use crate::fmt;
use crate::pages::project_url;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input, SelectField, TextArea};
use chadcn_components::key_value::{KeyValue, Layout};
use datastar::axum::ReadSignals;
use maud::Render;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{
	Confirm, TabItem, Tone, badge, dialog, glyph, icon, later_empty, later_notice, table,
	tabs_with_soon,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, crumbs, form_error};
use crate::pages::apps::redeploy;
use crate::pages::databases::resource_head;
use crate::pages::volume_backups::{self as vb, Kind, Listing};
use crate::{error, sse};
use podkit_core::applications;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId, VolumeId};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;
use podkit_core::volumes::service::{self as volumes, Change, Detail, NewStandalone};
use podkit_core::volumes::{Volume, VolumeKind};

const VOLUME: &str = "/teams/{team_id}/projects/{project_id}/volumes/{volume_id}";

pub fn router() -> Router<AppState> {
	Router::new()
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
pub(crate) fn volume_url(team: TeamId, project: ProjectId, volume: VolumeId) -> String {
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

fn page(ctx: &TeamCtx, project: &Project, detail: &Detail, tab: Tab, content: &Markup) -> Markup {
	let volume = &detail.summary.volume;
	let base = volume_url(ctx.team.id, project.id, volume.id);
	let name = volume.label.as_str();
	let file = volume.kind == VolumeKind::File;
	let (word, mark) = kind_of(volume.kind, volume.source_id.is_some());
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
				&html! { span class="ui-pick-icon" aria-hidden="true" { (icon(mark)) } },
				&html! { "Volume \u{b7} " (word) },
				name,
				&html! { (badge(Tone::Neutral, &fmt::counted(mounts, "mount"))) },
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
							(Button::link("New file volume", "#new-file-volume").icon(glyph("file-text")))
						}
						@if ctx.perms.can(Action::Update, Resource::Application) && tab == Tab::Overview {
							(Button::new("Attach to an app")
								.variant(Variant::Primary)
								.icon(glyph("plus"))
								.opens(Id::new("attach-volume-dialog")))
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
	app_page(ctx, &title, &crumbs(ctx, project, [(name, None)]), &body)
}

fn delete_dialog(base: &str, detail: &Detail) -> Markup {
	let post = act::post(&format!("{base}/delete"));
	let file = detail.summary.volume.kind == VolumeKind::File;
	let kept =
		detail.summary.volume.source.is_some() || detail.summary.volume.kind == VolumeKind::Tmpfs;
	let verb = if kept {
		"Delete volume"
	} else {
		"Delete volume and its data"
	};
	Confirm::new("delete-volume-dialog", "Delete this volume?", verb, post)
		.stacked()
		.body(html! {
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
		})
		.error("_error")
		.keep("Cancel")
		.no_autofocus()
		.busy_label("Deleting\u{2026}")
		.render()
}

fn danger(ctx: &TeamCtx, base: &str, detail: &Detail) -> Markup {
	if !ctx.perms.can(Action::Delete, Resource::Volume) {
		return html! {};
	}
	let mounts = detail.summary.mounted_by.len();
	let name = &detail.summary.volume.label;
	let delete = Button::new("Delete volume")
		.variant(Variant::DangerSolid)
		.icon(glyph("trash-2"));
	let delete = if mounts > 0 {
		delete.disabled(true)
	} else {
		delete.opens(Id::new("delete-volume-dialog"))
	};
	let body = html! {
		div class="flex flex-wrap items-center justify-between gap-4" {
			div class="flex max-w-prose flex-col gap-1" {
				p class="text-sm font-medium" { "Delete " (name) }
				p class="text-sm text-muted-foreground" {
					@if mounts > 0 {
						(fmt::counted(mounts, "app")) " still " (if mounts == 1 { "mounts" } else { "mount" }) " it. Detach first."
					} @else {
						@if detail.summary.volume.source.is_some() {
							"Nothing mounts it. The files stay in the source."
						} @else {
							"Nothing mounts it. Its content is deleted with it."
						}
					}
				}
			}
			(delete)
		}
	};
	html! {
		div class="ui-danger-zone" { (Card::new().title("Danger zone").body(body)) }
		@if mounts == 0 { (delete_dialog(base, detail)) }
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
			let post = act::post(&format!("{base}/detach/{}", m.application_id)).confirmed(&format!(
				"Detach {} from {}? The data stays; a running app is redeployed.",
				detail.summary.volume.label, m.application
			));
			let read_only = m.read_only || detail.summary.volume.kind == VolumeKind::File;
			vec![
				html! { a class="ui-link" href=(format!("{project_base}/apps/{}/volumes", m.application_id)) { (m.application) } },
				html! { span class="ui-mono break-all" { (m.mount_path) } },
				html! { (badge(Tone::Neutral, if read_only { "Read only" } else { "Read and write" })) },
				html! {
					@if can_detach {
						(Button::new("Detach")
							.variant(Variant::Ghost)
							.size(Size::Small)
							.attr("data-on:click", post)
							.trailing(html! { span class="sr-only" { " " (m.application) } }))
					}
				},
			]
		})
		.collect();
	let body = html! {
		div class="flex flex-col gap-4" {
		@if rows.is_empty() {
			p class="ui-lede" { "No application mounts this volume." }
		} @else {
			(table("volume-mounts", "Applications that mount this volume", &["App", "Mount path", "Access", ""], &rows))
		}
		@if detail.summary.volume.kind == VolumeKind::Data && rows.len() > 1 {
			p class="cn-help" { "Several applications writing one volume can corrupt its data: mount it read only where an application only reads." }
		}
		(form_error())
		}
	};
	Card::new()
		.title("Mounted by")
		.description("Detaching redeploys the app. The data stays.")
		.body(body)
		.render()
}

/// A content box of a file volume, in the monospace face and left as typed.
fn content_area<'a>(id: &'a str, signal: &'static str, rows: u8) -> TextArea<'a> {
	TextArea::new(Label("Content"), id)
		.rows(rows)
		.class("font-mono text-sm")
		.attr("spellcheck", "false")
		.attr("data-bind", signal)
}

/// A text card for a file volume: the content of this one (`existing`), or a new one.
fn file_card(ctx: &TeamCtx, base: &str, detail: &Detail) -> Markup {
	let file = detail.summary.volume.kind == VolumeKind::File;
	if !file {
		if !ctx.perms.can(Action::Create, Resource::Volume) {
			return html! {};
		}
		let post = act::submit(&format!("{base}/new-file"));
		let form = html! {
			form class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				(Input::new(Label("Name"), "file_name")
					.required()
					.placeholder("nginx.conf")
					.attr("maxlength", 60)
					.flag("data-bind:file_name"))
				(content_area("file_content", "file_content", 5))
				(form_error())
				div class="flex justify-end" { (Button::new("Create").submit()) }
			}
		};
		return html! {
			div id="new-file-volume" {
				(Card::new()
					.title("New file volume")
					.description("A file volume holds text, encrypted at rest, and mounts read only. It has no server, so apps anywhere can share it.")
					.body(form))
			}
		};
	}
	let Some(_) = &detail.content else {
		return Card::new()
			.title("Content")
			.body(html! { p class="ui-lede" { "Reading the content needs the permission to update volumes: it may hold secrets." } })
			.render();
	};
	let save = act::post(&format!("{base}/content"));
	let save_and_redeploy = act::post(&format!("{base}/redeploy"));
	let mounts = detail.summary.mounted_by.len();
	let redeploy_label = format!("Save and redeploy {}", fmt::counted(mounts, "app"));
	let body = html! {
		div class="flex flex-col gap-4" {
			(content_area("content", "content", 12))
			(form_error())
			div class="flex flex-wrap justify-end gap-2" {
				(Button::new("Save").attr("data-on:click", save))
				@if mounts > 0 && ctx.perms.can(Action::Create, Resource::Deployment) {
					(Button::new(&redeploy_label)
						.variant(Variant::Primary)
						.attr("data-on:click", save_and_redeploy))
				}
			}
		}
	};
	Card::new()
		.title("Content")
		.description("Encrypted at rest and mounted read only. A save changes what the next deploy of each app writes.")
		.body(body)
		.render()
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
	let post = act::submit(&format!("{base}/attach"));
	let ids: Vec<String> = apps.iter().map(|a| a.id.to_string()).collect();
	let app_select = ids.iter().zip(&apps).fold(
		SelectField::new(Label("App"), "attach_app").option("", "Choose an app"),
		|select, (id, app)| select.option(id, &app.name),
	);
	Ok(dialog(
		"attach-volume-dialog",
		"Attach to an app",
		None,
		&html! {
			form id="attach-volume-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				(app_select.required().flag("data-bind:attach_app"))
				(Input::new(Label("Mount path"), "attach_path")
					.required()
					.autocomplete("off")
					.class("font-mono")
					.attr("spellcheck", "false")
					.flag("data-bind:attach_path"))
				(Checkbox::new(Label("Read only"), "attach_ro")
					.id("attach-volume-ro")
					.flag("data-bind:attach_ro"))
				p class="text-sm text-muted-foreground" {
					"A running app is redeployed. An app of another environment or, for a data volume, another server is not offered."
				}
				(form_error())
			}
		},
		&html! {
			(Button::new("Cancel").closes(Id::new("attach-volume-dialog")))
			(Button::new("Attach")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "attach-volume-form"))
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
	let about = html! {
		(KeyValue::new()
			.layout(Layout::Beside)
			.row("Kind", html! {
				@match v.kind {
					VolumeKind::File => "File, encrypted at rest",
					VolumeKind::Tmpfs => "Memory that dies with the container",
					VolumeKind::Data if v.source_id.is_some() => "Folder of a volume source, on one server",
					VolumeKind::Data => "Data volume on one server",
				}
			})
			.maybe_row("Source", v.source.as_ref().map(|source| html! { (source) }))
			.maybe_row("Folder", v.source.as_ref().map(|_| html! { code class="font-mono" { "/" (v.subpath) } }))
			.maybe_row("Backups", v.source.as_ref().map(|_| html! { "None: the storage is the administrator's to back up." }))
			.maybe_row("Size cap", v.size_mb.map(|mb| html! { (mb) " MB" }))
			.maybe_row("Server", detail.server.as_ref().map(|server| html! { (server) }))
			.maybe_row("Size", file.then(|| html! { (v.content_size) " bytes" }))
			.row("Created", html! { (fmt::utc(v.created_at)) })
			.row("Standalone", html! { (if v.standalone { "Yes, kept when an app is deleted" } else { "No, it goes with its app unless another mounts it" }) }))
	};
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(mounted_by(&ctx, &project, &base, &detail))
			div class="ui-two" {
				(Card::new().title("About").body(about))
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
			(Card::new().body(later_empty("file-text", "No files listed", "The folders and files of this volume will be listed here.")))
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
	let post = act::submit(&format!("{base}/rename"));
	let can_update = ctx.perms.can(Action::Update, Resource::Volume);
	let rename = html! {
		div class="flex flex-col gap-4" {
		form class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
			(Input::new(Label("Name"), "name")
				.required()
				.disabled(!can_update)
				.attr("maxlength", 60)
				.flag("data-bind:name"))
			(form_error())
			@if can_update {
				div class="flex justify-end" { (Button::new("Save").submit()) }
			}
		}
		@if v.kind == VolumeKind::Data && v.source_id.is_none() {
			(KeyValue::new()
				.layout(Layout::Above)
				.row("Podman name", html! { code { (v.name) } }))
		}
		}
	};
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(json!({ "_error": "", "name": v.label }).to_string()) {
			(Card::new().title("Name").description("Unique in its environment.").body(rename))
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
fn reload(url: &str, message: &str) -> Events {
	sse::toast(message).and(sse::redirect(url))
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
) -> Result<Events, Fail> {
	volumes::remove(&s, ctx.user.id, ctx.team.id, project, volume).await?;
	Ok(sse::redirect(&project_url(ctx.team.id, project)))
}

async fn attach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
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
	redeploy(&s, &ctx, project, &[app]).await?;
	Ok(reload(
		&volume_url(ctx.team.id, project, volume),
		"Volume attached",
	))
}

async fn detach(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume, app)): Path<(TeamId, ProjectId, VolumeId, ApplicationId)>,
) -> Result<Events, Fail> {
	volumes::unlink(&s.db, ctx.user.id, ctx.team.id, project, app, volume).await?;
	redeploy(&s, &ctx, project, &[app]).await?;
	Ok(reload(
		&volume_url(ctx.team.id, project, volume),
		"Volume detached",
	))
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
) -> Result<Events, Fail> {
	update_content(&s, &ctx, project, volume, sig.content).await?;
	Ok(sse::error("").and(sse::toast("Saved. Apps write it on their next deploy.")))
}

async fn save_and_redeploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let detail = update_content(&s, &ctx, project, volume, sig.content).await?;
	let apps: Vec<_> = detail
		.summary
		.mounted_by
		.iter()
		.map(|m| m.application_id)
		.collect();
	let n = redeploy(&s, &ctx, project, &apps).await?;
	Ok(sse::error("").and(sse::toast(&format!(
		"Saved. Redeploying {}.",
		fmt::counted(n, "app")
	))))
}

async fn new_file(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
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
	let made = volumes::create_volume(&s, ctx.user.id, ctx.team.id, project, new).await?;
	Ok(reload(
		&volume_url(ctx.team.id, project, made.id),
		"File volume created",
	))
}

async fn rename(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, volume)): VolumePath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let change = Change {
		name: Some(sig.name),
		content: None,
	};
	volumes::update(&s, ctx.user.id, ctx.team.id, project, volume, change).await?;
	Ok(reload(
		&format!("{}/settings", volume_url(ctx.team.id, project, volume)),
		"Saved",
	))
}
