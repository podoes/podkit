//! The Backups section of a volume, on the application's Volumes tab and the stack's
//! Volumes tab: where the volume is backed up to, when, how many are kept, whether its
//! owner is stopped for the copy, the history with **Restore** and **Delete**, and
//! **Back up now**.
//!
//! One card per volume, all patched in place by their own id (`vb-<volume>`) and
//! re-fetched every few seconds while a backup or restore runs. The three dialogs
//! (settings, restore, delete) exist once per page and are pointed at a volume by the
//! `vb_url` signal, which the volume's own buttons set before they open one.
//!
//! A restore replaces files, so the service refuses it unless the volume's mount path
//! or compose name is typed; the dialog only asks for it. S3 secrets never get here:
//! the page names a destination and nothing else about it.

use crate::act;
use crate::error::Fail;
use crate::fmt;
use crate::sse::Events;
use axum::Router;
use axum::extract::State;
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::{Input, SelectField};
use chadcn_components::menu::{Item, Menu};
use datastar::axum::ReadSignals;
use maud::Render;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::components::{
	Confirm, Status as Shape, closer, dialog, empty_state, glyph, signal_error, table,
};
use crate::extract::TeamCtx;
use crate::pages::apps::chrome;
use crate::pages::databases::schedule_hint;
use crate::sse;
use crate::status::{Status, poll as poll_when};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::backups::BackupStatus;
use podkit_core::ids::{ApplicationId, BackupTargetId, ProjectId, StackId, TeamId, VolumeId};
use podkit_core::state::AppState;
use podkit_core::volume_backups::service::{self, Entry, RestoreInput, SettingsInput, View};
use podkit_core::volume_backups::subject::Vol;
use podkit_core::volume_backups::{Consistency, Restore, RestoreMode, VolRoute};

const APP: &str =
	"/teams/{team_id}/projects/{project_id}/apps/{app_id}/volumes/{volume_id}/backups";
const STACK: &str =
	"/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups";
const VOLUME: &str = "/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups";

/// Whose volumes a page shows.
#[derive(Clone, Copy)]
pub enum Listing {
	App(ApplicationId),
	Stack(StackId),
	/// One data volume, on its own page.
	Volume(VolumeId),
}

/// What the volumes belong to, for the words on the page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	App,
	Stack,
	Volume,
}

impl Kind {
	const fn owner(self) -> &'static str {
		match self {
			Self::App => "The application",
			Self::Stack => "The stack",
			Self::Volume => "Every application that mounts it",
		}
	}

	const fn new_volume_label(self) -> &'static str {
		match self {
			Self::App => "Mount path of the new volume",
			Self::Stack | Self::Volume => "Name of the new volume",
		}
	}

	const fn new_volume_hint(self) -> &'static str {
		match self {
			Self::App => "/restored",
			Self::Stack | Self::Volume => "restored-data",
		}
	}
}

pub fn router() -> Router<AppState> {
	let mut router = Router::new();
	for base in [APP, STACK, VOLUME] {
		router = router
			.route(base, post(back_up))
			.route(&format!("{base}/list"), get(poll))
			.route(&format!("{base}/settings"), post(save_settings))
			.route(&format!("{base}/schedule"), post(schedule_preview))
			.route(&format!("{base}/{{backup_id}}/restore"), post(restore))
			.route(&format!("{base}/{{backup_id}}/delete"), post(remove));
	}
	router
}

/// The signals the section and its dialogs read; a page puts them on the element
/// that holds the section.
#[must_use]
pub fn signals() -> Value {
	json!({
		"vb_url": "", "vb_target": "", "vb_schedule": "", "vb_keep": "", "vb_consistency": "live",
		"vb_backup": "", "vb_label": "", "vb_when": "", "vb_confirm": "", "vb_mode": "same",
		"vb_new": "", "_vb_error": "", "_vb_close": "", "_vb_note": "",
	})
}

/// The id of a volume in a url and in the section's element id: an application's volume
/// id, or a stack volume's compose name.
fn ident(v: &View) -> String {
	v.subject
		.volume_id
		.map_or_else(|| v.subject.label.clone(), |id| id.0.to_string())
}

/// `…/volumes/<volume>/backups` of the volume in `volumes_base` (`…/volumes`).
fn volume_url(volumes_base: &str, v: &View) -> String {
	format!("{volumes_base}/{}/backups", ident(v))
}

