//! S3 destinations (team settings): the buckets a team's databases and volumes are backed up
//! to, a dialog that adds one after a connection test, and a table of what is backed up when.
//!
//! The secret key is write-only: the form posts it once, and no page, signal or response
//! ever carries it back. The test button sends the same signals as the add button and stores
//! nothing.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;

use super::history;
use crate::components::{
	BUTTON, BUTTON_OUTLINE, CHECKBOX, INPUT, LABEL, LogoSize, SELECT, Size, Variant, button_class,
	card, card_content, card_section, dialog, dialog_open_button, empty_state, icon, logo,
	soon_tag, table, unchecked_mark,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::apps::chrome;
use crate::pages::databases::{database_url, recent, when};
use crate::pages::stacks::stack_url;
use crate::sse::js_string;
use crate::status::Status;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::backups::coverage::{self, Covered, Owner};
use podkit_core::backups::service as backups;
use podkit_core::backups::targets::service::{self as targets, CreateInput};
use podkit_core::backups::{BackupStatus, BackupTarget};
use podkit_core::ids::{BackupTargetId, DatabaseId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/backup-targets",
			get(targets_page).post(create_target),
		)
		.route("/teams/{team_id}/backup-targets/test", post(test_target))
		.route(
			"/teams/{team_id}/backup-targets/{target_id}/delete",
			post(remove_target),
		)
}

fn targets_url(team: TeamId) -> String {
	format!("/teams/{team}/backup-targets")
}

// --- providers ----------------------------------------------------------------------------

/// Who runs the bucket, as far as the endpoint says. Only the mark and the name depend on
/// it; every provider speaks the same S3 API.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
	Aws,
	R2,
	Garage,
	Other,
}

impl Provider {
	const ALL: [Self; 4] = [Self::Aws, Self::R2, Self::Garage, Self::Other];

	fn of(endpoint: &str, region: &str) -> Self {
		let host = endpoint.to_ascii_lowercase();
		if host.contains("amazonaws.com") {
			Self::Aws
		} else if host.contains("r2.cloudflarestorage.com") {
			Self::R2
		} else if host.contains("garage") || region.eq_ignore_ascii_case("garage") {
			Self::Garage
		} else {
			Self::Other
		}
	}

	const fn key(self) -> &'static str {
		match self {
			Self::Aws => "aws",
			Self::R2 => "r2",
			Self::Garage => "garage",
			Self::Other => "other",
		}
	}

	const fn label(self) -> &'static str {
		match self {
			Self::Aws => "Amazon S3",
			Self::R2 => "Cloudflare R2",
			Self::Garage => "Garage",
			Self::Other => "Other S3-compatible",
		}
	}

	const fn blurb(self) -> &'static str {
		match self {
			Self::Aws => "Virtual-host addressing",
			Self::R2 => "Region \"auto\"",
			Self::Garage => "Self-hosted, path-style",
			Self::Other => "Any S3 API, path-style",
		}
	}

	/// The mark: a brand logo where podkit has one, else a drawn icon.
	fn mark(self) -> Markup {
		match self {
			Self::Aws => icon_tile("cloud"),
			Self::R2 => logo("cloudflare", LogoSize::Md),
			Self::Garage => logo("Garage", LogoSize::Md),
			Self::Other => icon_tile("hard-drive"),
		}
	}
}

fn icon_tile(name: &str) -> Markup {
	html! { span class="ui-pick-icon" aria-hidden="true" { (icon(name)) } }
}

/// The signals a provider card sets: what is usual for that provider.
fn preset(provider: Provider) -> &'static str {
	match provider {
		Provider::Aws => "$_provider = 'aws'; $region = 'us-east-1'; $path_style = false",
		Provider::R2 => "$_provider = 'r2'; $region = 'auto'; $path_style = false",
		Provider::Garage => "$_provider = 'garage'; $region = 'garage'; $path_style = true",
		Provider::Other => "$_provider = 'other'; $region = 'us-east-1'; $path_style = true",
	}
}

// --- the page -----------------------------------------------------------------------------

