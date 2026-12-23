//! Volume sources: the folders the instance administrator registers on servers, who may make
//! volumes on each, and whether the agent can read them.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::components::{
	BUTTON_OUTLINE, INPUT, LABEL, SELECT, Size, Tone, Variant, badge, button_class, card,
	card_content, card_heading, dialog, dialog_cancel, dialog_open_button, icon, table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId, VolumeSourceId};
use podkit_core::state::AppState;
use podkit_core::volume_sources::{self as sources, Change, Isolation, NewSource, Relabel, View};

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/volume-sources", get(page).post(add))
		.route(
			"/teams/{team_id}/volume-sources/{source_id}/test",
			post(test),
		)
		.route(
			"/teams/{team_id}/volume-sources/{source_id}/delete",
			post(remove),
		)
		.route(
			"/teams/{team_id}/volume-sources/{source_id}/set/{what}",
			post(set),
		)
		.route(
			"/teams/{team_id}/volume-sources/{source_id}/grant/{team}",
			post(grant),
		)
		.route(
			"/teams/{team_id}/volume-sources/{source_id}/revoke/{team}",
			post(revoke),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/volume-sources")
}

fn post_to(url: &str) -> String {
	format!("@post({})", js_string(url))
}

fn access(v: &View) -> &'static str {
	match (v.source.isolation, v.source.read_only) {
		(Isolation::PerTeam, false) => "A folder per team, read and write",
		(Isolation::PerTeam, true) => "A folder per team, read only",
		(Isolation::Whole, false) => "The whole root, read and write",
		(Isolation::Whole, true) => "The whole root, read only",
	}
}

/// The grants, settings and removal of one source.
fn manage(team: TeamId, v: &View, teams: &[(TeamId, String)]) -> Markup {
	let at = format!("{}/{}", base(team), v.source.id);
	let shared = v.source.relabel == Relabel::Shared;
	let button = button_class(Variant::Outline, Size::Sm);
	dialog(
		&format!("volume-source-{}", v.source.id),
		&v.source.name,
		Some("Changes apply from the next deploy of each app."),
		&html! {
			div class="flex flex-col gap-4" {
				div class="flex flex-wrap gap-2" {
					button type="button" class=(button) "data-on:click"=(post_to(&format!("{at}/set/{}", if v.source.read_only { "writable" } else { "read-only" }))) {
						@if v.source.read_only { "Allow writing" } @else { "Make read only" }
					}
					button type="button" class=(button) "data-on:click"=(post_to(&format!("{at}/set/{}", if shared { "no-relabel" } else { "relabel" }))) {
						@if shared { "Stop relabelling" } @else { "Relabel for SELinux" }
					}
				}
				ul class="flex flex-col gap-2" aria-label="Teams that may use it" {
					@for (id, name) in teams {
						@let granted = v.teams.iter().any(|t| t.id == *id);
						li class="flex items-center justify-between gap-3" {
							span class="break-all" { (name) @if granted { " " (badge(Tone::Neutral, "Granted")) } }
							button type="button" class=(button) "data-on:click"=(post_to(&format!("{at}/{}/{id}", if granted { "revoke" } else { "grant" }))) {
								@if granted { "Revoke" } @else { "Grant" }
								span class="sr-only" { " " (name) }
							}
						}
					}
				}
				(form_error())
			}
		},
		&html! {
			button type="button" class=(button_class(Variant::Destructive, Size::Md))
				"data-on:click"=(format!("if (confirm({})) {}", js_string(&format!("Delete the source {}? The files on the server stay.", v.source.name)), post_to(&format!("{at}/delete")))) {
				(icon("trash-2")) "Delete source"
			}
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Done" }))
		},
	)
}

