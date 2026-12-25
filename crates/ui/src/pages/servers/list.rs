//! `/teams/{t}/servers`: the team's servers as cards (status, hardware, processor and disk
//! rings, who uses the memory) and the stepped "Add a server" dialog.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::field::{Input, InputKind};
use chadcn_components::icon as chad;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::key_picker::key_picker;
use super::usage::{load_ring, memory_of, percent};
use super::{detail_url, hardware_parts, host_port, list_url, local_badge, server_mark};
use crate::components::{Tone, badge, dialog, icon};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::live::log_view;
use crate::pages::infrastructure::{self, Tab};
use crate::sse::{self, js_string};
use crate::status::Status;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, SshKeyId, TeamId};
use podkit_core::infrastructure::service::{self as infrastructure_service, Tenant};
use podkit_core::metrics::{Range, ServerPoint, service as metrics_service};
use podkit_core::placement::grants::{self, Lent};
use podkit_core::servers::Server;
use podkit_core::servers::health::{self, Availability, State as Health};
use podkit_core::servers::service::{
	self, DEFAULT_PODMAN_SOCKET_PATH, DEFAULT_SSH_PORT, NewServer,
};
use podkit_core::ssh_keys::keygen::Kind;
use podkit_core::ssh_keys::service::{self as key_service, KeyChoice, KeyView, NewKey, Source};
use podkit_core::state::AppState;

const DIALOG_ID: &str = "add-server";
const DIALOG: Id<'static> = Id::new(DIALOG_ID);
const FORM_ID: &str = "add-server-form";
const LOG_ID: &str = "bootstrap-log";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/servers", get(page).post(create))
		.route("/teams/{team_id}/servers/rows", get(rows))
		.route(
			"/teams/{team_id}/servers/key",
			axum::routing::post(make_key),
		)
}

/// The last hour of one server, or nothing: a server without readings (or one the sampler
/// cannot reach) is shown without sparklines, never as an error.
async fn recent(s: &AppState, ctx: &TeamCtx, server: &Server) -> Vec<ServerPoint> {
	metrics_service::server(&s.db, ctx.user.id, ctx.team.id, server.id, Range::Hour)
		.await
		.unwrap_or_default()
}

/// A server's card: what it is, a ring each for processor and disk, one word for how it is
/// doing, and who uses its memory. The host key is on the server's own page.
fn server_card(
	ctx: &TeamCtx,
	server: &Server,
	points: &[ServerPoint],
	health: Option<Health>,
	draining: bool,
	tenants: &[Tenant],
) -> Markup {
	let hardware = hardware_parts(server);
	let last = points.last();
	let gpu = server
		.hardware
		.as_ref()
		.is_some_and(|h| !h.0.gpus.is_empty());
	html! {
		li class={ "ui-srv" @if draining { " ui-srv-draining" } } {
			div class="ui-srv-head" {
				span class="ui-pick-icon" aria-hidden="true" { (icon(if gpu { "cpu" } else { "server" })) }
				div class="ui-row-main" {
					h2 class="ui-row-name ui-srv-name" {
						a href=(detail_url(ctx.team.id, server.id)) class="ui-row-link" { (server.name) }
						@if server.is_local { " " (local_badge()) }
					}
					p class="ui-row-sub" {
						"Linux"
						@if let Some(arch) = &server.arch { " · " (arch) }
						" · " (host_port(server))
						@if let Some(version) = &server.agent_version { " · Agent " (version) }
					}
					p class="ui-row-sub" {
						@if hardware.is_empty() { "Hardware not reported yet." } @else { (hardware.join(" · ")) }
					}
					@if let Some(message) = &server.status_message {
						p class="ui-err" { (message) }
					}
				}
				@if let Some(p) = last {
					div class="ui-srv-rings" {
						@if let Some(cpu) = p.cpu { (load_ring("Processor", cpu)) }
						@if let Some(disk) = percent(p.disk_used, p.disk_total) { (load_ring("Disk", disk)) }
					}
				}
				div class="ui-row-end" {
					(server_mark(server.status, health, draining))
				}
			}
			@if let Some(p) = last.filter(|p| p.mem_total > 0) {
				(memory_of(p, tenants, server.id))
			} @else {
				p class="ui-row-sub" { "No readings yet." }
			}
		}
	}
}

/// A server another team lent to this one: no link and no actions, its owner manages it.
fn lent_card(server: &Lent) -> Markup {
	html! {
		li class="ui-srv" {
			div class="ui-srv-head" {
				span class="ui-pick-icon" aria-hidden="true" { (icon("server")) }
				div class="ui-row-main" {
					h2 class="ui-row-name" { (server.server_name) }
					p class="ui-row-sub" { "Lent by " (server.owner_name) }
				}
				div class="ui-row-end" { (badge(Tone::Neutral, "Lent")) }
			}
		}
	}
}