/// One destination as a table row: what it is, where it points and how many schedules use it.
fn destination_row(target: &BackupTarget, covered: &[Covered], can_delete: bool) -> Vec<Markup> {
	let provider = Provider::of(&target.endpoint, &target.region);
	let using = covered.iter().filter(|c| c.target == Some(target.id));
	let affected: Vec<String> = using
		.clone()
		.map(|c| match &c.volume {
			Some(volume) => format!("{} ({volume})", c.name),
			None => c.name.clone(),
		})
		.collect();
	let affects = if affected.is_empty() {
		"Nothing backs up to it now.".to_owned()
	} else {
		format!("Stops backing up: {}.", affected.join(", "))
	};
	let open = format!(
		"$_del_id = {}; $_del_name = {}; $_del_affects = {}; $_delete_error = ''; el.commandForElement || document.getElementById('delete-target-dialog').showModal()",
		js_string(&target.id.0.to_string()),
		js_string(&target.name),
		js_string(&affects)
	);
	let scheduled = using.clone().filter(|c| c.schedule.is_some()).count();
	let used = match scheduled {
		0 if using.count() > 0 => "Manual backups".to_owned(),
		0 => "Nothing yet".to_owned(),
		1 => "1 schedule".to_owned(),
		n => format!("{n} schedules"),
	};
	vec![
		html! {
			div class="ui-svc" data-provider=(provider.key()) {
				(provider.mark())
				div class="ui-svc-id" {
					span class="ui-svc-name" { (target.name) }
					span class="ui-hint font-normal" { (provider.label()) }
				}
			}
		},
		html! {
			span class="ui-mono break-words" { (target.endpoint) }
			@if target.path_style { small { "path-style" } }
			small class="break-all" { "key " span class="ui-mono" { (target.access_key_id) } }
		},
		html! {
			(target.bucket)
			small { "region " (target.region) }
			@if !target.prefix.is_empty() { small class="ui-mono" { (target.prefix) } }
		},
		html! { span class="whitespace-nowrap" { (used) } },
		// podkit tries a destination when it is added and keeps no later check.
		html! { (unchecked_mark("Not checked")) },
		html! {
			@if can_delete {
				button type="button" class=(button_class(Variant::Ghost, Size::Icon)) aria-label={ "Delete " (target.name) }
					command="show-modal" commandfor="delete-target-dialog" aria-haspopup="dialog" "data-on:click"=(open) {
					(icon("trash-2"))
				}
			}
		},
	]
}

/// Where a database or volume is configured: its Backups tab, or its owner's Volumes tab.
fn covered_url(team: TeamId, c: &Covered) -> String {
	match c.owner {
		Owner::Database(id) => format!("{}/backups", database_url(team, c.project, id)),
		Owner::Application(id) => match c.volume_id {
			Some(volume) => super::volume::volume_url(team, c.project, volume),
			None => format!("/teams/{team}/projects/{}/apps/{id}/volumes", c.project),
		},
		Owner::Stack(id) => format!("{}/volumes", stack_url(team, c.project, id.0)),
		Owner::Volume(id) => super::volume::volume_url(team, c.project, id),
	}
}

/// One database or volume: its schedule, retention and newest backup. Restoring and setting a
/// schedule happen on its own page, so the buttons link there.
fn schedule_row(ctx: &TeamCtx, c: &Covered) -> Vec<Markup> {
	let url = covered_url(ctx.team.id, c);
	let data = match c.owner {
		Owner::Database(_) => Resource::Database,
		Owner::Application(_) | Owner::Stack(_) | Owner::Volume(_) => Resource::Volume,
	};
	let restore = c.restorable && ctx.perms.can(Action::Update, data);
	let add = c.schedule.is_none() && ctx.perms.can(Action::Update, Resource::Backup);
	let button = button_class(Variant::Outline, Size::Sm);
	// A database restores here, in a panel under the tables; a volume on its own page.
	let restore_url = match c.owner {
		Owner::Database(id) => format!("{}?restore={id}#restore", targets_url(ctx.team.id)),
		_ if c.volume_id.is_some() => format!("{url}/backups"),
		_ => url.clone(),
	};
	vec![
		html! {
			div class="ui-svc-id" {
				a class="ui-link" href=(url) { (c.name) }
				span class="ui-hint font-normal" {
					@match &c.volume {
						Some(volume) => { "Volume " span class="ui-mono" { (volume) } },
						None => "Database",
					}
				}
			}
		},
		html! {
			@match &c.schedule {
				Some(schedule) => span class="ui-mono whitespace-nowrap" { (schedule) },
				None => span class="text-muted-foreground" { "No schedule" },
			}
		},
		html! {
			@if c.schedule.is_some() {
				span class="whitespace-nowrap" { (c.keep) " backups" }
			} @else {
				span class="text-muted-foreground" { "\u{2014}" }
			}
		},
		html! {
			@match c.last {
				Some(last) => {
					(chrome::dot(history::shape(last.status), Status::label(last.status)))
					small {
						@if let Some(size) = last.size_bytes { (history::human_size(size)) " \u{b7} " }
						(recent(last.at))
					}
				},
				None => span class="text-muted-foreground" { "Never" },
			}
		},
		html! {
			@if restore {
				a class=(button) href=(restore_url) aria-label={ "Restore " (c.name) } { "Restore" }
			} @else if add {
				a class=(button) href=(url) aria-label={ "Add a schedule for " (c.name) } { "Add schedule" }
			}
		},
	]
}