fn add_form(team: TeamId, servers: &[(ServerId, String)]) -> Markup {
	let submit = format!("evt.preventDefault(); {}", post_to(&base(team)));
	card(&html! {
		(card_heading("New source", Some("A folder of one server. To offer a network share, mount it on the server and register the mount point.")))
		(card_content(&html! {
			form class="flex flex-col gap-4" "data-on:submit"=(submit) {
				label class=(LABEL) { "Name" input class=(INPUT) type="text" required maxlength="60" autocomplete="off" "data-bind:vs_name"; }
				div class="ui-pair" {
					label class=(LABEL) {
						"Server"
						select class=(SELECT) required "data-bind:vs_server" {
							button { selectedcontent {} }
							option value="" { "Choose a server" }
							@for (id, name) in servers {
								option value=(id.to_string()) { (name) }
							}
						}
					}
					label class=(LABEL) {
						"Folder on the server"
						input class={ (INPUT) " font-mono" } type="text" required placeholder="/srv/volumes" autocomplete="off" spellcheck="false" "data-bind:vs_root";
					}
				}
				label class=(LABEL) {
					"What teams see"
					select class=(SELECT) "data-bind:vs_access" {
						button { selectedcontent {} }
						option value="per-team" { "A folder per team, read and write" }
						option value="per-team-ro" { "A folder per team, read only" }
						option value="whole-ro" { "The whole folder, read only" }
						option value="whole" { "The whole folder, read and write" }
					}
				}
				div class="ui-check-row" {
					input id="volume-source-relabel" type="checkbox" class="ui-checkbox" "data-bind:vs_relabel";
					label for="volume-source-relabel" class="ui-check-title" { "Relabel for SELinux, shared between containers" }
				}
				(form_error())
				div class="ui-actions justify-end" {
					button type="submit" class=(button_class(Variant::Default, Size::Md)) { (icon("plus")) "Add source" }
				}
			}
		}))
	})
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e);
	let user = ctx.user.id;
	let views = sources::list(&s.db, user).await.map_err(fail)?;
	let servers = sources::servers(&s.db, user).await.map_err(fail)?;
	let teams = sources::teams(&s.db, user).await.map_err(fail)?;
	let team = ctx.team.id;
	let rows: Vec<Vec<Markup>> = views
		.iter()
		.map(|v| {
			let test = post_to(&format!("{}/{}/test", base(team), v.source.id));
			vec![
				html! { b class="break-all" { (v.source.name) } },
				html! { code class="font-mono break-all" { (v.source.root) } },
				html! { (v.source.server) },
				html! { (access(v)) },
				html! { @if v.teams.is_empty() { "no one" } @else { (v.teams.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")) } },
				html! { (v.volumes) @if v.volumes == 1 { " volume" } @else { " volumes" } },
				html! {
					div class="flex gap-2 justify-end" {
						button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(test) { "Test" span class="sr-only" { " " (v.source.name) } }
						(dialog_open_button(&format!("volume-source-{}", v.source.id), BUTTON_OUTLINE, &html! { "Manage" span class="sr-only" { " " (v.source.name) } }))
					}
				},
			]
		})
		.collect();
	let signals = json!({
		"_error": "", "vs_name": "", "vs_server": "", "vs_root": "",
		"vs_access": "per-team", "vs_relabel": false,
	});
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(card(&html! {
				(card_heading("Sources", None))
				(card_content(&html! {
					@if rows.is_empty() {
						p class="ui-lede" { "No sources yet. Teams can use one once you add it and grant it to them." }
					} @else {
						(table("volume-sources", "Volume sources", &["Source", "Folder", "Server", "Access", "Teams", "Used by", ""], &rows))
					}
					(form_error())
				}))
			}))
			(add_form(team, &servers))
			@for v in &views {
				(manage(team, v, &teams))
			}
		}
	};
	let (title, lede) = head(&ctx);
	Ok(app_page(
		&ctx,
		title,
		&settings_crumbs(&ctx, title),
		&settings_body_with(title, &lede, None, &content),
	))
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(clippy::struct_field_names, reason = "the names of the page's signals")]
struct Signals {
	vs_name: String,
	vs_server: String,
	vs_root: String,
	vs_access: String,
	vs_relabel: bool,
}

