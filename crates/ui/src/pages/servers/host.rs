//! A server's Containers tab: every container on its host, one container podkit did not make,
//! and the images and volumes nothing uses. Who may see any of it is
//! [`podkit_core::servers::host`]'s to say.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use super::ServerTab;
use super::contents::runs_here;
use super::detail::Frame;
use crate::charts::{Unit, format_value};
use crate::components::{
	BUTTON_DANGER, BUTTON_OUTLINE, BannerKind, Size, TabItem, Variant, banner, button_class,
	dialog, dialog_cancel, dialog_open_button, empty_state, log_viewer, table, tabs,
};
use crate::extract::TeamCtx;
use crate::live::{container_log, log_failure};
use crate::pages::infrastructure::{kind_label, resource_href};
use crate::pages::projects::cards::relative_time;
use crate::pages::terminal;
use crate::{error, sse};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::infrastructure::service as infrastructure_service;
use podkit_core::servers::host::{self, ContainerView, Listing};
use podkit_core::state::AppState;
use podkit_core::terminal::service::{Caller, Subject};
use proto::ContainerState;
use proto::host::{HostAction, HostInspect, Pruned, Reclaimable};

const LOG_ID: &str = "host-log";
const UNUSED_ID: &str = "host-unused";

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/servers/{server_id}/containers",
			get(containers),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/containers/{container}",
			get(container),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/containers/{container}/logs",
			get(logs),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/containers/{container}/terminal",
			get(shell),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/containers/{container}/{action}",
			post(act),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/unused",
			get(unused).post(prune),
		)
}

fn caller(ctx: &TeamCtx) -> Caller {
	Caller {
		user: ctx.user.id,
		grant: None,
	}
}

fn list_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}/containers")
}

fn unused_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}/unused")
}

fn render(frame: &Frame, ctx: &TeamCtx, content: &Markup) -> Markup {
	frame.render(ctx, ServerTab::Containers, Some("Containers"), content)
}

async fn load(s: &AppState, ctx: &TeamCtx, id: ServerId) -> Result<Frame, Response> {
	Frame::load(s, ctx, id)
		.await
		.map_err(|e| error::page(ctx, &e))
}

/// Which rows the list shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Show {
	#[default]
	All,
	Managed,
	Unmanaged,
	Running,
	Stopped,
}

impl Show {
	const ALL: [(Self, &'static str); 5] = [
		(Self::All, "All"),
		(Self::Managed, "Managed"),
		(Self::Unmanaged, "Unmanaged"),
		(Self::Running, "Running"),
		(Self::Stopped, "Stopped"),
	];

	/// Its name in the query.
	const fn key(self) -> &'static str {
		match self {
			Self::All => "all",
			Self::Managed => "managed",
			Self::Unmanaged => "unmanaged",
			Self::Running => "running",
			Self::Stopped => "stopped",
		}
	}

	fn keeps(self, c: &ContainerView) -> bool {
		let running = c.state == ContainerState::Running;
		match self {
			Self::All => true,
			Self::Managed => c.managed,
			Self::Unmanaged => !c.managed,
			Self::Running => running,
			Self::Stopped => !running,
		}
	}
}

#[derive(Deserialize)]
struct ListQuery {
	#[serde(default)]
	show: Show,
}

fn state_word(state: ContainerState) -> Markup {
	let (key, label) = match state {
		ContainerState::Created => ("pending", "Created"),
		ContainerState::Running => ("running", "Running"),
		ContainerState::Paused => ("stopped", "Paused"),
		ContainerState::Restarting => ("deploying", "Restarting"),
		ContainerState::Exited => ("stopped", "Exited"),
		ContainerState::Dead => ("failed", "Dead"),
		ContainerState::Unknown => ("stopped", "Unknown"),
	};
	html! {
		span class="ui-badge" data-status=(key) {
			span class="ui-dot" aria-hidden="true" {}
			span { (label) }
		}
	}
}

fn dash() -> Markup {
	html! { span class="text-muted-foreground" { "\u{2013}" } }
}

fn owner_cell(ctx: &TeamCtx, c: &ContainerView) -> Markup {
	if !c.managed {
		return html! { "Unmanaged" };
	}
	let Some(owner) = &c.owner else {
		return html! { "podkit" };
	};
	html! {
		span class="ui-infra-what" {
			@if owner.team_id == ctx.team.id.0 {
				a class="font-medium underline-offset-4 hover:underline" href=(resource_href(ctx.team.id, owner.project_id, &owner.kind, owner.id)) { (owner.name) }
				span class="ui-row-sub" { (kind_label(&owner.kind)) " \u{b7} " (owner.project_name) }
			} @else {
				span class="font-medium" { (owner.name) }
				span class="ui-row-sub" { (kind_label(&owner.kind)) " \u{b7} " (owner.team_name) " / " (owner.project_name) }
			}
		}
	}
}