/// The rows. Re-fetched every few seconds while any server is pending, so its badge turns
/// by itself, and every 30 seconds for the figures.
fn server_list(ctx: &TeamCtx, loaded: &Loaded) -> Markup {
	let Loaded {
		servers,
		points,
		health,
		lent,
		draining,
		tenants,
	} = loaded;
	let pending = servers.iter().any(|s| s.status.in_flight());
	let rows_url = format!("{}/rows", list_url(ctx.team.id));
	html! {
		div id="server-list" {
			@if servers.is_empty() && lent.is_empty() {
				p class="ui-lede" { "Add a server, or ask the administrator to lend you one." }
			} @else {
				ul class="ui-srv-list ui-reveal" aria-label="Servers" {
					@for (server, points) in servers.iter().zip(points) {
						(server_card(ctx, server, points, health.get(&server.id).and_then(|a| a.state), draining.contains(&server.id), tenants))
					}
					@for server in lent { (lent_card(server)) }
				}
			}
			@if pending {
				(rows_poll(&rows_url, "3s"))
			}
		}
	}
}

/// A refresh of the card grid that waits while the tab is hidden or the add dialog is
/// open, and sends no signals: the dialog's SSH key signal must never reach a query string.
fn rows_poll(url: &str, every: &str) -> Markup {
	let action = format!(
		"document.hidden || document.querySelector('dialog[open]') || @get({}, {{filterSignals: {{include: /^$/}}}})",
		js_string(url)
	);
	// The duration modifier is part of the attribute name, so a literal per interval.
	html! {
		@if every == "3s" {
			div hidden "data-on-interval__duration.3s"=(action) {}
		} @else {
			div hidden "data-on-interval__duration.30s"=(action) {}
		}
	}
}

struct Loaded {
	servers: Vec<Server>,
	points: Vec<Vec<ServerPoint>>,
	health: HashMap<ServerId, Availability>,
	lent: Vec<Lent>,
	draining: Vec<ServerId>,
	tenants: Vec<Tenant>,
}

async fn load(s: &AppState, ctx: &TeamCtx) -> Result<Loaded, Response> {
	let servers = service::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let mut points = Vec::with_capacity(servers.len());
	for server in &servers {
		points.push(recent(s, ctx, server).await);
	}
	Ok(Loaded {
		points,
		health: availability(s, ctx).await?,
		lent: lent_to(s, ctx).await?,
		draining: podkit_core::moves::draining_servers(&s.db, ctx.team.id)
			.await
			.map_err(|e| error::page(ctx, &ServerError::from(e)))?,
		tenants: infrastructure_service::tenants(&s.db, ctx.user.id, ctx.team.id)
			.await
			.map_err(|e| error::page(ctx, &e))?,
		servers,
	})
}

async fn lent_to(s: &AppState, ctx: &TeamCtx) -> Result<Vec<Lent>, Response> {
	grants::lent_to(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(ctx, &e))
}

async fn availability(
	s: &AppState,
	ctx: &TeamCtx,
) -> Result<HashMap<ServerId, Availability>, Response> {
	health::for_team(&s.db, ctx.team.id)
		.await
		.map_err(|e| error::page(ctx, &ServerError::from(e)))
}

fn step_label(n: u8, text: &str) -> Markup {
	html! {
		li class="flex items-center gap-2 text-muted-foreground" "data-class"=(format!("{{'text-foreground': $_step == {n}, 'font-medium': $_step == {n}}}"))
			"data-attr:aria-current"=(format!("$_step == {n} ? 'step' : null")) {
			span class="inline-flex h-5 w-5 items-center justify-center rounded-full border border-border text-xs" { (n) }
			(text)
		}
	}
}