fn provider_picker() -> Markup {
	html! {
		fieldset class="ui-choice-grid" {
			legend class="ui-visually-hidden" { "Provider" }
			@for provider in Provider::ALL {
				label class="ui-choice" {
					input type="radio" name="provider" value=(provider.key()) checked[provider == Provider::Aws]
						"data-on:change"=(preset(provider));
					(provider.mark())
					span class="flex flex-col gap-0.5" {
						span class="text-sm font-medium" { (provider.label()) }
						span class="text-xs text-muted-foreground" { (provider.blurb()) }
					}
				}
			}
		}
	}
}

fn delete_dialog(team: TeamId) -> Markup {
	let action = format!(
		"@post({} + $_del_id + '/delete')",
		js_string(&format!("{}/", targets_url(team)))
	);
	dialog(
		"delete-target-dialog",
		"Delete this destination?",
		Some("Backups already made to it can no longer be restored from podkit."),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" }
				p class="break-words" "data-text"="$_del_affects" {}
				p class="text-sm text-destructive" role="alert" "data-show"="$_delete_error" "data-text"="$_delete_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep it" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" { "Delete destination" }
		},
	)
}

fn add_dialog(team: TeamId) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&targets_url(team))
	);
	let test = format!(
		"@post({})",
		js_string(&format!("{}/test", targets_url(team)))
	);
	let hints = "({aws: 'https://s3.eu-west-1.amazonaws.com', r2: 'https://<account>.r2.cloudflarestorage.com', garage: 'https://s3.garage.example.com', other: 'https://s3.example.com'})[$_provider]";
	dialog(
		"add-destination-dialog",
		"Add a destination",
		Some("The secret key is stored encrypted and never shown again."),
		&html! {
			form id="add-destination" class="flex flex-col gap-4" "data-on:submit"=(post) {
				(provider_picker())
				div class="ui-pair" {
					label class=(LABEL) {
						"Name"
						input class=(INPUT) type="text" required maxlength="60" placeholder="offsite" autocomplete="off" "data-bind:name";
					}
					label class=(LABEL) {
						"Bucket"
						input class=(INPUT) type="text" required autocomplete="off" spellcheck="false" "data-bind:bucket";
					}
				}
				label class=(LABEL) {
					"Endpoint"
					input class=(INPUT) type="text" required autocomplete="off" spellcheck="false" inputmode="url"
						"data-bind:endpoint" "data-attr:placeholder"=(hints);
					span class="ui-hint" { "Use https, and an address podkit can reach: localhost and 127.0.0.1 are refused." }
				}
				div class="ui-pair" {
					label class=(LABEL) {
						"Region"
						input class=(INPUT) type="text" required autocomplete="off" spellcheck="false" "data-bind:region";
					}
					label class=(LABEL) {
						"Prefix (optional)"
						input class=(INPUT) type="text" autocomplete="off" spellcheck="false" placeholder="podkit" "data-bind:prefix";
					}
				}
				label class="ui-check" {
					input type="checkbox" class=(CHECKBOX) "data-bind:path_style";
					"Path-style addressing (S3-compatible servers such as Garage)"
				}
				div class="ui-pair" {
					label class=(LABEL) {
						"Access key ID"
						input class=(INPUT) type="text" required autocomplete="off" spellcheck="false" "data-bind:access_key_id";
					}
					label class=(LABEL) {
						"Secret access key"
						input class=(INPUT) type="password" required autocomplete="new-password" spellcheck="false" "data-bind:secret_access_key";
					}
				}
				p role="status" class="text-sm" "data-show"="$_test" "data-text"="$_test" style="display: none"
					"data-class:text-success"="$_test_ok" "data-class:text-destructive"="!$_test_ok" {}
				(form_error())
			}
		},
		&html! {
			button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(test) "data-indicator:_testing"
				"data-attr:disabled"="$_testing" { (icon("zap")) "Test connection" }
			button type="submit" form="add-destination" class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Add destination" }
		},
	)
}