fn container_table(ctx: &TeamCtx, server: ServerId, containers: &[&ContainerView]) -> Markup {
	let now = OffsetDateTime::now_utc();
	let rows: Vec<Vec<Markup>> = containers
		.iter()
		.map(|c| {
			vec![
				html! {
					@if c.managed {
						span class="font-mono" { (c.name) }
					} @else {
						a class="font-mono underline-offset-4 hover:underline" href=(format!("{}/{}", list_url(ctx.team.id, server), c.id)) { (c.name) }
					}
				},
				html! { @if c.image.is_empty() { (dash()) } @else { span class="font-mono" { (c.image) } } },
				state_word(c.state),
				html! { @if c.ports.is_empty() { (dash()) } @else { span class="font-mono" { (c.ports.join(", ")) } } },
				html! { @match c.cpu_percent { Some(cpu) => (format_value(Unit::Percent, cpu)), None => (dash()) } },
				html! { @match c.mem_used { Some(mem) => (format_value(Unit::Bytes, mem as f64)), None => (dash()) } },
				html! { @match OffsetDateTime::from_unix_timestamp(c.created) { Ok(at) => (relative_time(at, now)), Err(_) => (dash()) } },
				owner_cell(ctx, c),
			]
		})
		.collect();
	table(
		"host-containers",
		"Containers on this server",
		&[
			"Container",
			"Image",
			"State",
			"Ports",
			"CPU",
			"Memory",
			"Created",
			"Owner",
		],
		&rows,
	)
}

fn host_note(listing: &Listing) -> Markup {
	let user = listing.user.as_deref().unwrap_or("the agent's user");
	html! {
		p class="ui-lede" {
			@if listing.rootless == Some(false) {
				"This is the Podman of " strong { (user) } ", which runs as root."
			} @else {
				"This is the rootless Podman of the user " strong { (user) } ". Containers other users run on this host, root's too, are not listed."
			}
		}
	}
}

fn listing_section(ctx: &TeamCtx, server: ServerId, listing: &Listing, show: Show) -> Markup {
	let base = list_url(ctx.team.id, server);
	let hrefs = Show::ALL.map(|(value, _)| format!("{base}?show={}", value.key()));
	let shown: Vec<&ContainerView> = listing
		.containers
		.iter()
		.filter(|c| show.keeps(c))
		.collect();
	html! {
		section class="ui-stack" aria-labelledby="containers-title" {
			h2 id="containers-title" class="ui-sec-h" { "Containers" }
			(host_note(listing))
			p class="ui-lede" { "What podkit runs is read-only here: act on it through its resource. Unmanaged containers are outside podkit's limits and policies." }
			// Tabs, not chips: five of them scroll in one row on a phone.
			(tabs("Show containers", &Show::ALL.map(|(value, label)| TabItem {
				label,
				href: &hrefs[value as usize],
				current: value == show,
			})))
			@if shown.is_empty() {
				(empty_state("box", "No containers to show.", None, None))
			} @else {
				(container_table(ctx, server, &shown))
			}
		}
		section class="ui-stack" aria-labelledby="unused-title" {
			h2 id="unused-title" class="ui-sec-h" { "Unused images and volumes" }
			p class="ui-lede" { "See what a prune would remove, and its size, before anything is removed." }
			div {
				a class=(button_class(Variant::Outline, Size::Sm)) href=(unused_url(ctx.team.id, server)) { "Preview prune" }
			}
		}
	}
}

async fn containers(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	Query(query): Query<ListQuery>,
) -> Result<Markup, Response> {
	let frame = load(&s, &ctx, id).await?;
	let listed = host::list(&s, &caller(&ctx), ctx.team.id, id).await;
	let content = match listed {
		Ok(listing) => listing_section(&ctx, id, &listing, query.show),
		// What the team itself runs there stays visible to anyone who sees the server.
		Err(e) => {
			let tenants = infrastructure_service::tenants(&s.db, ctx.user.id, ctx.team.id)
				.await
				.map_err(|e| error::page(&ctx, &e))?;
			html! {
				(runs_here(&ctx, id, &tenants))
				section class="ui-stack" aria-labelledby="containers-title" {
					h2 id="containers-title" class="ui-sec-h" { "Containers" }
					@if matches!(e, ServerError::Forbidden) {
						p class="ui-lede" {
							@if frame.server().is_local {
								"Every container on this host is shown only to the instance administrator: all teams share it."
							} @else {
								"You don't have permission to see every container on this server."
							}
						}
					} @else {
						(banner(BannerKind::Warning, Some("The containers could not be listed."), &error::message(&e), None))
					}
				}
			}
		}
	};
	Ok(render(&frame, &ctx, &content))
}

