//! A server's Overview: status and facts (with the hardware the agent reported), what runs on
//! it, the live bootstrap log, re-run, host key reset (behind a confirm), drain (`super::drain`) and delete
//! (behind a confirm).

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::usage::memory_of;
use super::{
	ServerTab, crumbs, detail_url, host_port, human_mb, list_url, local_badge, server_tabs,
};
use crate::charts::{Unit, format_value};
use crate::components::{
	BUTTON_DANGER, BUTTON_OUTLINE, BannerKind, INPUT, banner, dialog, dialog_cancel,
	dialog_open_button, icon, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::live::{job_log, log_view};
use crate::pages::infrastructure::{kind_label, resource_href, state_of};
use crate::pages::projects::cards::relative_time;
use crate::pages::security;
use crate::status::{Status, poll, status_badge};
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::infrastructure::service::{self as infrastructure_service, Tenant};
use podkit_core::jobs::{Job, JobStatus};
use podkit_core::metrics::forecast::{self, DiskForecast};
use podkit_core::metrics::{Range, ServerPoint, service as metrics_service};
use podkit_core::servers::PodmanFacts;
use podkit_core::servers::health::{self, Availability};
use podkit_core::servers::service;
use podkit_core::servers::{Server, host_key_fingerprint};
use podkit_core::state::AppState;

const LOG_ID: &str = "bootstrap-log";
const RESET_DIALOG: &str = "reset-host-key";
const DELETE_DIALOG: &str = "delete-server";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/servers/{server_id}", get(detail))
		.route("/teams/{team_id}/servers/{server_id}/status", get(status))
		.route(
			"/teams/{team_id}/servers/{server_id}/log",
			get(bootstrap_log),
		)
		.route(
			"/teams/{team_id}/servers/{server_id}/bootstrap",
			post(bootstrap),
		)
		.route("/teams/{team_id}/servers/{server_id}/delete", post(remove))
}

fn job_label(status: JobStatus) -> &'static str {
	match status {
		JobStatus::Queued => "queued",
		JobStatus::Running => "running",
		JobStatus::Succeeded => "finished",
		JobStatus::Failed => "failed",
		JobStatus::Cancelled => "cancelled",
	}
}

fn job_in_flight(job: Option<&Job>) -> bool {
	job.is_some_and(|j| matches!(j.status, JobStatus::Queued | JobStatus::Running))
}

/// The message line of one action. Each action has its own signal, so a refusal shows only
/// where it was asked for.
fn action_error(signal: &str) -> Markup {
	html! {
		p class="text-sm text-destructive" role="alert" "data-show"=(format!("${signal}")) "data-text"=(format!("${signal}")) style="display: none" {}
	}
}

fn fact(label: &str, value: &Markup) -> Markup {
	html! {
		div class="ui-fact" {
			dt { (label) }
			dd { (value) }
		}
	}
}

/// One cell of the hardware strip: an icon, what it is, the figure and a line under it.
struct HwCell {
	icon: &'static str,
	key: &'static str,
	value: String,
	sub: String,
	/// A second line under `sub`, when the cell has one.
	note: Option<String>,
}

/// The cells of the strip, from what the agent last reported. Empty until it has. The disk
/// cell carries the `forecast`, when there is one.
fn hardware_cells(server: &Server, forecast: Option<DiskForecast>) -> Vec<HwCell> {
	let Some(hw) = server.hardware.as_ref().map(|h| &h.0) else {
		return Vec::new();
	};
	let mut cells = Vec::new();
	if hw.cpu.threads > 0 || !hw.cpu.model.is_empty() {
		cells.push(HwCell {
			icon: "cpu",
			key: "CPU",
			value: hw.cpu.model.clone(),
			sub: format!("{} threads", hw.cpu.threads),
			note: None,
		});
	}
	if hw.memory.total_mb > 0 {
		cells.push(HwCell {
			icon: "memory-stick",
			key: "RAM",
			value: human_mb(hw.memory.total_mb),
			sub: format!("{} available", human_mb(hw.memory.available_mb)),
			note: None,
		});
	}
	for gpu in &hw.gpus {
		cells.push(HwCell {
			icon: "zap",
			key: "GPU",
			value: gpu.name.clone(),
			sub: match gpu.vram_used_mb {
				Some(used) => format!("{} VRAM · {} in use", human_mb(gpu.vram_mb), human_mb(used)),
				None => format!("{} VRAM", human_mb(gpu.vram_mb)),
			},
			note: None,
		});
	}
	if let Some(disk) = hw.disks.iter().max_by_key(|d| d.total_mb) {
		cells.push(HwCell {
			icon: "hard-drive",
			key: "Disk",
			value: human_mb(disk.total_mb),
			sub: format!("{} free", human_mb(disk.free_mb)),
			note: forecast.map(DiskForecast::label),
		});
	}
	cells
}

