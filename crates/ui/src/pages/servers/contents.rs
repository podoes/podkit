//! A server's Containers and Volumes tabs. Containers lists what podkit runs there, with the
//! per-container list still to come; Volumes lists the applications' volumes on the server.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::ServerTab;
use super::detail::Frame;
use crate::charts::{Unit, format_value};
use crate::components::{empty_state, later_notice, later_table, status_badge, table};
use crate::error;
use crate::extract::TeamCtx;
use crate::pages::infrastructure::{kind_label, resource_href, state_of};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::infrastructure::service::{self as infrastructure_service, Tenant};
use podkit_core::state::AppState;
use podkit_core::volumes::service::{self as volumes, ServerVolume};

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/servers/{server_id}/containers",
			get(containers),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/volumes",
			get(volumes_tab),
		)
}

/// What podkit runs on the server, with its state and memory.
fn runs_here(ctx: &TeamCtx, server: ServerId, tenants: &[Tenant]) -> Markup {
	let rows: Vec<Vec<Markup>> = tenants
		.iter()
		.filter(|t| t.server_id == server)
		.map(|t| {
			vec![
				html! {
					span class="ui-infra-what" {
						a class="font-medium underline-offset-4 hover:underline" href=(resource_href(ctx.team.id, t.project_id, &t.kind, t.id)) { (t.name) }
						span class="ui-row-sub" { (t.project_name) " / " (t.environment_name) }
					}
				},
				html! { (kind_label(&t.kind)) },
				status_badge(state_of(&t.status)),
				html! {
					@if let Some(mem) = t.mem { (format_value(Unit::Bytes, mem as f64)) }
					@else { span class="text-muted-foreground" { "–" } }
				},
			]
		})
		.collect();
	html! {
		section class="ui-stack" aria-labelledby="runs-title" {
			h2 id="runs-title" class="ui-sec-h" { "Runs here" }
			@if rows.is_empty() {
				p class="ui-lede" { "Nothing runs here yet." }
			} @else {
				(table("server-resources", "Resources on this server", &["Resource", "Kind", "State", "Memory"], &rows))
			}
		}
	}
}

async fn containers(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let frame = Frame::load(&s, &ctx, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let tenants = infrastructure_service::tenants(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let content = html! {
		(runs_here(&ctx, id, &tenants))
		section class="ui-stack" aria-labelledby="containers-title" {
			h2 id="containers-title" class="ui-sec-h" { "Containers" }
			(later_notice(
				"Every container on this server, with its image, state, owner, logs and details, including ones podkit did not start.",
				Some(&html! { "open a resource above for its logs and terminal." }),
			))
			(later_table("Containers", &["Container", "Image", "State", "Owner"], "Containers are not listed yet."))
		}
	};
	Ok(frame.render(&ctx, ServerTab::Containers, Some("Containers"), &content))
}

fn volume_table(ctx: &TeamCtx, volumes: &[ServerVolume]) -> Markup {
	let rows: Vec<Vec<Markup>> = volumes
		.iter()
		.map(|v| {
			vec![
				html! { a class="font-mono underline-offset-4 hover:underline" href=(format!("/teams/{}/projects/{}/volumes/{}", ctx.team.id, v.project_id, v.id)) { (v.name) } },
				html! {
					span class="ui-infra-what" {
						@match (v.application_id, &v.application_name) {
							(Some(id), Some(name)) => a class="font-medium underline-offset-4 hover:underline" href=(resource_href(ctx.team.id, v.project_id, "application", id)) { (name) },
							_ => span { "Not mounted" },
						}
						span class="ui-row-sub" { (v.project_name) }
					}
				},
				html! { span class="font-mono" { (v.mount_path.as_deref().unwrap_or("\u{2014}")) } },
			]
		})
		.collect();
	table(
		"server-volumes",
		"Volumes on this server",
		&["Volume", "Application", "Mounted at"],
		&rows,
	)
}

async fn volumes_tab(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let frame = Frame::load(&s, &ctx, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let listed = if ctx.perms.can(Action::Read, Resource::Volume) {
		Some(
			volumes::on_server(&s.db, ctx.user.id, ctx.team.id, id)
				.await
				.map_err(|e| error::page(&ctx, &e))?,
		)
	} else {
		None
	};
	let content = html! {
		section class="ui-stack" aria-labelledby="volumes-title" {
			h2 id="volumes-title" class="ui-sec-h" { "Application volumes" }
			p class="ui-lede" { "Databases, models and stacks keep their data in volumes of their own, shown on their pages." }
			@match &listed {
				None => p class="ui-lede" { "You don't have permission to see volumes." },
				Some(volumes) if volumes.is_empty() => (empty_state("hard-drive", "No application volumes on this server.", Some("A volume added to an application on this server is listed here."), None)),
				Some(volumes) => (volume_table(&ctx, volumes)),
			}
		}
	};
	Ok(frame.render(&ctx, ServerTab::Volumes, Some("Volumes"), &content))
}
