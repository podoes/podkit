//! Registries (Infrastructure): the container-registry logins a team has saved, as a table and
//! an add dialog with a login test. Image applications, stacks and templates pick one instead
//! of pasting credentials again.
//!
//! The password is write-only: the forms post it once, and no page, signal or response
//! carries it back. "Test login" in the add form sends the same signals as "Add" and stores
//! nothing; a saved registry's own test button never receives the password at all.

use crate::act;
use crate::error::Fail;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Switch;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, InputKind, PasswordField, TextArea};
use chadcn_components::icon;
use datastar::axum::ReadSignals;
use maud::Render;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{Confirm, empty_state, later_controls, signal_error, soon_tag, table};
use crate::extract::TeamCtx;
use crate::layout::{Page, form_error};
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{RegistryId, TeamId};
use podkit_core::registries::Registry;
use podkit_core::registries::service::{self, CreateInput, LoginOutcome, UpdateInput};
use podkit_core::state::AppState;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/registries",
			get(registries_page).post(create),
		)
		.route("/teams/{team_id}/registries/test", post(test_new))
		.route(
			"/teams/{team_id}/registries/{registry_id}/test",
			post(test_saved),
		)
		.route("/teams/{team_id}/registries/{registry_id}/edit", post(edit))
		.route(
			"/teams/{team_id}/registries/{registry_id}/delete",
			post(remove),
		)
}

const ADD_DIALOG: Id<'static> = Id::new("add-registry-dialog");
const EDIT_DIALOG: Id<'static> = Id::new("edit-registry-dialog");
const DELETE_DIALOG: Id<'static> = Id::new("delete-registry-dialog");

fn registries_url(team: TeamId) -> String {
	format!("/teams/{team}/registries")
}

// --- the page -----------------------------------------------------------------------------

fn test_id(registry: RegistryId) -> String {
	format!("registry-test-{registry}")
}

/// The line a login test answers with, under the row's buttons. Patched in place by id; empty and
/// hidden until a test has run.
fn test_line(id: &str, outcome: Option<&LoginOutcome>) -> Markup {
	let tone = outcome.map(|o| {
		if o.ok {
			"text-success"
		} else {
			"text-destructive"
		}
	});
	html! {
		p id=(id) class={ "text-sm " (tone.unwrap_or("text-muted-foreground")) } role="status" {
			@if let Some(o) = outcome { (o.message) } @else { "Not tested" }
		}
	}
}

fn registry_row(
	team: TeamId,
	registry: &Registry,
	used_by: i64,
	can_edit: bool,
	can_delete: bool,
) -> Vec<Markup> {
	let id = registry.id;
	let open_delete = act::set("_del_id", &id.to_string())
		.set("_del_name", &registry.name)
		.set("_delete_error", "")
		.open(DELETE_DIALOG.as_str());
	let open_edit = act::set("_ed_id", &id.to_string())
		.set("ed_name", &registry.name)
		.set("ed_username", &registry.username)
		.set("ed_password", "")
		.set("_edit_error", "")
		.open(EDIT_DIALOG.as_str());
	let test = act::post(&format!("{}/{id}/test", registries_url(team)));
	vec![
		html! { (registry.name) },
		html! { span class="ui-mono" { (registry.url) } },
		html! { span class="ui-mono" { (registry.username) } },
		// Where the answer of "Test login" lands: podkit does not test on its own.
		html! { (test_line(&test_id(id), None)) },
		html! {
			@if used_by == 0 { "Nothing yet" }
			@else if used_by == 1 { "1 application or stack" }
			@else { (used_by) " applications and stacks" }
		},
		html! {
			div class="ui-row-actions" {
				@if can_edit {
					(Button::new("Test login")
						.size(Size::Small)
						.attr("data-on:click", test)
						.flag("data-indicator:_testing")
						.attr("data-attr:disabled", "$_testing"))
					(Button::new("Edit")
						.variant(Variant::Ghost)
						.size(Size::Small)
						.opens(EDIT_DIALOG)
						.attr("data-on:click", open_edit))
				}
				@if can_delete {
					(IconButton::new(Label(&format!("Delete {}", registry.name)), icon::TRASH)
						.variant(Variant::Ghost)
						.opens(DELETE_DIALOG)
						.attr("data-on:click", open_delete))
				}
			}
		},
	]
}