/// The design's **Restore** panel for the database named in `?restore=`: which backup, and
/// into what. Replacing the database is the typed confirmation of its Backups tab; a new
/// database from a dump has no backend yet.
async fn restore_panel(
	s: &AppState,
	ctx: &TeamCtx,
	covered: &[Covered],
	id: DatabaseId,
) -> Result<Option<Markup>, Response> {
	let Some(row) = covered.iter().find(|c| c.owner == Owner::Database(id)) else {
		return Ok(None);
	};
	if !ctx.perms.can(Action::Update, Resource::Database) {
		return Ok(None);
	}
	let overview = backups::overview(&s.db, ctx.user.id, ctx.team.id, row.project, id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let choices: Vec<(String, String)> = overview
		.entries
		.iter()
		.map(|e| &e.backup)
		.filter(|b| b.status == BackupStatus::Succeeded && b.target_id.is_some())
		.map(|b| {
			let size = b.size_bytes.map(history::human_size).unwrap_or_default();
			let label = format!("{} \u{b7} {size}", when(b.created_at));
			(b.id.0.to_string(), label)
		})
		.collect();
	let Some((first, first_label)) = choices.first().cloned() else {
		return Ok(None);
	};
	let users = super::consumer_names(s, ctx, row.project, id).await;
	let base = format!("{}/backups", database_url(ctx.team.id, row.project, id));
	let signals = json!({
		"restore_id": first, "confirm": "", "_restore_label": first_label,
		"_dialog_error": "", "_close": "",
	})
	.to_string();
	let labels = js_string(
		&serde_json::to_string(&choices.iter().cloned().collect::<HashMap<_, _>>())
			.unwrap_or_default(),
	);
	let open = format!(
		"$_restore_label = JSON.parse({labels})[$restore_id]; $confirm = ''; $_dialog_error = ''; el.commandForElement || document.getElementById('restore-dialog').showModal()"
	);
	Ok(Some(html! {
		div id="restore" class="ui-restore" data-signals=(signals) {
			(card(&html! {
				(card_section("Restore", None, None))
				(card_content(&html! {
					label class=(LABEL) {
						"Restore " (row.name) " from"
						select class=(SELECT) "data-bind:restore_id" {
							@for (value, label) in &choices { option value=(value) { (label) } }
						}
					}
					fieldset class="ui-choice-grid" {
						legend class="ui-visually-hidden" { "Restore into" }
						label class="ui-choice ui-choice-later" {
							input type="radio" name="into" disabled;
							span class="flex flex-col gap-0.5" {
								span class="flex items-center gap-2 text-sm font-semibold" { "Into a new database" (soon_tag()) }
								span class="text-xs text-muted-foreground" { (row.name) "-restore, next to the current one. Nothing is overwritten." }
							}
						}
						label class="ui-choice" {
							input type="radio" name="into" checked;
							span class="flex flex-col gap-0.5" {
								span class="text-sm font-semibold" { "Replace " (row.name) }
								span class="text-xs text-muted-foreground" { "Overwrites its current data with the backup." }
							}
						}
					}
					div class="flex flex-wrap justify-end gap-3" {
						a class=(button_class(Variant::Outline, Size::Md)) href=(targets_url(ctx.team.id)) { "Cancel" }
						button type="button" class=(button_class(Variant::Default, Size::Md)) "data-on:click"=(open) { "Restore" }
					}
				}))
			}))
			(history::restore_dialog(&base, &row.name, &users))
		}
	}))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PageQuery {
	restore: Option<i64>,
}

async fn targets_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(query): Query<PageQuery>,
) -> Result<maud::Markup, Response> {
	let rows = targets::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let covered = coverage::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_create = ctx.perms.can(Action::Create, Resource::Backup);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Backup);
	let signals = json!({
		"name": "", "endpoint": "", "region": "us-east-1", "bucket": "", "prefix": "",
		"path_style": false, "access_key_id": "", "secret_access_key": "",
		"_provider": "aws", "_test": "", "_test_ok": false,
		"_error": "", "_delete_error": "", "_del_id": "", "_del_name": "",
	})
	.to_string();
	let destinations: Vec<Vec<Markup>> = rows
		.iter()
		.map(|target| destination_row(target, &covered, can_delete))
		.collect();
	let schedules: Vec<Vec<Markup>> = covered.iter().map(|c| schedule_row(&ctx, c)).collect();
	let restore = match query.restore {
		Some(id) => restore_panel(&s, &ctx, &covered, DatabaseId(id)).await?,
		None => None,
	};

	let body = html! {
		div class="flex flex-col gap-6" "data-signals"=(signals) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "S3 destinations and backups" }
					p class="ui-lede" { "Where podkit sends database and volume backups." }
				}
				@if can_create {
					(dialog_open_button("add-destination-dialog", BUTTON, &html! { (icon("plus")) "Add destination" }))
				}
			}
			(card(&html! {
				(card_section("Destinations", None, None))
				@if rows.is_empty() {
					(empty_state(
						"cloud",
						"No destinations yet.",
						Some(if can_create { "Add any S3-compatible bucket (Garage, Cloudflare R2, Amazon S3), test it, and pick it on a database's or a volume's backup settings." } else { "Ask someone who can manage backups to set one up." }),
						None,
					))
				} @else {
					(card_content(&table("destinations-table", "S3 destinations", &["Destination", "Endpoint", "Bucket", "Used by", "Check", ""], &destinations)))
				}
			}))
			(card(&html! {
				(card_section("Schedules", None, None))
				@if schedules.is_empty() {
					(empty_state("archive", "Nothing to back up yet.", Some("Databases and volumes show up here once they exist."), None))
				} @else {
					(card_content(&table("schedules-table", "Backup schedules", &["What", "Schedule", "Keep", "Last run", ""], &schedules)))
				}
			}))
			@if let Some(restore) = &restore { (restore) }
			@if can_create { (add_dialog(ctx.team.id)) }
			@if can_delete { (delete_dialog(ctx.team.id)) }
		}
	};
	Ok(app_page(
		&ctx,
		"S3 destinations",
		&[("S3 destinations", None)],
		&body,
	))
}