/// The hardware strip: hairline cells, no cards.
fn hardware_strip(server: &Server, forecast: Option<DiskForecast>) -> Markup {
	let cells = hardware_cells(server, forecast);
	html! {
		@if cells.is_empty() {
			p class="ui-lede" { "Hardware not reported yet." }
		} @else {
			ul class="ui-hw" aria-label="Hardware" {
				@for c in &cells {
					li class="ui-hw-item" {
						(icon(c.icon))
						div class="ui-hw-text" {
							p class="ui-hw-k" { (c.key) }
							p class="ui-hw-v" title=(c.value) { (c.value) }
							p class="ui-hw-s" { (c.sub) }
							@if let Some(note) = &c.note {
								p class="ui-hw-s" { (note) }
							}
						}
					}
				}
			}
		}
	}
}

/// Status, message, hardware and facts of one server; patched in place by the poll.
fn status_region(
	ctx: &TeamCtx,
	server: &Server,
	podman: &PodmanFacts,
	job: Option<&Job>,
	forecast: Option<DiskForecast>,
	availability: &Availability,
) -> Markup {
	let fingerprint = server.host_key.as_deref().and_then(host_key_fingerprint);
	let url = format!("{}/status", detail_url(ctx.team.id, server.id));
	let polling = server.status.in_flight()
		|| job_in_flight(job)
		|| availability.state.is_some_and(Status::in_flight);
	let now = time::OffsetDateTime::now_utc();
	html! {
		div id="server-status" class="ui-stack" {
			@if let Some(job) = job {
				p class="ui-lede" { "Bootstrap " (job_label(job.status)) }
			}
			@if let Some(message) = &server.status_message {
				p class="ui-err" { (message) }
			}
			(hardware_strip(server, forecast))
			dl class="ui-facts" {
				@if let Some(state) = availability.state {
					(fact("Availability", &html! {
						(status_badge(state))
						@if let Some(since) = availability.since { " since " (relative_time(since, now)) }
						@if availability.held_since.is_some() {
							br;
							span class="text-xs text-muted-foreground" {
								"Most of the team's servers are out of reach at once, so this one is not marked down yet."
							}
						}
					}))
				}
				@if let Some(seen) = availability.last_seen_at {
					(fact("Last answered", &html! { (relative_time(seen, now)) }))
				}
				@if let Some(address) = availability.private_address {
					(fact("Private address", &html! { span class="font-mono" { (address) } }))
				}
				(fact("Address", &html! { (host_port(server)) }))
				@if let Some(user) = &server.ssh_user {
					(fact("SSH user", &html! { (user) }))
				}
				(fact("Podman socket", &html! { span class="font-mono" { (server.podman_socket_path) } }))
				(fact("Agent version", &html! { (server.agent_version.as_deref().unwrap_or("not installed yet")) }))
				(fact("Architecture", &html! { (server.arch.as_deref().unwrap_or("unknown")) }))
				@if let Some(version) = &podman.version {
					(fact("Podman", &html! { (version) }))
				}
				@if !server.is_local {
					(fact("Host key", &html! {
						@if let Some(fp) = &fingerprint {
							span class="font-mono text-xs break-all" { (fp) }
						} @else {
							"not pinned yet; the next bootstrap scans it"
						}
					}))
				}
			}
			(poll(&url, polling))
		}
	}
}