/// The same url for a request's route, for the handlers that answer with a section.
fn route_url(ctx: &TeamCtx, route: &VolRoute) -> String {
	let team = ctx.team.id;
	match &route.vol {
		Vol::App { app, volume } => format!(
			"/teams/{team}/projects/{}/apps/{app}/volumes/{volume}/backups",
			route.project
		),
		Vol::Stack { stack, key } => format!(
			"/teams/{team}/projects/{}/stacks/{stack}/volumes/{key}/backups",
			route.project
		),
		Vol::Volume(volume) => format!(
			"/teams/{team}/projects/{}/volumes/{volume}/backups",
			route.project
		),
	}
}

const fn shape(status: BackupStatus) -> Shape {
	match status {
		BackupStatus::Queued => Shape::Pending,
		BackupStatus::Running => Shape::Building,
		BackupStatus::Succeeded => Shape::Running,
		BackupStatus::Failed => Shape::Failed,
	}
}

const fn consistency_word(c: Consistency) -> &'static str {
	match c {
		Consistency::Live => "Live: it keeps running",
		Consistency::Stop => "Stopped for the copy",
	}
}

// --- the section --------------------------------------------------------------------------

fn history_actions(ctx: &TeamCtx, url: &str, v: &View, entry: &Entry) -> Markup {
	let backup = &entry.backup;
	let can_restore = ctx.perms.can(Action::Update, Resource::Volume)
		&& backup.status == BackupStatus::Succeeded
		&& backup.target_id.is_some();
	let can_remove = ctx.perms.can(Action::Delete, Resource::Backup) && !backup.status.in_flight();
	let label = fmt::utc(backup.created_at);
	let open = |dialog: &str| {
		act::set("vb_url", url)
			.set("vb_backup", &backup.id.0.to_string())
			.set("vb_label", &v.subject.label)
			.set("vb_when", &label)
			.set("vb_confirm", "")
			.set("vb_mode", "same")
			.set("vb_new", "")
			.set("_vb_error", "")
			.open(dialog)
	};
	let restore = open("vb-restore-dialog");
	let delete = open("vb-delete-dialog");
	if !(can_restore || can_remove) {
		return html! {};
	}
	let id = format!("vb-menu-{}", backup.id.0);
	let name = format!("Actions for the backup of {label}");
	let mut menu = Menu::new(Id::new(&id), Label(&name))
		.icon_only(glyph("ellipsis"))
		.class("ui-menu-trigger");
	if can_restore {
		menu = menu.item(
			Item::button("Restore")
				.icon(glyph("rotate-ccw"))
				.opens(Id::new("vb-restore-dialog"))
				.attr("aria-haspopup", "dialog")
				.attr("data-on:click", restore),
		);
	}
	if can_remove {
		menu = menu.item(
			Item::button("Delete")
				.icon(glyph("trash-2"))
				.danger()
				.opens(Id::new("vb-delete-dialog"))
				.attr("aria-haspopup", "dialog")
				.attr("data-on:click", delete),
		);
	}
	menu.render()
}

fn status_cell(entry: &Entry) -> Markup {
	let backup = &entry.backup;
	html! {
		div class="ui-stat-cell" {
			(chrome::dot(shape(backup.status), Status::label(backup.status)))
			@if let Some(message) = &backup.error {
				p class="ui-cell-err" { (message) }
			}
			@if let Some(warning) = &backup.warning {
				p class="cn-help" { (warning) }
			}
			@if backup.status == BackupStatus::Succeeded && backup.target_id.is_none() {
				p class="cn-help" { "Its destination was deleted, so this backup can't be restored." }
			}
		}
	}
}

fn size_cell(entry: &Entry) -> Markup {
	let backup = &entry.backup;
	html! {
		div class="ui-stat-cell" {
			span class="whitespace-nowrap" { (backup.size_bytes.map_or_else(|| "\u{2014}".to_owned(), fmt::binary_size)) }
			@if let (Some(entries), Some(sha)) = (backup.entries, &backup.sha256) {
				span class="cn-help" title=(sha) { (entries) " items \u{b7} sha256 " code { (sha.get(..12).unwrap_or(sha)) } }
			}
		}
	}
}