/// The three steps of the dialog: connection, SSH key, bootstrap (the live log).
fn add_dialog(ctx: &TeamCtx, keys: &[KeyView], can_create_key: bool) -> Markup {
	let post = format!("@post('{}')", list_url(ctx.team.id));
	// Enter and the buttons all submit the form; `novalidate` lets each step check only its
	// own fields before moving on. (`fieldset.reportValidity()` is always true: a fieldset is
	// barred from constraint validation, so ask its controls, stopping at the first invalid
	// one, which is the one that shows the browser's message.)
	let valid = |id: &str| {
		format!("[...document.getElementById('{id}').elements].every(e => e.reportValidity())")
	};
	let submit = format!(
		"evt.preventDefault(); $_step == 1 ? ({} && ($_step = 2)) : $_step == 2 && {} && {post}",
		valid("add-step-1"),
		valid("add-step-2")
	);
	let body = html! {
		form id=(FORM_ID) novalidate class="flex flex-col gap-4" method="post" "data-on:submit"=(submit) "data-indicator:_busy" {
			ol class="flex flex-wrap gap-x-4 gap-y-1 text-xs" aria-label="Steps" {
				(step_label(1, "Connection"))
				(step_label(2, "SSH key"))
				(step_label(3, "Bootstrap"))
			}
			fieldset id="add-step-1" class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" "data-show"="$_step == 1" {
				legend class="ui-visually-hidden" { "Connection" }
				(Input::new(Label("Name"), "name")
					.id("server-name")
					.required()
					.placeholder("build-box")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:name"))
				div class="grid gap-4 sm:grid-cols-3" {
					div class="sm:col-span-2" {
						(Input::new(Label("Hostname or IP"), "hostname")
							.id("server-hostname")
							.required()
							.placeholder("203.0.113.10")
							.autocomplete("off")
							.flag("data-bind:hostname"))
					}
					(Input::new(Label("SSH port"), "ssh_port")
						.id("server-ssh-port")
						.kind(InputKind::Number)
						.required()
						.attr("min", 1)
						.attr("max", 65535)
						.flag("data-bind:ssh_port"))
				}
				(Input::new(Label("SSH user"), "ssh_user")
					.id("server-ssh-user")
					.required()
					.placeholder("root")
					.autocomplete("off")
					.flag("data-bind:ssh_user"))
			}
			fieldset id="add-step-2" class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" "data-show"="$_step == 2" style="display: none" {
				legend class="ui-visually-hidden" { "SSH key" }
				(key_picker(ctx.team.id, keys, can_create_key, None))
				(Input::new(Label("Podman socket path"), "podman_socket_path")
					.id("server-podman-socket")
					.required()
					.autocomplete("off")
					.help(html! {
						"Where podman listens on that host. " code { "%t" }
						" is systemd's runtime directory: " code { "/run" }
						" for root, " code { "/run/user/<uid>" }
						" for a normal user. The default works for both."
					})
					.flag("data-bind:podman_socket_path"))
			}
			div id="add-server-result" class="flex flex-col gap-3" "data-show"="$_step == 3" style="display: none" {}
			(form_error())
		}
	};
	let footer = html! {
		div class="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end" "data-show"="$_step == 1" {
			(Button::new("Cancel").closes(DIALOG))
			(Button::new("Next").variant(Variant::Primary).submit().attr("form", FORM_ID))
		}
		div class="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end" "data-show"="$_step == 2" style="display: none" {
			(Button::new("Back").attr("data-on:click", "$_step = 1"))
			(Button::new("Add server and bootstrap")
				.variant(Variant::Primary)
				.submit()
				.attr("form", FORM_ID)
				.attr("data-attr:disabled", "$_busy"))
		}
		div class="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end" "data-show"="$_step == 3" style="display: none" {
			(Button::new("Close").closes(DIALOG))
		}
	};
	dialog(
		DIALOG_ID,
		"Add a server",
		Some(
			"podkit connects over SSH, installs its agent and starts it. The server stays pending until that finishes.",
		),
		&body,
		&footer,
	)
}

#[derive(Deserialize)]
struct PageQuery {
	/// The Infrastructure overview's "Add server" lands here with the dialog open.
	#[serde(default)]
	add: bool,
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(query): Query<PageQuery>,
) -> Result<Markup, Response> {
	let loaded = load(&s, &ctx).await?;
	let can_create = ctx.perms.can(Action::Create, Resource::Server);
	// Without `read ssh_key` the picker is empty and only an import is possible.
	let keys = if can_create && ctx.perms.can(Action::Read, Resource::SshKey) {
		key_service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.map_err(|e| error::page(&ctx, &e))?
	} else {
		Vec::new()
	};
	let can_create_key = ctx.perms.can(Action::Create, Resource::SshKey);
	let signals = format!(
		"{{name: '', hostname: '', ssh_port: {DEFAULT_SSH_PORT}, ssh_user: '', ssh_key_id: '', ssh_private_key: '', podman_socket_path: '{DEFAULT_PODMAN_SOCKET_PATH}', _step: 1, _busy: false, _error: ''}}"
	);
	let rows_url = format!("{}/rows", list_url(ctx.team.id));
	// Closing the dialog resets it (and forgets a half-typed key); after a finished add it
	// also refreshes the cards. `close` does not bubble, so the capture phase catches it.
	let on_close = format!(
		"($_step == 3 && @get({}, {{filterSignals: {{include: /^$/}}}})); $_step = 1; $ssh_private_key = ''; $ssh_key_id = ''; $_error = ''",
		js_string(&rows_url)
	);

	let body = html! {
		div class="ui-page-body" data-signals=(signals) "data-on:close__capture"=(on_close) {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Servers" }
					p class="ui-lede" { "The podman hosts this team deploys to." }
				}
				@if can_create {
					div class="ui-page-actions" {
						(Button::new("Add a server").variant(Variant::Primary).icon(chad::PLUS).opens(DIALOG))
					}
				}
			}
			(infrastructure::tabs(ctx.team.id, Tab::Servers))
			(server_list(&ctx, &loaded))
			(rows_poll(&rows_url, "30s"))
			@if can_create {
				(add_dialog(&ctx, &keys, can_create_key))
				@if query.add {
					div hidden "data-init"={ "document.getElementById('" (DIALOG_ID) "').showModal()" } {}
				}
			}
		}
	};
	Ok(app_page(&ctx, "Servers", &super::crumbs(&ctx), &body))
}