/// What a rootless server's ingress tells the applications behind it (`docs/trusted-proxies.md`).
/// Podman 6 can keep the visitor's address with one setting; older Podman cannot for the
/// networks podkit creates. `None` for a rootful server or when the agent has not said.
fn caller_address_note(podman: &PodmanFacts) -> Option<Markup> {
	if podman.rootless != Some(true) {
		return None;
	}
	let major = podman
		.version
		.as_deref()
		.and_then(|v| v.split('.').next())
		.and_then(|m| m.parse::<u32>().ok());
	let remedy = if major.is_some_and(|m| m >= 6) {
		"This Podman can keep the visitor's address: set rootless_port_forwarder = \"pasta\" in the [network] section of the podkit user's containers.conf (it needs a passt that ships pesto), then stop every container so the network namespace is made again."
	} else {
		"This Podman cannot keep the address for the networks podkit creates. Use rootful Podman, or Podman 6 or later, for allow lists and per-address rate limits."
	};
	Some(banner(
		BannerKind::Info,
		Some("Rootless Podman."),
		&format!(
			"The ingress and every application behind it see a container address instead of the visitor's, so allow lists match nobody and rate limits are shared by all callers. {remedy} See docs/trusted-proxies.md."
		),
		None,
	))
}

/// Re-run, reset host key and delete: the page's actions. The last two open a confirm.
fn actions(ctx: &TeamCtx, server: &Server, can_update: bool, can_delete: bool) -> Markup {
	let base = detail_url(ctx.team.id, server.id);
	let rerun = format!("@post('{base}/bootstrap')");
	html! {
		(super::drain::open_button(ctx, server))
		@if can_update {
			button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(rerun) "data-indicator:_busy" "data-attr:disabled"="$_busy" { (icon("refresh-cw")) "Re-run bootstrap" }
			(dialog_open_button(RESET_DIALOG, BUTTON_OUTLINE, &html! { (icon("key-round")) "Reset host key" }))
		}
		@if can_delete {
			(dialog_open_button(DELETE_DIALOG, BUTTON_DANGER, &html! { (icon("trash-2")) "Delete server" }))
		}
	}
}

fn reset_dialog(ctx: &TeamCtx, server: &Server) -> Markup {
	let reset = format!(
		"@post('{}/bootstrap?reset_host_key=true')",
		detail_url(ctx.team.id, server.id)
	);
	dialog(
		RESET_DIALOG,
		"Reset the host key?",
		None,
		&html! {
			p {
				"podkit pins the server's SSH host key the first time it connects and refuses any other key afterwards. "
				"Reset it only when you know the host changed, for example after reinstalling its OS. "
				"If you did not change the host, a different key can mean someone is intercepting the connection."
			}
		},
		&html! {
			form method="dialog" {
				button class=(BUTTON_OUTLINE) autofocus { "Cancel" }
			}
			button type="button" class=(BUTTON_DANGER) "data-on:click"=(reset) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Forget the key and bootstrap" }
		},
	)
}

fn delete_dialog(ctx: &TeamCtx, server: &Server) -> Markup {
	let post = format!("@post('{}/delete')", detail_url(ctx.team.id, server.id));
	dialog(
		DELETE_DIALOG,
		"Delete server",
		Some("podkit forgets this server. Nothing is removed from the host itself."),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Type " strong { (server.name) } " to confirm." }
				input class=(INPUT) type="text" autocomplete="off" aria-label="Server name" "data-bind:confirm";
				(action_error("_delete_error"))
			}
		},
		&html! {
			(dialog_cancel(BUTTON_OUTLINE, &html! { "Cancel" }))
			button type="button" class=(BUTTON_DANGER) "data-on:click"=(post) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Delete server" }
		},
	)
}

/// The state beside the server's name; the status poll patches it.
fn header_badge(server: &Server) -> Markup {
	html! { span id="server-badge" { (status_badge(server.status)) } }
}

/// The header every page of a server shares: name, state, address, the page's actions and
/// the tabs.
pub(crate) fn header(team: TeamId, server: &Server, tab: ServerTab, actions: &Markup) -> Markup {
	html! {
		div class="ui-stack" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					p class="ui-eyebrow" { a href=(list_url(team)) { "Servers" } }
					div class="ui-srv-title" {
						h1 { (server.name) }
						(header_badge(server))
						@if server.is_local { (local_badge()) }
					}
					p class="ui-lede" {
						"Linux"
						@if let Some(arch) = &server.arch { " · " (arch) }
						" · " (host_port(server))
						@if let Some(version) = &server.agent_version { " · agent " (version) }
					}
				}
				div class="ui-page-actions" { (actions) }
			}
			(server_tabs(team, server.id, tab))
		}
	}
}