/// Reloads the page with a toast, or shows why not.
fn done(team: TeamId, message: &str, result: Result<(), ServerError>) -> Response {
	match result {
		Ok(()) => sse::toast(message)
			.and(sse::redirect(&base(team)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn add(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		let server_id = sig
			.vs_server
			.parse()
			.map(ServerId)
			.map_err(|_| ServerError::Validation("Choose a server.".to_owned()))?;
		let (isolation, read_only) = match sig.vs_access.as_str() {
			"per-team-ro" => (Isolation::PerTeam, true),
			"whole-ro" => (Isolation::Whole, true),
			"whole" => (Isolation::Whole, false),
			_ => (Isolation::PerTeam, false),
		};
		let new = NewSource {
			name: sig.vs_name,
			server_id,
			root: sig.vs_root,
			isolation,
			read_only: Some(read_only),
			relabel: if sig.vs_relabel {
				Relabel::Shared
			} else {
				Relabel::None
			},
		};
		sources::create(&s.db, ctx.user.id, new).await.map(drop)
	}
	.await;
	done(ctx.team.id, "Source added", result)
}

type SourcePath = Path<(TeamId, VolumeSourceId)>;

async fn test(State(s): State<AppState>, ctx: TeamCtx, Path((_, id)): SourcePath) -> Response {
	match sources::test(&s, ctx.user.id, id).await {
		Ok(()) => sse::signals(&json!({ "_error": "" }))
			.and(sse::toast("The agent can read the folder"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn remove(State(s): State<AppState>, ctx: TeamCtx, Path((_, id)): SourcePath) -> Response {
	let result = sources::delete(&s.db, ctx.user.id, id).await;
	done(ctx.team.id, "Source deleted", result)
}

async fn set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, what)): Path<(TeamId, VolumeSourceId, String)>,
) -> Response {
	let mut change = Change::default();
	match what.as_str() {
		"read-only" => change.read_only = Some(true),
		"writable" => change.read_only = Some(false),
		"relabel" => change.relabel = Some(Relabel::Shared),
		"no-relabel" => change.relabel = Some(Relabel::None),
		_ => return error::action(&ServerError::NotFound),
	}
	let result = sources::update(&s.db, ctx.user.id, id, change)
		.await
		.map(drop);
	done(ctx.team.id, "Saved", result)
}

async fn grant(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, team)): Path<(TeamId, VolumeSourceId, TeamId)>,
) -> Response {
	let result = sources::grant(&s.db, ctx.user.id, id, team).await;
	done(ctx.team.id, "Granted", result)
}

async fn revoke(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, team)): Path<(TeamId, VolumeSourceId, TeamId)>,
) -> Response {
	let result = sources::revoke(&s.db, ctx.user.id, id, team).await;
	done(ctx.team.id, "Revoked", result)
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;

	use crate::testing::{
		assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
	};
	use crate::tests::{PgPool, app, db_test};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn the_environment_page_makes_a_tmpfs_volume_from_its_dialog(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (status, _, body) = post_signals(
			&app,
			&format!("/teams/{team}/projects"),
			Some(&alice),
			&serde_json::json!({ "name": "shop", "slug": "shop" }),
		)
		.await;
		assert_eq!(status, StatusCode::OK, "{body}");
		let (project, environment): (i64, i64) =
			sqlx::query_as("SELECT project_id, id FROM environments LIMIT 1")
				.fetch_one(&db)
				.await
				.unwrap();

		let (_, _, page) = get_html(
			&app,
			&format!("/teams/{team}/projects/{project}"),
			Some(&alice),
		)
		.await;
		assert_contains(&page, "new-volume-dialog");
		let (status, _, body) = post_signals(
			&app,
			&format!("/teams/{team}/projects/{project}/volumes/new"),
			Some(&alice),
			// An edited number input sends a number.
			&serde_json::json!({
				"vol_name": "scratch", "vol_kind": "tmpfs", "vol_size": 32,
				"vol_env": environment.to_string(),
			}),
		)
		.await;
		assert_eq!(status, StatusCode::OK, "{body}");
		let made: (i64, String, i32) =
			sqlx::query_as("SELECT id, kind::TEXT, size_mb FROM volumes")
				.fetch_one(&db)
				.await
				.unwrap();
		assert_eq!((made.1.as_str(), made.2), ("tmpfs", 32), "{body}");
		// The environment page opens what was made.
		assert_contains(&body, &format!("/projects/{project}/volumes/{}", made.0));
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn only_the_instance_administrator_sees_the_sources(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (bob, bobs) = ui_session(&app, "bob").await;
		let server = podkit_core::tests::server_id(&db, team).await;
		sqlx::query(
			"INSERT INTO volume_sources (id, name, server_id, root) VALUES (7, 'tank', $1, '/srv/tank')",
		)
		.bind(server)
		.execute(&db)
		.await
		.unwrap();

		let (status, _, body) =
			get_html(&app, &format!("/teams/{team}/volume-sources"), Some(&alice)).await;
		assert_eq!(status, StatusCode::OK);
		let main = page_main(&body);
		assert_contains(main, "tank");
		assert_contains(main, "/srv/tank");

		let (status, _, body) =
			get_html(&app, &format!("/teams/{bobs}/volume-sources"), Some(&bob)).await;
		assert_eq!(status, StatusCode::NOT_FOUND);
		assert_not_contains(&body, "/srv/tank");
	}
}
