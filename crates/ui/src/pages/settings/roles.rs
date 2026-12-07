//! Settings → Roles: the built-in roles and the team's own, with who holds each, and the form
//! that makes or changes one.
//!
//! A role is a set of permissions, ticked in a matrix of resources and actions. Each box binds
//! one boolean signal, `g_<action>_<resource>`. A box for a permission the person does not hold
//! themselves is disabled: nobody gives a role more than they hold (see `members::roles`).

use std::collections::{BTreeMap, HashSet};

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};

use super::frame::{settings_body, settings_crumbs};
use crate::components::{
	BUTTON, BUTTON_OUTLINE, CHECKBOX, INPUT, LABEL, Size, Variant, button_class, card,
	card_content, card_footer, card_heading, dialog, icon,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use podkit_core::auth::permission::{Action, Resource, describe};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{RoleId, TeamId};
use podkit_core::members::roles::{self, Grant, Grantable, RoleDetail, RoleInput};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/roles", get(page).post(create))
		.route(
			"/teams/{team_id}/settings/roles/{role_id}",
			get(edit_page).post(save),
		)
		.route(
			"/teams/{team_id}/settings/roles/{role_id}/delete",
			post(delete),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/settings/roles")
}

fn signal(action: &str, resource: &str) -> String {
	format!("g_{action}_{resource}")
}

/// The verbs the matrix has a column for, in order, as people say them.
const COLUMNS: [(Action, &str); 4] = [
	(Action::Create, "Create"),
	(Action::Read, "View"),
	(Action::Update, "Change"),
	(Action::Delete, "Delete"),
];

/// The starting value of every signal on the form: the permissions in `ticked` are on.
fn signals(grantable: &[Grantable], ticked: &[Grant], name: &str) -> Value {
	let mut s =
		json!({ "name": name, "_error": "", "_del_id": "", "_del_name": "", "_del_error": "" });
	for g in grantable {
		s[signal(&g.action, &g.resource)] = Value::Bool(false);
	}
	for g in ticked {
		s[signal(&g.action, &g.resource)] = Value::Bool(true);
	}
	s
}

/// The checkbox matrix. Boxes are disabled when the form is read-only or the person does not
/// hold the permission.
fn matrix(
	ctx: &TeamCtx,
	grantable: &[Grantable],
	role: Option<&RoleDetail>,
	editable: bool,
) -> Markup {
	let on: HashSet<(&str, &str)> = role
		.into_iter()
		.flat_map(|r| &r.permissions)
		.map(|g| (g.action.as_str(), g.resource.as_str()))
		.collect();
	let offered: HashSet<(&str, &str)> = grantable
		.iter()
		.map(|g| (g.action.as_str(), g.resource.as_str()))
		.collect();
	html! {
		table class="ui-table ui-role-matrix" {
			caption class="ui-visually-hidden" { "Permissions" }
			thead {
				tr {
					th scope="col" { "Resource" }
					@for (_, label) in COLUMNS {
						th scope="col" { (label) }
					}
				}
			}
			tbody {
				@for resource in Resource::ALL {
					@if grantable.iter().any(|g| g.resource == resource.as_str()) {
						tr {
							th scope="row" { (resource.noun()) }
							@for (action, label) in COLUMNS {
								td data-label=(label) {
									@if offered.contains(&(action.as_str(), resource.as_str())) {
										@let id = format!("perm-{}", signal(action.as_str(), resource.as_str()));
										@let held = ctx.perms.can(action, resource);
										input id=(id) type="checkbox" class=(CHECKBOX)
											"data-bind"=(signal(action.as_str(), resource.as_str()))
											checked[on.contains(&(action.as_str(), resource.as_str()))]
											disabled[!editable || !held]
											title=[(editable && !held).then_some("You don't hold this permission, so you can't give it to a role.")]
											aria-label=(describe(action, resource));
									} @else {
										span aria-hidden="true" { "–" }
									}
								}
							}
						}
					}
				}
			}
		}
	}
}

fn form(
	ctx: &TeamCtx,
	grantable: &[Grantable],
	role: Option<&RoleDetail>,
	editable: bool,
) -> Markup {
	let action = match role {
		Some(r) => format!("{}/{}", base(ctx.team.id), r.id.0),
		None => base(ctx.team.id),
	};
	let post = format!("evt.preventDefault(); @post({})", js_string(&action));
	let (title, text, submit) = match role {
		Some(_) => (
			"Permissions",
			"What everyone with this role may do. Changes reach them on their next request.",
			"Save role",
		),
		None => (
			"Create a role",
			"Name it and tick what it may do. You can only tick what you may do yourself.",
			"Create role",
		),
	};
	card(&html! {
		form id="role-form" "data-on:submit"=(post) {
			(card_heading(title, Some(text)))
			(card_content(&html! {
				label class=(LABEL) {
					"Name"
					input class=(INPUT) type="text" required maxlength="30" autocomplete="off"
						placeholder="Support" disabled[!editable] "data-bind:name";
				}
				(matrix(ctx, grantable, role, editable))
				(form_error())
			}))
			@if editable {
				(card_footer(&html! {
					button type="submit" class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
						@if role.is_none() { (icon("plus")) }
						span { (submit) }
					}
				}))
			}
		}
	})
}