fn restore_line(r: &Restore) -> Markup {
	let how = match r.mode {
		RestoreMode::Same => "into the same volume",
		RestoreMode::New => "into a new volume",
	};
	html! {
		li {
			(r.status.label()) " " (how) " \u{b7} " (fmt::utc(r.created_at))
			@if let Some(error) = &r.error {
				" \u{b7} " span class="text-destructive" { (error) }
			}
		}
	}
}

/// The card of one volume.
#[must_use]
pub fn section(ctx: &TeamCtx, url: &str, v: &View) -> Markup {
	let can_start = ctx.perms.can(Action::Create, Resource::Backup);
	let can_configure = ctx.perms.can(Action::Update, Resource::Backup);
	let in_flight = v.entries.iter().any(|e| e.backup.status.in_flight())
		|| v.restores.iter().any(|r| !r.status.is_final());
	let policy = v.policy.as_ref();
	let consistency = policy.map_or(Consistency::Live, |p| p.consistency);
	let keep = policy.map_or(podkit_core::volume_backups::DEFAULT_KEEP, |p| p.keep);
	let schedule = policy.and_then(|p| p.schedule.as_deref());

	let start = act::post(url);
	let target = policy
		.and_then(|p| p.target_id)
		.map_or(String::new(), |t| t.0.to_string());
	let settings = act::set("vb_url", url)
		.set("vb_target", &target)
		.set("vb_schedule", schedule.unwrap_or(""))
		.set("vb_keep", &keep.to_string())
		.set("vb_consistency", consistency.as_str())
		.set("_vb_error", "")
		.then(&act::post(&format!("{url}/schedule")))
		.open("vb-settings-dialog");
	let action = html! {
		div class="flex flex-wrap items-center gap-2" {
			@if can_start {
				@match &v.can_start {
					Ok(()) => (Button::new("Back up now")
						.size(Size::Small)
						.icon(glyph("archive"))
						.attr("data-on:click", start)
						.flag("data-indicator:_vb_starting")
						.attr("data-attr:disabled", "$_vb_starting")),
					Err(why) => p class="cn-help ui-card-why" { (why) "." },
				}
			}
			@if can_configure {
				(Button::new("Settings")
					.size(Size::Small)
					.icon(glyph("settings"))
					.opens(Id::new("vb-settings-dialog"))
					.attr("data-on:click", settings))
			}
		}
	};

	let rows: Vec<Vec<Markup>> = v
		.entries
		.iter()
		.map(|entry| {
			vec![
				html! { span class="whitespace-nowrap" { (fmt::utc(entry.backup.created_at)) } },
				html! { (fmt::trigger(entry.triggered_by.as_deref(), entry.backup.triggered_by.is_some())) },
				size_cell(entry),
				status_cell(entry),
				history_actions(ctx, url, v, entry),
			]
		})
		.collect();
	let id = ident(v);
	let title = format!("Backups \u{b7} {}", v.subject.label);
	let body = html! {
		div class="flex flex-col gap-4" {
		dl class="ui-facts ui-vb-facts" {
			div {
				dt { "Destination" }
				dd { (v.target_name.as_deref().unwrap_or("None")) }
			}
			div {
				dt { "Schedule (cron, UTC)" }
				dd {
					@if let Some(schedule) = schedule { code { (schedule) } } @else { "None" }
					@if let Some(next) = v.next_runs.first() { " \u{b7} next " (fmt::utc(*next)) }
				}
			}
			div {
				dt { "Kept" }
				dd { (keep) }
			}
			div {
				dt { "While backing up" }
				dd { (consistency_word(consistency)) }
			}
		}
		@if v.entries.is_empty() {
			(empty_state("archive", "No backups yet.", Some("A backup is a compressed copy of this volume's files, stored in the destination. Back one up now or set a schedule."), None))
		} @else {
			(table(&format!("vb-table-{id}"), &format!("Backups of {}", v.subject.label), &["Started", "Trigger", "Size", "Status", ""], &rows))
		}
		@if !v.restores.is_empty() {
			div {
				p class="cn-help" { "Restores" }
				ul class="cn-help" { @for r in &v.restores { (restore_line(r)) } }
			}
		}
		(poll_when(&format!("{url}/list"), in_flight))
		}
	};
	html! {
		div id={ "vb-" (id) } {
			(Card::new().title(&title).action(action).body(body))
		}
	}
}

// --- the dialogs --------------------------------------------------------------------------