/// The polled re-render of the grid.
async fn rows(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	match load(&s, &ctx).await {
		Ok(loaded) => sse::patch(&server_list(&ctx, &loaded)).into_response(),
		Err(response) => response,
	}
}

/// A number or a numeric string: a number input's signal is one or the other
/// depending on whether the browser has parsed it yet.
#[derive(Deserialize)]
#[serde(untagged)]
enum Port {
	Number(i64),
	Text(String),
}

impl Port {
	fn value(&self) -> Option<i32> {
		match self {
			Self::Number(n) => i32::try_from(*n).ok(),
			Self::Text(t) => t.trim().parse().ok(),
		}
	}
}

#[derive(Deserialize)]
struct CreateSignals {
	name: String,
	hostname: String,
	ssh_port: Port,
	ssh_user: String,
	#[serde(default)]
	ssh_key_id: String,
	#[serde(default)]
	ssh_private_key: String,
	podman_socket_path: String,
}

/// Step 3 of the dialog: what the server is doing, as the live bootstrap log.
fn bootstrap_step(team: TeamId, server: &Server) -> Markup {
	let url = detail_url(team, server.id);
	html! {
		div id="add-server-result" class="flex flex-col gap-3" "data-show"="$_step == 3" {
			p class="text-sm" {
				"Added " strong { (server.name) } ". podkit is connecting, pinning the host key and installing the agent."
			}
			(log_view(LOG_ID, &format!("{url}/log")))
			p class="text-sm" {
				a class="font-medium underline underline-offset-4" href=(url) { "Open the server" }
			}
		}
	}
}

/// What the key step chose: a vault key's id, `import` (the pasted key), or nothing yet.
fn key_choice(sig: &CreateSignals) -> Result<KeyChoice, &'static str> {
	match sig.ssh_key_id.trim() {
		"" | "import" if !sig.ssh_private_key.trim().is_empty() => {
			Ok(KeyChoice::Import(sig.ssh_private_key.clone()))
		}
		"import" => Err("Paste the private key to import."),
		"" | "generate" => Err("Choose an SSH key, import one, or generate one."),
		id => id
			.parse::<i64>()
			.map(|id| KeyChoice::Existing(SshKeyId(id)))
			.map_err(|_| "Choose an SSH key."),
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<CreateSignals>,
) -> Response {
	let Some(ssh_port) = sig.ssh_port.value() else {
		return sse::error("SSH port must be between 1 and 65535.").into_response();
	};
	let key = match key_choice(&sig) {
		Ok(key) => key,
		Err(message) => return sse::error(message).into_response(),
	};
	let new = NewServer {
		name: sig.name,
		hostname: sig.hostname.trim().to_owned(),
		ssh_port,
		ssh_user: sig.ssh_user.trim().to_owned(),
		key,
		podman_socket_path: sig.podman_socket_path.trim().to_owned(),
	};
	match service::create(&s, ctx.user.id, ctx.team.id, new).await {
		// The key leaves the signals as soon as the server exists.
		Ok(server) => sse::patch(&bootstrap_step(ctx.team.id, &server))
			.and(sse::signals(
				&json!({ "_step": 3, "_error": "", "ssh_private_key": "", "ssh_key_id": "" }),
			))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct MakeKeySignals {
	name: String,
}

/// "Generate a new key" in step 2: makes an Ed25519 key in the vault named after the server
/// and shows its public half to copy, with the key already chosen.
async fn make_key(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<MakeKeySignals>,
) -> Response {
	let name = sig.name.trim();
	let new = NewKey {
		name: if name.is_empty() {
			"New server".to_owned()
		} else {
			format!("Server {name}")
		},
		source: Source::Generate(Kind::Ed25519),
	};
	let made = match key_service::create(&s, ctx.user.id, ctx.team.id, new).await {
		Ok(made) => made,
		Err(e) => {
			return sse::signals(&json!({ "ssh_key_id": "" }))
				.and(sse::error(&error::message(&e)))
				.into_response();
		}
	};
	let keys = key_service::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	sse::patch(&key_picker(ctx.team.id, &keys, true, Some(&made)))
		.and(sse::signals(
			&json!({ "ssh_key_id": made.id.0.to_string(), "ssh_private_key": "", "_error": "" }),
		))
		.into_response()
}