fn role_list(ctx: &TeamCtx, roles: &[RoleDetail]) -> Markup {
	let can_delete = ctx.perms.can(Action::Delete, Resource::Role);
	let can_edit = ctx.perms.can(Action::Update, Resource::Role);
	html! {
		div id="role-list" {
			(card(&html! {
				div class="ui-card-h" {
					div {
						h2 class="ui-card-title" { "Roles" span class="ui-count" { (roles.len()) } }
						p class="ui-card-sub" {
							"Built-in roles are the same in every team and can't be changed. "
							"The team's own roles are yours to shape."
						}
					}
				}
				table class="ui-table" {
					caption class="ui-visually-hidden" { "Roles" }
					thead {
						tr {
							th scope="col" { "Role" }
							th scope="col" { "Kind" }
							th scope="col" { "Members" }
							th scope="col" { "Permissions" }
							th scope="col" { span class="ui-visually-hidden" { "Actions" } }
						}
					}
					tbody {
						@for r in roles {
							@let open = format!(
								"$_del_id = {}; $_del_name = {}; $_del_error = ''; el.commandForElement || document.getElementById('delete-role-dialog').showModal()",
								js_string(&r.id.0.to_string()),
								js_string(&r.name)
							);
							tr {
								th scope="row" { (r.name) }
								td data-label="Kind" { @if r.is_builtin() { "Built-in" } @else { "This team" } }
								td data-label="Members" { (r.members) }
								td data-label="Permissions" { (r.permissions.len()) }
								td class="ui-table-act" {
									a class=(BUTTON_OUTLINE) href={ (base(ctx.team.id)) "/" (r.id.0) } {
										@if can_edit && !r.is_builtin() { "Edit" } @else { "View" }
									}
									@if can_delete && !r.is_builtin() {
										" "
										button type="button" class=(button_class(Variant::Ghost, Size::Icon))
											aria-label={ "Delete " (r.name) } command="show-modal" commandfor="delete-role-dialog"
											aria-haspopup="dialog" "data-on:click"=(open) {
											(icon("trash-2"))
										}
									}
								}
							}
						}
					}
				}
			}))
		}
	}
}

fn delete_dialog(team: TeamId) -> Markup {
	let action = format!(
		"@post({} + $_del_id + '/delete')",
		js_string(&format!("{}/", base(team)))
	);
	dialog(
		"delete-role-dialog",
		"Delete this role?",
		Some(
			"Nobody can hold it any more. A role with members or open invites is not deleted: give them another role first.",
		),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Delete " strong class="break-all" "data-text"="$_del_name" {} "?" }
				p class="text-sm text-destructive" role="alert" "data-show"="$_del_error" "data-text"="$_del_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep it" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_deleting" "data-attr:disabled"="$_deleting" { "Delete role" }
		},
	)
}

async fn load(s: &AppState, ctx: &TeamCtx) -> AppResult<(Vec<RoleDetail>, Vec<Grantable>)> {
	let list = roles::list(&s.db, ctx.user.id, ctx.team.id).await?;
	Ok((list, roles::grantable(&s.db).await?))
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let (list, grantable) = load(&s, &ctx).await.map_err(|e| error::page(&ctx, &e))?;
	let can_create = ctx.perms.can(Action::Create, Resource::Role);
	let body = html! {
		div class="ui-settings-roles" "data-signals"=(signals(&grantable, &[], "").to_string()) {
			(role_list(&ctx, &list))
			@if can_create { (form(&ctx, &grantable, None, true)) }
			(delete_dialog(ctx.team.id))
		}
	};
	Ok(app_page(
		&ctx,
		"Roles",
		&settings_crumbs(&ctx, "Roles"),
		&settings_body(&ctx, &body),
	))
}