fn preset(label: &str, cron: &str, preview: &act::Js) -> Markup {
	let click = act::set("vb_schedule", cron).then(preview);
	Button::new(label)
		.size(Size::Small)
		.attr("data-on:click", click)
		.render()
}

fn settings_dialog(
	team: TeamId,
	destinations: &[(BackupTargetId, String)],
	can_add: bool,
) -> Markup {
	let save = act::on_submit(&act::post_at("vb_url", "settings"));
	let preview = act::post_at("vb_url", "schedule");
	let destinations: Vec<(String, &str)> = destinations
		.iter()
		.map(|(target, name)| (target.0.to_string(), name.as_str()))
		.collect();
	let destination = destinations.iter().fold(
		SelectField::new(Label("Destination"), "vb_target").option("", "None"),
		|select, (value, name)| select.option(value, name),
	);
	let backup_targets = format!("/teams/{team}/backup-targets");
	let destination = if can_add {
		destination
			.help(html! { a class="ui-link" href=(backup_targets) { "Add an S3 destination" } })
	} else {
		destination
	};
	dialog(
		"vb-settings-dialog",
		"Volume backups",
		Some("Where this volume is backed up, when, and how many copies are kept."),
		&html! {
			(closer("_vb_close", "vb-settings-dialog"))
			form id="vb-settings-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
				(destination.flag("autofocus").flag("data-bind:vb_target"))
				(Input::new(Label("Schedule (cron, UTC)"), "vb_schedule")
					.autocomplete("off")
					.placeholder("0 3 * * *")
					.class("font-mono")
					.attr("spellcheck", "false")
					.flag("data-bind:vb_schedule")
					.attr("data-on:input__debounce.400ms", &preview))
				(schedule_hint(None))
				div class="ui-chips" role="group" aria-label="Schedule presets" {
					(preset("Every hour", "0 * * * *", &preview))
					(preset("Daily at 03:00", "0 3 * * *", &preview))
					(preset("Weekly, Sunday 03:00", "0 3 * * 0", &preview))
				}
				(Input::new(Label("Backups to keep"), "vb_keep")
					.autocomplete("off")
					.placeholder("7")
					.attr("inputmode", "numeric")
					.flag("data-bind:vb_keep"))
				(SelectField::new(Label("While backing up"), "vb_consistency")
					.option("live", "Live: keep it running (default)")
					.option("stop", "Stop it during the backup")
					.help("Live reads the files as they are, so something that writes while it is read can end up inconsistent in the copy; the backup says when that may have happened. Stopping takes a short downtime for a consistent copy.")
					.flag("data-bind:vb_consistency"))
				(signal_error("_vb_error"))
			}
		},
		&html! {
			(Button::new("Cancel").closes(Id::new("vb-settings-dialog")))
			(Button::new("Save")
				.variant(Variant::Primary)
				.icon(glyph("save"))
				.submit()
				.attr("form", "vb-settings-form")
				.flag("data-indicator:_vb_saving")
				.attr("data-attr:disabled", "$_vb_saving"))
		},
	)
}

fn restore_dialog(kind: Kind) -> Markup {
	let action = act::post_row_at("vb_url", "vb_backup", "restore");
	// The button stays off until the path or name matches; the service checks it again.
	let off =
		act::fixed("$vb_confirm !== $vb_label || ($vb_mode === 'new' && $vb_new.trim() === '')");
	Confirm::new("vb-restore-dialog", "Restore this backup?", "Restore", action)
		.closes_on("_vb_close")
		.stacked()
		.body(html! {
			p {
				"Restoring the backup from " strong "data-text"="$vb_when" {} " writes its files back."
			}
			(SelectField::new(Label("Restore"), "vb_mode")
				.option("same", "Into this volume, replacing its files")
				.option("new", "Into a new volume, leaving this one alone")
				.flag("data-bind:vb_mode"))
			p class="font-medium text-destructive" "data-show"="$vb_mode === 'same'" {
				"Everything in this volume now is deleted first. " (kind.owner()) " is stopped while the files are written and started again after."
			}
			div "data-show"="$vb_mode === 'new'" style="display: none" {
				(Input::new(Label(kind.new_volume_label()), "vb_new")
					.autocomplete("off")
					.placeholder(kind.new_volume_hint())
					.class("font-mono")
					.attr("spellcheck", "false")
					.attr("autocapitalize", "off")
					.flag("data-bind:vb_new"))
			}
			p {
				"Type " strong class="break-all" "data-text"="$vb_label" {} " to confirm."
			}
			div class="ui-bare" {
				(Input::new(Label("Volume name"), "vb_confirm")
					.autocomplete("off")
					.attr("spellcheck", "false")
					.attr("autocapitalize", "off")
					.flag("data-bind:vb_confirm"))
			}
		})
		.error("_vb_error")
		.keep("Cancel")
		.quiet()
		.busy("_vb_restoring")
		.disabled_when(off)
		.render()
}