#[derive(Deserialize)]
struct RevealQuery {
	#[serde(default)]
	reveal: bool,
}

/// A button that asks before it posts.
fn confirmed(id: &str, label: &str, description: &str, url: &str, class: &str) -> Markup {
	html! {
		(dialog_open_button(id, class, &html! { (label) }))
		(dialog(id, &format!("{label} this container?"), Some(description), &html! {}, &html! {
			(dialog_cancel(BUTTON_OUTLINE, &html! { "Cancel" }))
			button type="button" class=(BUTTON_DANGER) "data-on:click"=(format!("@post({})", sse::js_string(url))) "data-indicator:_busy" "data-attr:disabled"="$_busy" { (label) }
		}))
	}
}

fn actions(ctx: &TeamCtx, server: ServerId, c: &HostInspect) -> Markup {
	let base = format!("{}/{}", list_url(ctx.team.id, server), c.id);
	let update = ctx.perms.can(Action::Update, Resource::HostContainer);
	let running = c.state == ContainerState::Running;
	// Small, so the four stand in one row on a phone.
	let small = button_class(Variant::Outline, Size::Sm);
	html! {
		div class="flex flex-wrap items-center gap-2" {
			@if update && !running {
				button type="button" class=(&small) "data-on:click"=(format!("@post('{base}/start')")) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Start" }
			}
			@if update && running {
				(confirmed("stop-container", "Stop", "Its processes are told to stop, then killed.", &format!("{base}/stop"), &small))
				(confirmed("restart-container", "Restart", "It is stopped and started again.", &format!("{base}/restart"), &small))
			}
			@if ctx.perms.can(Action::Delete, Resource::HostContainer) {
				(confirmed("remove-container", "Remove", "The container and what was written inside it are gone for good. Its volumes are kept, anonymous ones too; they then show under unused volumes.", &format!("{base}/remove"), &format!("{BUTTON_DANGER} ui-button-sm")))
			}
			@if running && terminal::allowed(ctx) {
				a class=(&small) href=(format!("{base}/terminal")) data-nav="false" { "Terminal" }
			}
		}
	}
}

fn lines(title: &str, values: &[String]) -> Markup {
	html! {
		@if !values.is_empty() {
			h3 class="ui-row-sub" { (title) }
			pre class="overflow-x-auto rounded-[length:var(--r-md)] border border-border bg-card p-3 font-mono text-xs" tabindex="0" {
				(values.join("\n"))
			}
		}
	}
}

fn configuration(c: &HostInspect, reveal_url: Option<&str>) -> Markup {
	html! {
		section class="ui-stack" aria-labelledby="config-title" {
			h2 id="config-title" class="ui-sec-h" { "Environment and command" }
			@match &c.secrets {
				Some(secrets) => {
					(lines("Environment", &secrets.env))
					(lines("Entrypoint", &secrets.entrypoint))
					(lines("Command", &secrets.command))
					(lines("Healthcheck", &secrets.healthcheck))
					(lines("Labels", &secrets.labels))
				}
				None => {
					p class="ui-lede" { "Values, the command line, the healthcheck and label values are hidden: any of them can hold a password." }
					(lines("Environment variables", &c.env_names))
					(lines("Labels", &c.label_names))
					@if let Some(url) = reveal_url {
						div { a class=(button_class(Variant::Outline, Size::Sm)) href=(url) { "Show values" } }
					}
				}
			}
		}
	}
}