// --- actions ------------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct TargetSignals {
	name: String,
	endpoint: String,
	region: String,
	bucket: String,
	prefix: String,
	path_style: bool,
	access_key_id: String,
	secret_access_key: String,
}

impl TargetSignals {
	fn input(self) -> CreateInput {
		CreateInput {
			name: self.name.trim().to_owned(),
			endpoint: self.endpoint,
			region: self.region.trim().to_owned(),
			bucket: self.bucket.trim().to_owned(),
			path_style: self.path_style,
			prefix: self.prefix.trim().to_owned(),
			access_key_id: self.access_key_id.trim().to_owned(),
			secret_access_key: self.secret_access_key,
		}
	}
}

async fn create_target(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<TargetSignals>,
) -> Response {
	match targets::create(&s, ctx.user.id, ctx.team.id, sig.input()).await {
		Ok(_) => sse::redirect(&targets_url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

/// Tries the bucket with the typed keys and stores nothing. The answer is one line under the
/// form; it never repeats a key.
async fn test_target(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<TargetSignals>,
) -> Response {
	let (text, ok) = match targets::test(&s, ctx.user.id, ctx.team.id, sig.input()).await {
		Ok(()) => (
			"Connected. The bucket answered and accepted the keys.".to_owned(),
			true,
		),
		Err(e) => (error::message(&e), false),
	};
	sse::signals(&json!({ "_test": text, "_test_ok": ok, "_error": "" })).into_response()
}

async fn remove_target(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, target)): Path<(TeamId, BackupTargetId)>,
) -> Response {
	match targets::remove(&s.db, ctx.user.id, ctx.team.id, target).await {
		Ok(_) => sse::redirect(&targets_url(ctx.team.id)).into_response(),
		Err(e) => sse::signals(&json!({ "_delete_error": error::message(&e) })).into_response(),
	}
}
