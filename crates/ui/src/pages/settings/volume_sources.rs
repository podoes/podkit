//! Volume sources: the folders the instance administrator registers on servers, who may make
//! volumes on each, and whether the agent can read them.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, SelectField};
use chadcn_components::icon;
use chadcn_components::list_item::{List, ListItem};
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::components::{Tone, badge, table};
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

fn manage_id(v: &View) -> String {
	format!("volume-source-{}", v.source.id)
}

/// The grants, settings and removal of one source.
fn manage(team: TeamId, v: &View, teams: &[(TeamId, String)]) -> Markup {
	let at = format!("{}/{}", base(team), v.source.id);
	let shared = v.source.relabel == Relabel::Shared;
	let change = |label, url: String| {
		Button::new(label)
			.size(Size::Small)
			.attr("data-on:click", post_to(&url))
			.render()
	};
	let body = html! {
		div class="flex flex-col gap-4" {
			div class="flex flex-wrap gap-2" {
				(change(
					if v.source.read_only { "Allow writing" } else { "Make read only" },
					format!("{at}/set/{}", if v.source.read_only { "writable" } else { "read-only" }),
				))
				(change(
					if shared { "Stop relabelling" } else { "Relabel for SELinux" },
					format!("{at}/set/{}", if shared { "no-relabel" } else { "relabel" }),
				))
			}
			(teams.iter().fold(List::new(Label("Teams that may use it")), |list, (id, name)| {
				let granted = v.teams.iter().any(|t| t.id == *id);
				list.item(ListItem::new(name)
					.status(html! { @if granted { (badge(Tone::Neutral, "Granted")) } })
					.actions(html! {
						(Button::new(if granted { "Revoke" } else { "Grant" })
							.size(Size::Small)
							.trailing(html! { span class="sr-only" { " " (name) } })
							.attr("data-on:click", post_to(&format!("{at}/{}/{id}", if granted { "revoke" } else { "grant" }))))
					}))
			}))
			(form_error())
		}
	};
	let delete = format!(
		"if (confirm({})) {}",
		js_string(&format!(
			"Delete the source {}? The files on the server stay.",
			v.source.name
		)),
		post_to(&format!("{at}/delete"))
	);
	let id = manage_id(v);
	Dialog::new(Id::new(&id), &v.source.name)
		.description("Changes apply from the next deploy of each app.")
		.body(body)
		.footer(html! {
			(Button::new("Delete source")
				.variant(Variant::DangerSolid)
				.icon(icon::TRASH)
				.attr("data-on:click", &delete))
			(Button::new("Done").closes(Id::new(&id)))
		})
		.render()
}

fn add_form(team: TeamId, servers: &[(ServerId, String)]) -> Markup {
	let submit = format!("evt.preventDefault(); {}", post_to(&base(team)));
	let ids: Vec<String> = servers.iter().map(|(id, _)| id.to_string()).collect();
	let server = ids.iter().zip(servers).fold(
		SelectField::new(Label("Server"), "vs_server").option("", "Choose a server"),
		|select, (id, (_, name))| select.option(id, name),
	);
	let body = html! {
		form class="flex flex-col gap-4" method="post" "data-on:submit"=(submit) {
			(Input::new(Label("Name"), "vs_name")
				.autocomplete("off")
				.required()
				.attr("maxlength", 60)
				.flag("data-bind:vs_name"))
			div class="ui-pair" {
				(server.required().flag("data-bind:vs_server"))
				(Input::new(Label("Folder on the server"), "vs_root")
					.placeholder("/srv/volumes")
					.autocomplete("off")
					.required()
					.class("font-mono")
					.attr("spellcheck", "false")
					.flag("data-bind:vs_root"))
			}
			(SelectField::new(Label("What teams see"), "vs_access")
				.option("per-team", "A folder per team, read and write")
				.option("per-team-ro", "A folder per team, read only")
				.option("whole-ro", "The whole folder, read only")
				.option("whole", "The whole folder, read and write")
				.flag("data-bind:vs_access"))
			(Checkbox::new(Label("Relabel for SELinux, shared between containers"), "vs_relabel")
				.id("volume-source-relabel")
				.flag("data-bind:vs_relabel"))
			(form_error())
			div class="ui-actions justify-end" {
				(Button::new("Add source").variant(Variant::Primary).icon(icon::PLUS).submit())
			}
		}
	};
	Card::new()
		.title("New source")
		.description("A folder of one server. To offer a network share, mount it on the server and register the mount point.")
		.body(body)
		.render()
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
						(Button::new("Test")
							.trailing(html! { span class="sr-only" { " " (v.source.name) } })
							.attr("data-on:click", &test))
						(Button::new("Manage")
							.opens(Id::new(&manage_id(v)))
							.trailing(html! { span class="sr-only" { " " (v.source.name) } }))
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
			(Card::new().title("Sources").body(html! {
				@if rows.is_empty() {
					p class="ui-lede" { "No sources yet. Teams can use one once you add it and grant it to them." }
				} @else {
					(table("volume-sources", "Volume sources", &["Source", "Folder", "Server", "Access", "Teams", "Used by", ""], &rows))
				}
				(form_error())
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
mod tests;