fn delete_dialog() -> Markup {
	Confirm::new(
		"vb-delete-dialog",
		"Delete this backup?",
		"Delete backup",
		act::post_row_at("vb_url", "vb_backup", "delete"),
	)
	.description("Its file is removed from the destination. This can't be undone.")
	.closes_on("_vb_close")
	.body(html! { p { "The backup from " strong "data-text"="$vb_when" {} "." } })
	.error("_vb_error")
	.busy("_vb_deleting")
	.render()
}

/// Every volume's card and the three dialogs, for a Volumes tab. `volumes_base` is the
/// tab's own url (`…/apps/<id>/volumes`); `destinations` the names of the team's S3
/// destinations. A volume list that is empty renders nothing at all.
#[must_use]
pub fn panel(
	ctx: &TeamCtx,
	kind: Kind,
	volumes_base: &str,
	views: &[View],
	destinations: &[(BackupTargetId, String)],
) -> Markup {
	if views.is_empty() {
		return html! {};
	}
	let can_restore = ctx.perms.can(Action::Update, Resource::Volume);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Backup);
	let can_configure = ctx.perms.can(Action::Update, Resource::Backup);
	html! {
		div class="flex flex-col gap-6" data-signals=(signals().to_string()) {
			(signal_error("_vb_note"))
			@for v in views { (section(ctx, &volume_url(volumes_base, v), v)) }
			@if can_configure { (settings_dialog(ctx.team.id, destinations, ctx.perms.can(Action::Create, Resource::Backup))) }
			@if can_restore { (restore_dialog(kind)) }
			@if can_delete { (delete_dialog()) }
		}
	}
}

// --- actions ------------------------------------------------------------------------------

async fn refreshed(
	s: &AppState,
	ctx: &TeamCtx,
	route: &VolRoute,
) -> Result<Markup, podkit_core::error::ServerError> {
	let view = service::overview(s, ctx.user.id, ctx.team.id, route.project, &route.vol).await?;
	Ok(section(ctx, &route_url(ctx, route), &view))
}

async fn back_up(State(s): State<AppState>, ctx: TeamCtx, route: VolRoute) -> Result<Events, Fail> {
	let card = async {
		service::create(&s, ctx.user.id, ctx.team.id, route.project, &route.vol).await?;
		refreshed(&s, &ctx, &route).await
	}
	.await
	.map_err(Fail::signal("_vb_note"))?;
	Ok(sse::patch(&card).and(sse::signals(&json!({ "_vb_note": "" }))))
}

async fn poll(State(s): State<AppState>, ctx: TeamCtx, route: VolRoute) -> Result<Events, Fail> {
	let card = refreshed(&s, &ctx, &route)
		.await
		.map_err(Fail::signal("_vb_note"))?;
	Ok(sse::patch(&card))
}

fn number(value: &Value) -> Option<i64> {
	match value {
		Value::Number(n) => n.as_i64(),
		Value::String(s) => s.trim().parse().ok(),
		_ => None,
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the fields are the page's `vb_` signals"
)]
struct SettingsSignals {
	vb_target: Value,
	vb_schedule: String,
	vb_keep: Value,
	vb_consistency: String,
}

impl SettingsSignals {
	fn input(&self) -> Result<SettingsInput, podkit_core::error::ServerError> {
		let keep = match &self.vb_keep {
			Value::String(s) if s.trim().is_empty() => None,
			Value::Null => None,
			other => Some(
				number(other)
					.and_then(|n| i32::try_from(n).ok())
					.ok_or_else(|| {
						podkit_core::error::ServerError::Validation(
							"keep must be a whole number of backups".to_owned(),
						)
					})?,
			),
		};
		Ok(SettingsInput {
			target_id: number(&self.vb_target).map(BackupTargetId),
			schedule: Some(self.vb_schedule.trim().to_owned()).filter(|s| !s.is_empty()),
			keep,
			consistency: Consistency::parse(&self.vb_consistency),
		})
	}
}