/// What runs on the server: who uses its memory, and each resource with its state.
fn runs_here(
	ctx: &TeamCtx,
	server: ServerId,
	point: Option<&ServerPoint>,
	tenants: &[Tenant],
) -> Markup {
	let here: Vec<&Tenant> = tenants.iter().filter(|t| t.server_id == server).collect();
	let rows: Vec<Vec<Markup>> = here
		.iter()
		.map(|t| {
			vec![
				html! {
					span class="ui-infra-what" {
						a class="font-medium underline-offset-4 hover:underline" href=(resource_href(ctx.team.id, t.project_id, &t.kind, t.id)) { (t.name) }
						span class="ui-row-sub" { (t.project_name) " / " (t.environment_name) }
					}
				},
				html! { (kind_label(&t.kind)) },
				crate::components::status_badge(state_of(&t.status)),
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
			@if let Some(p) = point.filter(|p| p.mem_total > 0) { (memory_of(p, tenants, server)) }
			@if rows.is_empty() {
				p class="ui-lede" { "Nothing runs here yet." }
			} @else {
				(table("server-resources", "Resources on this server", &["Resource", "Kind", "State", "Memory"], &rows))
			}
		}
	}
}

/// When the server's disk fills at its recent rate, from the stored samples. `None` before
/// the agent reported a disk (there is no figure to put it beside) or when the read fails;
/// the caller has already checked `read server`.
async fn disk_forecast(s: &AppState, server: &Server) -> Option<DiskForecast> {
	let has_disk = server
		.hardware
		.as_ref()
		.is_some_and(|h| !h.disks.is_empty());
	if !has_disk {
		return None;
	}
	match forecast::disk(&s.db, server.id, time::OffsetDateTime::now_utc()).await {
		Ok(forecast) => Some(forecast),
		Err(e) => {
			tracing::warn!(server = %server.id, error = %e, "could not read the disk forecast");
			None
		}
	}
}

async fn detail(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let found = service::get(&s.db, ctx.user.id, ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let server = &found.server;
	let can_update = ctx.perms.can(Action::Update, Resource::Server) && !server.is_local;
	let can_delete = ctx.perms.can(Action::Delete, Resource::Server) && !server.is_local;
	let log_url = format!("{}/log", detail_url(ctx.team.id, server.id));
	let scan_settings = if security::can_see(&ctx) {
		podkit_core::scanning::service::settings(&s.db, ctx.user.id, ctx.team.id, server.id)
			.await
			.ok()
	} else {
		None
	};

	let availability = load_availability(&s, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let history = health::history(&s.db, ctx.team.id, server.id, super::availability::HISTORY)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let switching = podkit_core::servers::proxy_switch(&s.db, server.id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let draining_since = podkit_core::moves::draining_since(&s.db, server.id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let latest_drain = podkit_core::moves::latest_drain(&s.db, server.id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;

	let lent = podkit_core::placement::grants::list(&s.db, ctx.user.id, ctx.team.id, server.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;

	let tunnel = podkit_core::cloudflare::service::tunnel(&s, ctx.user.id, ctx.team.id, server.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let accounts = podkit_core::cloudflare::service::list_accounts(&s, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	let podman = podkit_core::servers::podman_facts(&s.db, server.id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let tenants = infrastructure_service::tenants(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let points = metrics_service::server(&s.db, ctx.user.id, ctx.team.id, id, Range::Hour)
		.await
		.unwrap_or_default();
	let mut crumbs = crumbs(&ctx);
	crumbs.push((server.name.as_str(), None));
	let body = html! {
		div class="ui-page-body ui-srv-detail" data-signals="{confirm: '', _busy: false, _error: '', _delete_error: ''}" {
			(header(ctx.team.id, server, ServerTab::Overview, &actions(&ctx, server, can_update, can_delete)))
			(form_error())
			@if let Some(note) = caller_address_note(&podman) { (note) }
			(status_region(&ctx, server, &podman, found.bootstrap.as_ref(), disk_forecast(&s, server).await, &availability))
			(runs_here(&ctx, server.id, points.last(), &tenants))
			(super::availability::section(&ctx, server, &availability, &history))
			(super::proxy::section(&ctx, server, s.config.ingress_proxy, switching.as_ref()))
			(super::tunnel::section(&ctx, server, tunnel.as_ref(), &accounts))
			@if server.is_local {
				(super::address::section(&ctx, server))
			}
			(super::drain::section(&ctx, server, draining_since, latest_drain.as_ref()))
			(super::grants::section(&ctx, server, &lent))
			@if let Some(settings) = scan_settings {
				(security::settings_card(&ctx, server.id, settings))
			}
			@if !server.is_local {
				section class="ui-stack" aria-labelledby="bootstrap-title" {
					h2 id="bootstrap-title" class="ui-sec-h" { "Bootstrap log" }
					@if found.bootstrap.is_some() {
						p class="ui-lede" { "Re-running reinstalls the agent and refreshes its service unit over SSH." }
						(log_view(LOG_ID, &log_url))
					} @else {
						p class="ui-lede" { "No bootstrap has run yet." }
					}
				}
			}
			@if can_update { (reset_dialog(&ctx, server)) }
			@if can_delete { (delete_dialog(&ctx, server)) }
			(super::drain::dialog_for(&ctx, server))
		}
	};
	Ok(app_page(&ctx, &server.name, &crumbs, &body))
}

async fn load_availability(s: &AppState, id: ServerId) -> Result<Availability, ServerError> {
	health::get(&s.db, id)
		.await?
		.ok_or(ServerError::ServerNotFound)
}

/// The polled re-render of the status region.
async fn status(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::get(&s.db, ctx.user.id, ctx.team.id, id).await {
		Ok(found) => {
			let forecast = disk_forecast(&s, &found.server).await;
			let availability = match load_availability(&s, id).await {
				Ok(availability) => availability,
				Err(e) => return error::action(&e),
			};
			let podman = match podkit_core::servers::podman_facts(&s.db, found.server.id).await {
				Ok(podman) => podman,
				Err(e) => return error::action(&ServerError::from(e)),
			};
			sse::patch(&html! {
				(header_badge(&found.server))
				(status_region(&ctx, &found.server, &podman, found.bootstrap.as_ref(), forecast, &availability))
			})
			.into_response()
		}
		Err(e) => error::action(&e),
	}
}

/// The newest bootstrap job's log as Datastar patches.
async fn bootstrap_log(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::get(&s.db, ctx.user.id, ctx.team.id, id).await {
		Ok(found) => job_log(&s, found.bootstrap.map(|j| j.id), LOG_ID),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct BootstrapQuery {
	#[serde(default)]
	reset_host_key: bool,
}

async fn bootstrap(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	Query(query): Query<BootstrapQuery>,
) -> Response {
	match service::bootstrap(&s, ctx.user.id, ctx.team.id, id, query.reset_host_key).await {
		// A reload shows the new job's log from its first line.
		Ok(server) => sse::redirect(&detail_url(ctx.team.id, server.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct DeleteSignals {
	confirm: String,
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<DeleteSignals>,
) -> Response {
	let result = async {
		// The name is checked after a read so a mistyped name never reaches
		// the delete; `remove` still authorizes the delete itself.
		let found = service::get(&s.db, ctx.user.id, ctx.team.id, id).await?;
		if sig.confirm != found.server.name {
			return Ok(None);
		}
		service::remove(&s, ctx.user.id, ctx.team.id, id).await?;
		Ok::<_, ServerError>(Some(found.server))
	}
	.await;
	match result {
		Ok(Some(_)) => sse::redirect(&list_url(ctx.team.id))
			.and(sse::signals(&json!({ "confirm": "", "_delete_error": "" })))
			.into_response(),
		Ok(None) => delete_error("The name doesn't match. Type it exactly to confirm."),
		Err(e) => delete_error(&error::message(&e)),
	}
}

fn delete_error(message: &str) -> Response {
	sse::signals(&json!({ "_delete_error": message })).into_response()
}