fn delete_dialog(team: TeamId) -> Markup {
	let action = act::post_row(&registries_url(team), "_del_id", "delete");
	Confirm::new(
		DELETE_DIALOG.as_str(),
		"Delete this registry?",
		"Delete registry",
		action,
	)
	.description(
		"Applications and stacks that pull with it must be moved to another registry first.",
	)
	.stacked()
	.body(html! { p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" } })
	.error("_delete_error")
	.render()
}

/// A text field bound to `signal`, with what every login field needs: nothing corrected,
/// nothing capitalised, nothing suggested.
fn typed<'a>(label: &'a str, id: &'a str) -> Input<'a> {
	Input::new(Label(label), id)
		.required()
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("autocapitalize", "off")
}

fn edit_dialog(team: TeamId) -> Markup {
	let action = act::on_submit(&act::post_row(&registries_url(team), "_ed_id", "edit"));
	Dialog::new(EDIT_DIALOG, "Edit registry")
		.description("The address cannot change: applications pull from it by name.")
		.body(html! {
			form id="edit-registry" class="flex flex-col gap-4" "data-on:submit"=(action) {
				(Input::new(Label("Name"), "ed_name")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:ed_name"))
				(typed("Username", "ed_username").flag("data-bind:ed_username"))
				(PasswordField::new(Label("New password or token"), "ed_password")
					.new_password()
					.help("Stored encrypted and never shown again.")
					.attr("placeholder", "Leave empty to keep the stored one")
					.flag("data-bind:ed_password"))
				(signal_error("_edit_error"))
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(EDIT_DIALOG))
			(Button::new("Save")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "edit-registry")
				.flag("data-indicator:_editing")
				.attr("data-attr:disabled", "$_editing"))
		})
		.render()
}

fn add_dialog(team: TeamId) -> Markup {
	let post = act::submit(&registries_url(team));
	let test = act::post(&format!("{}/test", registries_url(team)));
	Dialog::new(ADD_DIALOG, "Add a registry")
		.description("The password is stored encrypted and never shown again.")
		.body(html! {
			form id="add-registry" class="flex flex-col gap-4" "data-on:submit"=(post) {
				(Input::new(Label("Name"), "name")
					.id("add-name")
					.required()
					.autocomplete("off")
					.placeholder("GitHub packages")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:name"))
				(typed("Registry", "url")
					.kind(InputKind::Text)
					.id("add-url")
					.placeholder("ghcr.io")
					.help("The host images are pulled from, such as ghcr.io or registry.example.com:5000.")
					.attr("inputmode", "url")
					.flag("data-bind:url"))
				(typed("Username", "username").id("add-username").flag("data-bind:username"))
				(PasswordField::new(Label("Password or token"), "password")
					.id("add-password")
					.new_password()
					.required()
					.attr("spellcheck", "false")
					.flag("data-bind:password"))
				p role="status" class="text-sm" "data-show"="$_test" "data-text"="$_test" style="display: none"
					"data-class:text-success"="$_test_ok" "data-class:text-destructive"="!$_test_ok" {}
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(ADD_DIALOG))
			(Button::new("Test login")
				.icon(icon::ZAP)
				.attr("data-on:click", test)
				.flag("data-indicator:_testing")
				.attr("data-attr:disabled", "$_testing"))
			(Button::new("Add registry")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "add-registry")
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", "$_busy"))
		})
		.render()
}

async fn registries_page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let rows = service::list_with_usage(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_create = ctx.perms.can(Action::Create, Resource::Registry);
	let can_edit = ctx.perms.can(Action::Update, Resource::Registry);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Registry);
	let signals = json!({
		"name": "", "url": "", "username": "", "password": "",
		"ed_name": "", "ed_username": "", "ed_password": "",
		"_test": "", "_test_ok": false, "_error": "", "_delete_error": "", "_edit_error": "",
		"_del_id": "", "_del_name": "", "_ed_id": "",
	})
	.to_string();

	let registries: Vec<Vec<Markup>> = rows
		.iter()
		.map(|(registry, used_by)| {
			registry_row(ctx.team.id, registry, *used_by, can_edit, can_delete)
		})
		.collect();
	let add = can_create.then(|| {
		Button::new("Add registry")
			.variant(Variant::Primary)
			.icon(icon::PLUS)
			.opens(ADD_DIALOG)
			.render()
	});
	let list = Card::new()
		.title("Registries")
		.attr("role", "region")
		.attr("aria-label", "Registries");
	let list = if rows.is_empty() {
		list.body(empty_state(
			"package",
			"No registries yet.",
			Some(if can_create {
				"Add a login, test it, and pick it when you create an image application."
			} else {
				"Ask someone who can manage infrastructure to add one."
			}),
			None,
		))
	} else {
		list.body(table(
			"registry-list",
			"Saved registries",
			&["Registry", "Host", "Account", "Check", "Used by", ""],
			&registries,
		))
	};
	let body = html! {
		(list)
		(allowed_registries(ctx.team.id))
		@if can_create { (add_dialog(ctx.team.id)) }
		@if can_delete { (delete_dialog(ctx.team.id)) }
		@if can_edit { (edit_dialog(ctx.team.id)) }
	};
	Ok(Page::new("Registries")
		.description("Where podkit pulls private images from. Save a login once and pick it on an image application, a stack or a template.")
		.actions(add)
		.signals(signals)
		// Closing the add dialog forgets the typed password.
		.on_close("$password = ''; $_test = ''; $_error = ''")
		.body(body)
		.render(&ctx))
}

/// Designed, not built: limiting deploys to registries the team lists is one of the policies.
fn allowed_registries(team: TeamId) -> Markup {
	let body = html! {
		div class="flex flex-col gap-4" {
		p class="text-sm text-muted-foreground" {
			"A team policy will refuse deploys from any other registry, with a reason. "
			a class="ui-link" href={ "/teams/" (team) "/settings/policies" } { "See Policies" }
			"."
		}
		(later_controls("allowed-registries", &html! {
			div class="ui-pref-list" {
				(Switch::new(Label("Allow only listed registries"), "allow-only-listed").help(soon_tag()))
				(TextArea::new(Label("Allowed"), "allowed-hosts").rows(3))
			}
		}))
		}
	};
	Card::new().title("Allowed registries").body(body).render()
}

// --- actions ------------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct RegistrySignals {
	name: String,
	url: String,
	username: String,
	password: String,
}

impl RegistrySignals {
	fn input(self) -> CreateInput {
		CreateInput {
			name: self.name.trim().to_owned(),
			url: self.url,
			username: self.username.trim().to_owned(),
			password: self.password,
		}
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<RegistrySignals>,
) -> Result<Events, Fail> {
	service::create(&s, ctx.user.id, ctx.team.id, sig.input()).await?;
	Ok(sse::redirect(&registries_url(ctx.team.id)))
}

/// Tries the typed login and stores nothing. The answer is one line under the form; it never
/// repeats the password.
async fn test_new(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<RegistrySignals>,
) -> Events {
	let (text, ok) = match service::test_new(&s, ctx.user.id, ctx.team.id, None, sig.input()).await
	{
		Ok(outcome) => (outcome.message, outcome.ok),
		Err(e) => (error::message(&e), false),
	};
	sse::signals(&json!({ "_test": text, "_test_ok": ok, "_error": "" }))
}

/// Tries a saved login from the team's local server and answers on the row.
async fn test_saved(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, registry)): Path<(TeamId, RegistryId)>,
) -> Events {
	let outcome = match service::test(&s, ctx.user.id, ctx.team.id, registry, None).await {
		Ok(outcome) => outcome,
		Err(e) => LoginOutcome {
			ok: false,
			message: error::message(&e),
		},
	};
	sse::patch(&test_line(&test_id(registry), Some(&outcome)))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EditSignals {
	#[serde(rename = "ed_name")]
	name: String,
	#[serde(rename = "ed_username")]
	username: String,
	#[serde(rename = "ed_password")]
	password: String,
}

async fn edit(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, registry)): Path<(TeamId, RegistryId)>,
	ReadSignals(sig): ReadSignals<EditSignals>,
) -> Result<Events, Fail> {
	let input = UpdateInput {
		name: sig.name.trim().to_owned(),
		username: sig.username.trim().to_owned(),
		password: Some(sig.password).filter(|p| !p.is_empty()),
	};
	service::update(&s, ctx.user.id, ctx.team.id, registry, input)
		.await
		.map_err(Fail::clearing("_edit_error", &["ed_password"]))?;
	Ok(sse::redirect(&registries_url(ctx.team.id)))
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, registry)): Path<(TeamId, RegistryId)>,
) -> Result<Events, Fail> {
	service::remove(&s.db, ctx.user.id, ctx.team.id, registry)
		.await
		.map_err(Fail::signal("_delete_error"))?;
	Ok(sse::redirect(&registries_url(ctx.team.id)))
}