async fn edit_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, role)): Path<(TeamId, RoleId)>,
) -> Result<Markup, Response> {
	let (list, grantable) = load(&s, &ctx).await.map_err(|e| error::page(&ctx, &e))?;
	let Some(role) = list.iter().find(|r| r.id == role) else {
		return Err(error::page(&ctx, &ServerError::NotFound));
	};
	// A role that does more than the person may not be changed by them, only read.
	let beyond = role.permissions.iter().any(|g| !held(&ctx, g));
	let editable = ctx.perms.can(Action::Update, Resource::Role) && !role.is_builtin() && !beyond;
	let body = html! {
		div class="ui-settings-roles" "data-signals"=(signals(&grantable, &role.permissions, &role.name).to_string()) {
			p class="ui-hint" {
				@if role.is_builtin() {
					"This is a built-in role. It is the same in every team and can't be changed."
				} @else if beyond {
					"This role can do more than yours, so you can read it but not change it."
				} @else if !editable {
					"You may read this role. Changing it needs the update role permission."
				} @else {
					"Unticked boxes that are greyed out are permissions you don't hold yourself."
				}
				" " (role.members) @if role.members == 1 { " member holds it." } @else { " members hold it." }
			}
			(form(&ctx, &grantable, Some(role), editable))
			p { a class="ui-link" href=(base(ctx.team.id)) { "Back to roles" } }
		}
	};
	let crumbs = [
		("Settings", Some(format!("/teams/{}/settings", ctx.team.id))),
		("Roles", Some(base(ctx.team.id))),
		(role.name.as_str(), None),
	];
	Ok(app_page(
		&ctx,
		&role.name,
		&crumbs,
		&settings_body(&ctx, &body),
	))
}