fn detail(ctx: &TeamCtx, server: ServerId, c: &HostInspect, may_reveal: bool) -> Markup {
	let base = format!("{}/{}", list_url(ctx.team.id, server), c.id);
	let joined = |values: &[String]| {
		if values.is_empty() {
			"\u{2013}".to_owned()
		} else {
			values.join(", ")
		}
	};
	let mounts: Vec<Vec<Markup>> = c
		.mounts
		.iter()
		.map(|m| {
			vec![
				html! { (m.kind) },
				html! { span class="font-mono" { (m.source) } },
				html! { span class="font-mono" { (m.destination) } },
				html! { @if m.read_only { "Read only" } @else { "Read and write" } },
			]
		})
		.collect();
	let reveal = format!("{base}?reveal=true");
	html! {
		section class="ui-stack" aria-labelledby="container-title" {
			h2 id="container-title" class="ui-sec-h" { (c.name) }
			(actions(ctx, server, c))
			dl class="ui-facts" {
				@for (label, value) in [
					("State", None),
					("Image", Some(c.image.clone())),
					("Ports", Some(joined(&c.ports))),
					("Networks", Some(joined(&c.networks))),
					("Restart policy", Some(c.restart_policy.clone())),
					("Exit code", c.exit_code.filter(|_| c.state != ContainerState::Running).map(|n| n.to_string())),
					("Id", Some(c.id.chars().take(12).collect())),
				] {
					@if label == "State" {
						div class="ui-fact" { dt { (label) } dd { (state_word(c.state)) } }
					} @else if let Some(value) = value {
						div class="ui-fact" { dt { (label) } dd class="break-all" { (value) } }
					}
				}
			}
		}
		section class="ui-stack" aria-labelledby="log-title" {
			h2 id="log-title" class="ui-sec-h" { "Log" }
			(log_viewer(LOG_ID, "Container log", &format!("{base}/logs")))
		}
		(configuration(c, may_reveal.then_some(reveal.as_str())))
		section class="ui-stack" aria-labelledby="mounts-title" {
			h2 id="mounts-title" class="ui-sec-h" { "Mounts" }
			@if mounts.is_empty() {
				p class="ui-lede" { "Nothing is mounted." }
			} @else {
				(table("host-mounts", "Mounts of this container", &["Kind", "Source", "Mounted at", "Access"], &mounts))
			}
		}
	}
}

async fn container(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, container)): Path<(TeamId, ServerId, String)>,
	Query(query): Query<RevealQuery>,
) -> Result<Markup, Response> {
	let frame = load(&s, &ctx, id).await?;
	let fail = |e: ServerError| error::page(&ctx, &e);
	let found = host::inspect(&s, &caller(&ctx), ctx.team.id, id, &container, query.reveal)
		.await
		.map_err(fail)?;
	let may_reveal = host::may_reveal(&s.db, &caller(&ctx), ctx.team.id)
		.await
		.map_err(fail)?;
	Ok(render(&frame, &ctx, &detail(&ctx, id, &found, may_reveal)))
}

async fn logs(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, id, container)): Path<(TeamId, ServerId, String)>,
) -> Response {
	match host::logs(&s, &caller(&ctx), ctx.team.id, id, &container, 300, true).await {
		Ok(events) => container_log(
			events,
			LOG_ID,
			StreamAccess::watch(
				&s,
				token,
				ctx.user.id,
				ctx.team.id,
				Need::Host(Action::Read, id),
			),
		),
		Err(e) => log_failure(LOG_ID, &e),
	}
}

async fn shell(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, container)): Path<(TeamId, ServerId, String)>,
) -> Result<Markup, Response> {
	let frame = load(&s, &ctx, id).await?;
	let fail = |e: ServerError| error::page(&ctx, &e);
	if !terminal::allowed(&ctx) {
		return Err(fail(ServerError::Forbidden));
	}
	let found = host::inspect(&s, &caller(&ctx), ctx.team.id, id, &container, false)
		.await
		.map_err(fail)?;
	let panel = terminal::panel(
		&s,
		&ctx,
		None,
		&Subject::Host(id, container),
		"container",
		&found.name,
		found.state == ContainerState::Running,
	)
	.await;
	let back = format!("{}/{}", list_url(ctx.team.id, id), found.id);
	let content = html! {
		section class="ui-stack" aria-labelledby="shell-title" {
			h2 id="shell-title" class="ui-sec-h" { "Terminal in " a class="underline" href=(back) { (found.name) } }
			(panel)
		}
	};
	Ok(render(&frame, &ctx, &content))
}

async fn act(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id, container, action)): Path<(TeamId, ServerId, String, String)>,
) -> Response {
	let result = match HostAction::parse(&action) {
		Some(action) => host::act(&s, &caller(&ctx), ctx.team.id, id, &container, action)
			.await
			.map(|()| action),
		None => Err(ServerError::NotFound),
	};
	match result {
		Ok(HostAction::Remove) => sse::redirect(&list_url(ctx.team.id, id)).into_response(),
		Ok(_) => sse::reload().into_response(),
		Err(e) => sse::script("document.querySelectorAll('dialog[open]').forEach(d => d.close())")
			.and(sse::error(&error::message(&e)))
			.into_response(),
	}
}

fn size(bytes: u64) -> String {
	format_value(Unit::Bytes, bytes as f64)
}