async fn save_settings(
	State(s): State<AppState>,
	ctx: TeamCtx,
	route: VolRoute,
	ReadSignals(sig): ReadSignals<SettingsSignals>,
) -> Result<Events, Fail> {
	let card = async {
		let input = sig.input()?;
		service::save_settings(
			&s,
			ctx.user.id,
			ctx.team.id,
			route.project,
			&route.vol,
			input,
		)
		.await?;
		refreshed(&s, &ctx, &route).await
	}
	.await
	.map_err(Fail::signal("_vb_error"))?;
	Ok(sse::patch(&card)
		.and(sse::signals(
			&json!({ "_vb_error": "", "_vb_close": "vb-settings-dialog" }),
		))
		.and(sse::toast("Backup settings saved")))
}

async fn schedule_preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	route: VolRoute,
	ReadSignals(sig): ReadSignals<SettingsSignals>,
) -> Result<Events, Fail> {
	let schedule = sig.vb_schedule.trim();
	if schedule.is_empty() {
		return Ok(sse::patch(&schedule_hint(None)));
	}
	let runs = service::preview_schedule(
		&s,
		ctx.user.id,
		ctx.team.id,
		route.project,
		&route.vol,
		schedule,
	)
	.await
	.map_err(Fail::signal("_vb_note"))?;
	Ok(sse::patch(&schedule_hint(Some(&runs))))
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the fields are the page's `vb_` signals"
)]
struct RestoreSignals {
	vb_confirm: String,
	vb_mode: String,
	vb_new: String,
}

async fn restore(
	State(s): State<AppState>,
	ctx: TeamCtx,
	route: VolRoute,
	ReadSignals(sig): ReadSignals<RestoreSignals>,
) -> Result<Events, Fail> {
	let mode = if sig.vb_mode == "new" {
		RestoreMode::New
	} else {
		RestoreMode::Same
	};
	let card = async {
		let backup = route.backup()?;
		service::restore(
			&s,
			ctx.user.id,
			ctx.team.id,
			route.project,
			&route.vol,
			backup,
			RestoreInput {
				mode,
				new_volume: Some(sig.vb_new.clone()).filter(|n| !n.trim().is_empty()),
				confirm: sig.vb_confirm.clone(),
			},
		)
		.await?;
		refreshed(&s, &ctx, &route).await
	}
	.await
	.map_err(Fail::signal("_vb_error"))?;
	Ok(sse::patch(&card)
		.and(sse::signals(&json!({
			"_vb_error": "", "vb_confirm": "", "vb_new": "", "_vb_close": "vb-restore-dialog",
		})))
		.and(sse::toast("Restore queued")))
}

async fn remove(State(s): State<AppState>, ctx: TeamCtx, route: VolRoute) -> Result<Events, Fail> {
	let card = async {
		let backup = route.backup()?;
		service::remove(
			&s,
			ctx.user.id,
			ctx.team.id,
			route.project,
			&route.vol,
			backup,
		)
		.await?;
		refreshed(&s, &ctx, &route).await
	}
	.await
	.map_err(Fail::signal("_vb_error"))?;
	Ok(sse::patch(&card)
		.and(sse::signals(
			&json!({ "_vb_error": "", "_vb_close": "vb-delete-dialog" }),
		))
		.and(sse::toast("Backup deleted")))
}

/// What the Volumes tab of an application or stack needs to draw its backup cards.
///
/// # Errors
/// The service's: not allowed, or not found.
pub async fn views_for(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	owner: Listing,
) -> Result<(Vec<View>, Vec<(BackupTargetId, String)>), podkit_core::error::ServerError> {
	let views = match owner {
		Listing::App(app) => {
			service::overviews_of_application(s, ctx.user.id, ctx.team.id, project, app).await?
		}
		Listing::Stack(stack) => {
			service::overviews_of_stack(s, ctx.user.id, ctx.team.id, project, stack).await?
		}
		Listing::Volume(volume) => {
			service::overviews_of_volume(s, ctx.user.id, ctx.team.id, project, volume).await?
		}
	};
	let destinations = if ctx.perms.can(Action::Update, Resource::Backup) {
		service::destinations(s, ctx.user.id, ctx.team.id).await?
	} else {
		Vec::new()
	};
	Ok((views, destinations))
}