fn held(ctx: &TeamCtx, g: &Grant) -> bool {
	match (Action::parse(&g.action), Resource::parse(&g.resource)) {
		(Some(a), Some(r)) => ctx.perms.can(a, r),
		_ => false,
	}
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RoleSignals {
	name: String,
	/// `g_<action>_<resource>` booleans, among the page's other signals.
	#[serde(flatten)]
	rest: BTreeMap<String, Value>,
}

impl RoleSignals {
	fn input(self) -> RoleInput {
		let permissions = self
			.rest
			.iter()
			.filter(|(_, v)| **v == Value::Bool(true))
			.filter_map(|(k, _)| {
				let (action, resource) = k.strip_prefix("g_")?.split_once('_')?;
				Some(Grant {
					action: action.to_owned(),
					resource: resource.to_owned(),
				})
			})
			.collect();
		RoleInput {
			name: self.name,
			permissions,
		}
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<RoleSignals>,
) -> Response {
	match roles::create(&s.db, ctx.user.id, ctx.team.id, sig.input()).await {
		Ok(_) => sse::redirect(&base(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, role)): Path<(TeamId, RoleId)>,
	ReadSignals(sig): ReadSignals<RoleSignals>,
) -> Response {
	match roles::update(&s.db, ctx.user.id, ctx.team.id, role, sig.input()).await {
		Ok(_) => sse::redirect(&base(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn delete(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, role)): Path<(TeamId, RoleId)>,
) -> Response {
	let result = async {
		roles::delete(&s.db, ctx.user.id, ctx.team.id, role).await?;
		roles::list(&s.db, ctx.user.id, ctx.team.id).await
	}
	.await;
	match result {
		Ok(list) => sse::patch(&role_list(&ctx, &list))
			.and(sse::script(
				"document.getElementById('delete-role-dialog')?.close()",
			))
			.and(sse::toast("Role deleted"))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_del_error": error::message(&e) })).into_response(),
	}
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;
	use serde_json::json;

	use crate::testing::{
		assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_login,
		ui_session,
	};
	use crate::tests::{PgPool, app, call, count, db_test, execute, member_role, team_role};

	const VIEWER: i64 = 5;

	fn page(team: i64) -> String {
		format!("/teams/{team}/settings/roles")
	}

	/// bob joins alice's team with `role`; returns (alice, bob, team).
	async fn team_with(app: &axum::Router, role: i64) -> (String, String, i64) {
		let (alice, team) = ui_session(app, "alice").await;
		let creds = json!({
			"name": "bob", "email": "bob@example.com", "password": "correct horse battery",
		});
		let (s, _) = call(app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		assert!(s.is_success());
		let (s, _, _) = post_signals(
			app,
			&format!("/teams/{team}/members"),
			Some(&alice),
			&json!({ "email": "bob@example.com", "newrole": role.to_string() }),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		(alice, ui_login(app, "bob").await, team)
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn the_roles_page_lists_roles_and_makes_one_from_the_ticked_boxes(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;

		let (s, _, body) = get_html(&app, &page(team), Some(&alice)).await;
		assert_eq!(s, StatusCode::OK);
		let main = page_main(&body);
		for name in ["Owner", "Member", "Admin", "Developer", "Viewer"] {
			assert_contains(main, &format!("<th scope=\"row\">{name}</th>"));
		}
		assert_contains(main, "Create a role");
		assert_contains(main, "data-bind=\"g_read_server\"");
		assert_not_contains(main, "g_create_team");

		let (s, _, body) = post_signals(
			&app,
			&page(team),
			Some(&alice),
			&json!({ "name": "Support", "g_read_project": true, "g_read_server": false }),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, &page(team));
		assert_eq!(count(&db, "roles").await, 6);

		let (_, _, body) = get_html(&app, &page(team), Some(&alice)).await;
		assert_contains(page_main(&body), "<th scope=\"row\">Support</th>");
		assert_contains(page_main(&body), "This team");

		// Too long a name comes back as a line under the form, and nothing is made.
		let (_, _, body) = post_signals(
			&app,
			&page(team),
			Some(&alice),
			&json!({ "name": "x".repeat(31), "g_read_project": true }),
		)
		.await;
		assert_contains(&body, "A role's name is 1 to 30 characters.");
		assert_eq!(count(&db, "roles").await, 6);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_viewer_sees_the_roles_without_controls_and_a_forged_post_fails(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, bob, team) = team_with(&app, VIEWER).await;
		team_role(&db, 900, team, "Support").await;

		let (s, _, body) = get_html(&app, &page(team), Some(&bob)).await;
		assert_eq!(s, StatusCode::OK);
		let main = page_main(&body);
		assert_contains(main, "<th scope=\"row\">Support</th>");
		assert_not_contains(main, "Create a role");
		assert_not_contains(main, "Delete Support");
		assert_not_contains(main, "Edit</a>");
		assert_contains(main, "View</a>");

		// The edit page is read-only: boxes disabled, no save button.
		let (s, _, body) = get_html(&app, &format!("{}/900", page(team)), Some(&bob)).await;
		assert_eq!(s, StatusCode::OK);
		let main = page_main(&body);
		assert_contains(main, "disabled");
		assert_not_contains(main, "Save role");

		let (_, _, body) = post_signals(
			&app,
			&page(team),
			Some(&bob),
			&json!({ "name": "Mine", "g_read_project": true }),
		)
		.await;
		assert_contains(&body, "You don't have permission to do that.");
		let (_, _, body) = post_signals(
			&app,
			&format!("{}/900/delete", page(team)),
			Some(&bob),
			&json!({}),
		)
		.await;
		assert_contains(&body, "You don't have permission to do that.");
		assert_eq!(count(&db, "roles").await, 6);
		assert_eq!(member_role(&db, team, "bob").await, VIEWER);

		// The owner edits, and a role with members is not deleted.
		let (_, _, body) = get_html(&app, &format!("{}/900", page(team)), Some(&alice)).await;
		assert_contains(page_main(&body), "Save role");
		execute(&db, "UPDATE team_members SET role_id = 900 WHERE user_id = (SELECT id FROM users WHERE name = 'bob')").await;
		let (_, _, body) = post_signals(
			&app,
			&format!("{}/900/delete", page(team)),
			Some(&alice),
			&json!({}),
		)
		.await;
		assert_contains(&body, "1 member holds this role.");
		assert_eq!(count(&db, "roles").await, 6);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn boxes_for_permissions_the_person_lacks_are_disabled(db: PgPool) {
		let app = app(db.clone()).await;
		let (_, bob, team) = team_with(&app, VIEWER).await;
		team_role(&db, 901, team, "Roles keeper").await;
		execute(
			&db,
			"INSERT INTO role_permissions (role_id, permission_id)
			SELECT 901, id FROM permissions WHERE resource = 'role' OR action = 'read'",
		)
		.await;
		execute(&db, "UPDATE team_members SET role_id = 901 WHERE user_id = (SELECT id FROM users WHERE name = 'bob')").await;

		let (_, _, body) = get_html(&app, &page(team), Some(&bob)).await;
		let main = page_main(&body);
		assert_contains(main, "Create a role");
		// Holds read project: enabled. Does not hold delete project: disabled.
		let enabled = main
			.split("<input ")
			.skip(1)
			.find(|i| i.contains("g_read_project"))
			.unwrap();
		assert_not_contains(enabled.split('>').next().unwrap(), "disabled");
		let disabled = main
			.split("<input ")
			.skip(1)
			.find(|i| i.contains("g_delete_project"))
			.unwrap();
		assert_contains(disabled.split('>').next().unwrap(), "disabled");
	}
}