fn reclaimable_section(ctx: &TeamCtx, server: ServerId, found: &Reclaimable) -> Markup {
	let images: Vec<Vec<Markup>> = found
		.images
		.iter()
		.map(|i| {
			let short: String = i.id.chars().take(12).collect();
			vec![
				html! { span class="font-mono break-all" { @if i.refs.is_empty() { "untagged" } @else { (i.refs.join(", ")) } } },
				html! { span class="font-mono" { (short) } },
				html! { (size(i.size)) },
			]
		})
		.collect();
	let volumes: Vec<Vec<Markup>> = found
		.volumes
		.iter()
		.map(|v| {
			vec![
				html! { span class="font-mono break-all" { (v.name) } },
				html! { @match v.size { Some(bytes) => (size(bytes)), None => "Not measured" } },
			]
		})
		.collect();
	let total: u64 = found
		.images
		.iter()
		.map(|i| i.size)
		.chain(found.volumes.iter().filter_map(|v| v.size))
		.sum();
	let signals = json!({
		"images": found.images.iter().map(|i| &i.id).collect::<Vec<_>>(),
		"volumes": found.volumes.iter().map(|v| &v.name).collect::<Vec<_>>(),
	})
	.to_string();
	let summary = format!(
		"{} and {}, up to {}",
		count(images.len(), "image"),
		count(volumes.len(), "volume"),
		size(total)
	);
	let post = format!("@post('{}')", unused_url(ctx.team.id, server));
	html! {
		@if images.is_empty() && volumes.is_empty() {
			(empty_state("box", "Nothing to prune.", Some("No unused image or volume that podkit does not keep."), None))
		} @else {
			div class="ui-stack" data-signals=(signals) {
				p class="ui-lede" { (summary) ". Images that share layers free less than their sizes add up to. No container mounts these volumes, but their data may still be wanted: read the names." }
				@if !images.is_empty() {
					(table("unused-images", "Unused images", &["Image", "Id", "Size"], &images))
				}
				@if !volumes.is_empty() {
					(table("unused-volumes", "Unused volumes", &["Volume", "Size"], &volumes))
				}
				@if ctx.perms.can(Action::Delete, Resource::HostContainer) {
					div { (dialog_open_button("prune-host", BUTTON_DANGER, &html! { "Remove these" })) }
					(dialog("prune-host", "Remove these images and volumes?", Some(&format!("{summary}. The data in the volumes is gone for good.")), &html! {}, &html! {
						(dialog_cancel(BUTTON_OUTLINE, &html! { "Cancel" }))
						button type="button" class=(BUTTON_DANGER) "data-on:click"=(post) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Remove" }
					}))
				}
			}
		}
	}
}

fn count(n: usize, what: &str) -> String {
	format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

async fn unused(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let frame = load(&s, &ctx, id).await?;
	let found = host::reclaimable(&s, &caller(&ctx), ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let content = html! {
		section class="ui-stack" aria-labelledby="unused-title" {
			h2 id="unused-title" class="ui-sec-h" { "Unused images and volumes" }
			p class="ui-lede" { "Never listed: podkit's volumes, images a container uses (stopped ones too), and images podkit built or may roll back to." }
			div id=(UNUSED_ID) { (reclaimable_section(&ctx, id, &found)) }
			div { a class="underline" href=(list_url(ctx.team.id, id)) { "Back to the containers" } }
		}
	};
	Ok(render(&frame, &ctx, &content))
}

#[derive(Deserialize)]
struct PruneSignals {
	#[serde(default)]
	images: Vec<String>,
	#[serde(default)]
	volumes: Vec<String>,
}

fn pruned_note(pruned: &Pruned) -> Markup {
	html! {
		div id=(UNUSED_ID) class="ui-stack" {
			p role="status" {
				"Removed " (count(pruned.images.len(), "image")) " and " (count(pruned.volumes.len(), "volume")) "."
				@if !pruned.skipped.is_empty() {
					" Left in place, in use again or gone: " (pruned.skipped.join(", ")) "."
				}
			}
		}
	}
}

async fn prune(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(chosen): ReadSignals<PruneSignals>,
) -> Response {
	match host::prune(
		&s,
		&caller(&ctx),
		ctx.team.id,
		id,
		chosen.images,
		chosen.volumes,
	)
	.await
	{
		Ok(pruned) => sse::patch(&pruned_note(&pruned)).into_response(),
		Err(e) => sse::script("document.querySelectorAll('dialog[open]').forEach(d => d.close())")
			.and(sse::error(&error::message(&e)))
			.into_response(),
	}
}
