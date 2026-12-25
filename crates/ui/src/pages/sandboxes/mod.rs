//! Sandboxes: short-lived containers for code nobody trusts. The list with the form that
//! starts one, and a page per sandbox to run commands in it, move files and watch its time.

use std::collections::BTreeMap;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use datastar::consts::ElementPatchMode;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::components::{
	BUTTON_DANGER, INPUT, LABEL, SELECT, Size, Status as Mark, Variant, activity_card,
	button_class, card, card_content, card_section, empty_state, icon, page_head, radio_card,
	radio_cards, state_mark, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::terminal;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::audit::service::{self as audit, Filter};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{SandboxId, ServerId, TeamId};
use podkit_core::sandboxes::service::{self, Caller, Command, Inject, NewSandbox, Variable};
use podkit_core::sandboxes::templates::TEMPLATES;
use podkit_core::sandboxes::{
	DEFAULT_LIFETIME_S, RUNTIMES, Sandbox, SandboxNetwork, Status, Workspace, isolation, routes,
};
use podkit_core::servers;
use podkit_core::state::AppState;
use podkit_core::terminal::service::Subject;

#[cfg(test)]
mod tests;

/// What "Add 30 min" adds to the idle timeout.
const MORE_IDLE_S: i32 = 30 * 60;
/// What the allow list of a new sandbox starts with.
const REGISTRIES: &str =
	"pypi.org\nfiles.pythonhosted.org\nregistry.npmjs.org\nindex.crates.io\nstatic.crates.io";
/// Ten megabytes of file and the multipart around it.
const UPLOAD_LIMIT: usize = 11 << 20;

pub fn router() -> Router<AppState> {
	const ONE: &str = "/teams/{team_id}/sandboxes/{sandbox_id}";
	Router::new()
		.route("/teams/{team_id}/sandboxes", get(list_page).post(create))
		.route(ONE, get(page))
		.route(&format!("{ONE}/run"), post(run))
		.route(&format!("{ONE}/files"), post(files))
		.route(&format!("{ONE}/file"), get(download))
		.route(
			&format!("{ONE}/upload"),
			post(upload).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
		)
		.route(&format!("{ONE}/extend"), post(extend))
		.route(&format!("{ONE}/allow"), post(save_allow))
		.route(&format!("{ONE}/allow-blocked"), post(allow_blocked))
		.route(&format!("{ONE}/stop"), post(stop))
		.route(&format!("{ONE}/delete"), post(remove))
}

type OnePath = Path<(TeamId, SandboxId)>;

fn url(team: TeamId) -> String {
	format!("/teams/{team}/sandboxes")
}

fn one_url(team: TeamId, id: SandboxId) -> String {
	format!("{}/{id}", url(team))
}

fn caller(ctx: &TeamCtx) -> Caller {
	Caller {
		user: ctx.user.id,
		grant: None,
	}
}

fn can(ctx: &TeamCtx, action: Action) -> bool {
	ctx.perms.can(action, Resource::Sandbox)
}

fn mark(status: Status) -> Markup {
	match status {
		Status::Creating => state_mark(Mark::Deploying, "Starting"),
		Status::Running => state_mark(Mark::Running, "Running"),
		Status::Expired => state_mark(Mark::Stopped, "Expired"),
		Status::Killed => state_mark(Mark::Stopped, "Stopped"),
		Status::Failed => state_mark(Mark::Failed, "Failed"),
	}
}

fn network_tag(network: SandboxNetwork) -> Markup {
	match network {
		SandboxNetwork::None => html! { span class="cn-badge cn-badge-plain" { "None" } },
		SandboxNetwork::Allowlist => {
			html! { span class="cn-badge cn-badge-plain" { "Allow list" } }
		}
		SandboxNetwork::Open => {
			html! { span class="cn-badge cn-badge-warning cn-badge-plain" { "Open" } }
		}
	}
}

/// `18 min`, `2 h 5 min`, or `under a minute`.
fn left(until: OffsetDateTime, now: OffsetDateTime) -> String {
	let minutes = (until - now).whole_minutes();
	match minutes {
		..1 => "under a minute".to_owned(),
		1..60 => format!("{minutes} min"),
		_ => format!("{} h {} min", minutes / 60, minutes % 60),
	}
}

fn time_left(sandbox: &Sandbox, now: OffsetDateTime) -> Markup {
	html! {
		@if sandbox.status == Status::Running && sandbox.expires_at > now {
			(left(sandbox.expires_at, now))
		} @else {
			span class="text-muted-foreground" { "\u{2013}" }
		}
	}
}

fn started_by(sandbox: &Sandbox) -> String {
	let name = sandbox.started_by.as_deref().unwrap_or("A removed account");
	if sandbox.via_token {
		format!("{name} (API token)")
	} else {
		name.to_owned()
	}
}

fn size(memory_mb: i32) -> String {
	if memory_mb % 1024 == 0 {
		format!("{} GB", memory_mb / 1024)
	} else {
		format!("{memory_mb} MB")
	}
}

fn cores(cpu_millis: i32) -> String {
	let cores = f64::from(cpu_millis) / f64::from(1000);
	format!("{cores} vCPU")
}

fn sandbox_table(team: TeamId, sandboxes: &[Sandbox]) -> Markup {
	let now = OffsetDateTime::now_utc();
	let rows: Vec<Vec<Markup>> = sandboxes
		.iter()
		.map(|s| {
			vec![
				html! { a class="underline underline-offset-4" href=(one_url(team, s.id)) { (s.name) } },
				html! { span class="ui-mono break-all" { (s.image.split('@').next().unwrap_or_default()) } },
				html! { (started_by(s)) },
				network_tag(s.network.0),
				time_left(s, now),
				mark(s.status),
			]
		})
		.collect();
	table(
		"sandboxes",
		"Sandboxes",
		&[
			"Sandbox",
			"Image",
			"Started by",
			"Network",
			"Time left",
			"Status",
		],
		&rows,
	)
}

#[allow(clippy::too_many_lines, reason = "one form, written top to bottom")]
fn new_form(team: TeamId, servers: &[servers::Server], allowed: Option<&[String]>) -> Markup {
	let post = format!("evt.preventDefault(); @post({})", js_string(&url(team)));
	let signals = json!({
		"_error": "",
		"sb_name": "",
		"sb_template": "python",
		"sb_image": "",
		"sb_lifetime": DEFAULT_LIFETIME_S.to_string(),
		"sb_size": "0.5/512",
		"sb_server": servers.first().map(|s| s.id.to_string()).unwrap_or_default(),
		"sb_runtime": "",
		"sb_network": "none",
		"sb_tmpfs": false,
		"sb_env": "",
		"sb_allow": REGISTRIES,
		"sb_inject": "",
	});
	let classes: Vec<&str> = RUNTIMES
		.into_iter()
		.filter(|c| allowed.is_none_or(|a| a.iter().any(|x| x == c)))
		.collect();
	html! {
		form id="new-sandbox" class="flex flex-col gap-4" data-signals=(signals.to_string()) "data-on:submit"=(post) {
			div class="ui-later-row" {
				label class=(LABEL) {
					"Image"
					select class=(SELECT) "data-bind"="sb_template" {
						button type="button" { selectedcontent {} }
						@for template in &TEMPLATES {
							option value=(template.name) { (template.name) }
						}
						option value="" { "Another image" }
					}
				}
				label class=(LABEL) {
					"Lifetime"
					select class=(SELECT) "data-bind"="sb_lifetime" {
						button type="button" { selectedcontent {} }
						option value="900" { "15 minutes" }
						option value=(DEFAULT_LIFETIME_S) { "1 hour" }
						option value="14400" { "4 hours" }
						option value="86400" { "24 hours" }
					}
				}
				label class=(LABEL) {
					"Size"
					select class=(SELECT) "data-bind"="sb_size" {
						button type="button" { selectedcontent {} }
						option value="0.5/512" { "0.5 vCPU \u{b7} 512 MB" }
						option value="1/1024" { "1 vCPU \u{b7} 1 GB" }
						option value="2/4096" { "2 vCPU \u{b7} 4 GB" }
					}
				}
			}
			label class=(LABEL) data-show="$sb_template === ''" style="display: none" {
				"Image reference"
				input class={ (INPUT) " font-mono" } type="text" maxlength="255" placeholder="docker.io/library/ruby:3.4-slim" autocomplete="off" "data-bind"="sb_image";
				span class="cn-help" { "Any image with " code { "sh" } " and " code { "sleep" } "." }
			}
			(radio_cards("Network", &html! {
				(radio_card("network", "none", "No network", Some("Can't reach anything."), true, Some("sb_network")))
				(radio_card("network", "allowlist", "Listed hosts only", Some("Through a proxy, to the names below."), false, Some("sb_network")))
				(radio_card("network", "open", "Open", Some("The public internet. Never private addresses or this server."), false, Some("sb_network")))
			}))
			div class="flex flex-col gap-4" data-show="$sb_network === 'allowlist'" style="display: none" {
				label class=(LABEL) {
					"Allowed hosts"
					textarea class={ (INPUT) " font-mono" } rows="5" spellcheck="false" "data-bind"="sb_allow" {}
					span class="cn-help" { "One per line: " code { "api.example.com" } ", " code { "*.example.com" } " for the names below it, and " code { ":port" } " for another than 443 and 80." }
				}
				label class=(LABEL) {
					"Secrets the sandbox uses without reading"
					textarea class={ (INPUT) " font-mono" } rows="2" spellcheck="false" placeholder="TOKEN api.github.com Authorization" "data-bind"="sb_inject" {}
					span class="cn-help" { "One per line: a variable from below, the host, and the header (Authorization when left out). The variable holds a placeholder; the value is added to requests to that host." }
				}
			}
			div class="ui-later-row" {
				label class=(LABEL) {
					"Server"
					select class=(SELECT) "data-bind"="sb_server" {
						button type="button" { selectedcontent {} }
						@for server in servers {
							option value=(server.id) { (server.name) }
						}
					}
				}
				label class=(LABEL) {
					"Runtime class"
					select class=(SELECT) "data-bind"="sb_runtime" {
						button type="button" { selectedcontent {} }
						option value="" { "The server's default" }
						@for class in &classes {
							option value=(class) { (class) }
						}
					}
				}
				label class=(LABEL) {
					"Name"
					input class=(INPUT) type="text" maxlength="60" placeholder="sb-7k2q" autocomplete="off" "data-bind"="sb_name";
				}
			}
			p class="cn-help" data-show="$sb_runtime !== 'runsc'" { (isolation("crun")) }
			p class="cn-help" data-show="$sb_runtime === 'runsc'" style="display: none" { (isolation("runsc")) }
			label class="flex items-center gap-2 text-sm" {
				input type="checkbox" "data-bind"="sb_tmpfs";
				"A 256 MB in-memory workspace at /workspace"
			}
			label class=(LABEL) {
				"Variables"
				textarea class={ (INPUT) " font-mono" } rows="2" spellcheck="false" placeholder="KEY=value" "data-bind"="sb_env" {}
				span class="cn-help" { "One per line. Whatever runs in the sandbox can read them." }
			}
			(form_error())
			div class="flex justify-end gap-2" {
				button type="submit" class=(button_class(Variant::Default, Size::Md))
					"data-indicator:_busy" "data-attr:disabled"="$_busy" { (icon("play")) "Start sandbox" }
			}
			p class="cn-help" data-show="$_busy" style="display: none" role="status" { "Starting. Pulling an image can take a few minutes." }
		}
	}
}

async fn list_page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e);
	let sandboxes = service::list(&s, &caller(&ctx), ctx.team.id)
		.await
		.map_err(fail)?;
	let form = if can(&ctx, Action::Create) {
		let servers = servers::list_placeable(&s.db, ctx.team.id)
			.await
			.map_err(|e| fail(e.into()))?;
		let allowed = podkit_core::sandboxes::allowed_runtimes(&s.db, ctx.team.id)
			.await
			.map_err(|e| fail(e.into()))?;
		Some(new_form(ctx.team.id, &servers, allowed.as_deref()))
	} else {
		None
	};
	let body = html! {
		div class="ui-wide ui-later-page" {
			(page_head(
				"Sandboxes",
				Some("Short-lived containers for code you don't trust: something an AI wrote, a script from an issue. No network by default, gone when time runs out."),
				None,
			))
			(card(&html! {
				(card_section("Sandboxes", None, None))
				(card_content(&html! {
					@if sandboxes.is_empty() {
						(empty_state("terminal", "No sandboxes", Some("Start one here, or let an MCP client make one with sandbox_create."), None))
					} @else {
						(sandbox_table(ctx.team.id, &sandboxes))
					}
				}))
			}))
			@if let Some(form) = &form {
				(card(&html! {
					(card_section("New sandbox", None, None))
					(card_content(form))
				}))
			}
		}
	};
	Ok(app_page(&ctx, "Sandboxes", &[("Sandboxes", None)], &body))
}

fn lines(sent: &Value, key: &str) -> Vec<String> {
	sent[key]
		.as_str()
		.unwrap_or_default()
		.lines()
		.map(str::trim)
		.filter(|l| !l.is_empty())
		.map(str::to_owned)
		.collect()
}

/// Puts each `variable host [header]` line on the variable it names.
fn inject_into(env: &mut [Variable], rows: &[String]) -> Result<(), ServerError> {
	for row in rows {
		let mut words = row.split_whitespace();
		let (Some(key), Some(host)) = (words.next(), words.next()) else {
			return Err(ServerError::Validation(
				"Write each as: variable host header.".to_owned(),
			));
		};
		let variable = env.iter_mut().find(|v| v.key == key).ok_or_else(|| {
			ServerError::Validation(format!("{key} is not one of the variables below."))
		})?;
		variable.inject = Some(Inject {
			host: host.to_owned(),
			header: words.next().map(str::to_owned),
		});
	}
	Ok(())
}

fn field(sent: &Value, key: &str) -> String {
	sent[key].as_str().unwrap_or_default().trim().to_owned()
}

/// The request the form's signals stand for.
fn new_of(sent: &Value) -> Result<NewSandbox, ServerError> {
	let pick = |what: &str| ServerError::Validation(format!("Pick {what}."));
	let some = |key: &str| Some(field(sent, key)).filter(|v| !v.is_empty());
	let template = some("sb_template");
	let size = field(sent, "sb_size");
	let (cpu, memory) = size.split_once('/').ok_or_else(|| pick("a size"))?;
	let env = sent["sb_env"]
		.as_str()
		.unwrap_or_default()
		.lines()
		.filter(|line| !line.trim().is_empty())
		.map(|line| {
			let (key, value) = line.split_once('=').ok_or_else(|| {
				ServerError::Validation("Write each variable as KEY=value.".to_owned())
			})?;
			Ok(Variable {
				key: key.trim().to_owned(),
				value: value.to_owned(),
				inject: None,
			})
		})
		.collect::<Result<Vec<_>, ServerError>>()?;
	let network =
		SandboxNetwork::parse(&field(sent, "sb_network")).ok_or_else(|| pick("a network"))?;
	let mut env = env;
	// The fields are hidden, and keep their text, for another network.
	let allow = if network == SandboxNetwork::Allowlist {
		inject_into(&mut env, &lines(sent, "sb_inject"))?;
		lines(sent, "sb_allow")
	} else {
		Vec::new()
	};
	Ok(NewSandbox {
		name: some("sb_name"),
		server_id: some("sb_server")
			.map(|id| id.parse().map(ServerId).map_err(|_| pick("a server")))
			.transpose()?,
		image: template.is_none().then(|| field(sent, "sb_image")),
		template,
		runtime: some("sb_runtime"),
		network,
		allow,
		cpu: Some(cpu.parse().map_err(|_| pick("a size"))?),
		memory_mb: Some(memory.parse().map_err(|_| pick("a size"))?),
		lifetime_s: Some(
			field(sent, "sb_lifetime")
				.parse()
				.map_err(|_| pick("a lifetime"))?,
		),
		workspace: if sent["sb_tmpfs"] == true {
			Workspace::Tmpfs {
				size_mb: 256,
				path: "/workspace".to_owned(),
			}
		} else {
			Workspace::None
		},
		env,
		..NewSandbox::default()
	})
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let made = async {
		let new = new_of(&sent)?;
		service::create(&s, &caller(&ctx), ctx.team.id, new).await
	}
	.await;
	match made {
		Ok(sandbox) => sse::redirect(&one_url(ctx.team.id, sandbox.id)).into_response(),
		Err(e) => error::action(&e),
	}
}

fn head_actions(ctx: &TeamCtx, sandbox: &Sandbox) -> Markup {
	let base = one_url(ctx.team.id, sandbox.id);
	let post = |what: &str| format!("@post({})", js_string(&format!("{base}/{what}")));
	let live = sandbox.status.live();
	html! {
		@if live && can(ctx, Action::Update) {
			button type="button" class=(button_class(Variant::Outline, Size::Md)) "data-on:click"=(post("extend"))
				title="Lets it sit idle 30 minutes longer. It still ends with its lifetime." { (icon("clock")) "Add 30 min idle" }
		}
		@if can(ctx, Action::Delete) {
			@if live {
				button type="button" class=(BUTTON_DANGER)
					"data-on:click"=(format!("if (confirm('Stop it? Its files are lost.')) {}", post("stop"))) { (icon("square")) "Stop now" }
			} @else {
				button type="button" class=(BUTTON_DANGER)
					"data-on:click"=(format!("if (confirm('Delete the record?')) {}", post("delete"))) { (icon("trash-2")) "Delete" }
			}
		}
	}
}

fn run_card(base: &str) -> Markup {
	let submit = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/run"))
	);
	card(&html! {
		(card_section("Run a command", Some("Runs with sh -c as the sandbox's user. A command ends after 60 seconds."), None))
		(card_content(&html! {
			pre id="sb-output" class="ui-later-term whitespace-pre-wrap break-all" tabindex="0" role="log" aria-label="Output" {}
			form class="ui-later-inline" "data-on:submit"=(submit) {
				input class={ (INPUT) " font-mono" } type="text" required aria-label="Command" placeholder="python -c 'print(1)'" autocomplete="off" spellcheck="false" "data-bind"="sb_cmd";
				button type="submit" class=(button_class(Variant::Default, Size::Md))
					"data-indicator:_running" "data-attr:disabled"="$_running" { (icon("play")) "Run" }
			}
			(form_error())
		}))
	})
}

fn files_card(base: &str, directory: &str) -> Markup {
	let list = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/files"))
	);
	card(&html! {
		(card_section("Files", None, None))
		(card_content(&html! {
			form class="ui-later-inline" "data-on:submit"=(list) {
				input class={ (INPUT) " font-mono" } type="text" required aria-label="Folder" autocomplete="off" spellcheck="false" "data-bind"="sb_dir";
				button type="submit" class=(button_class(Variant::Outline, Size::Md)) { "List" }
			}
			div id="sb-files" {}
			form class="ui-later-inline ui-later-inline-wrap" method="post" action={ (base) "/upload" } enctype="multipart/form-data" {
				label class=(LABEL) {
					"Upload into"
					input class={ (INPUT) " font-mono" } type="text" name="directory" required value=(directory);
				}
				label class=(LABEL) {
					"Files, at most 10 MB together"
					input class=(INPUT) type="file" name="files" multiple required;
				}
				button type="submit" class=(button_class(Variant::Outline, Size::Md)) { (icon("upload")) "Upload files" }
			}
		}))
	})
}

async fn activity(s: &AppState, ctx: &TeamCtx, id: SandboxId) -> Option<Markup> {
	if !ctx.perms.can(Action::Read, Resource::Audit) {
		return None;
	}
	let filter = Filter {
		target_kind: Some("sandbox".to_owned()),
		target_id: Some(id.0),
		..Filter::default()
	};
	let events = audit::list(&s.db, ctx.user.id, ctx.team.id, &filter, 50)
		.await
		.ok()?;
	let all = format!("/teams/{}/settings/audit?target=sandbox", ctx.team.id);
	Some(activity_card(ctx.team.id, &events, &all))
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
) -> Result<Markup, Response> {
	let sandbox = service::get(&s, &caller(&ctx), ctx.team.id, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = one_url(ctx.team.id, id);
	let now = OffsetDateTime::now_utc();
	let running = sandbox.status == Status::Running && sandbox.expires_at > now;
	let directory = match &sandbox.workspace.0 {
		Workspace::None => "/tmp",
		Workspace::Tmpfs { path, .. }
		| Workspace::Volume { path, .. }
		| Workspace::Source { path, .. } => path,
	};
	let lede = format!(
		"{} \u{b7} {}, {} \u{b7} {} \u{b7} {} \u{b7} on {} \u{b7} started by {}",
		sandbox.image.split('@').next().unwrap_or_default(),
		cores(sandbox.cpu_millis),
		size(sandbox.memory_mb),
		match sandbox.network.0 {
			SandboxNetwork::None => "no network",
			SandboxNetwork::Allowlist => "listed hosts only",
			SandboxNetwork::Open => "open network",
		},
		sandbox.runtime,
		sandbox.server.as_deref().unwrap_or("a removed server"),
		started_by(&sandbox),
	);
	let actions = head_actions(&ctx, &sandbox);
	let shell = if running && terminal::allowed(&ctx) && can(&ctx, Action::Create) {
		let panel = terminal::panel(
			&s,
			&ctx,
			None,
			&Subject::Sandbox(id),
			"sandbox",
			&sandbox.name,
			true,
		)
		.await;
		Some(panel)
	} else {
		None
	};
	let history = activity(&s, &ctx, id).await;
	let network = if sandbox.network.0 == SandboxNetwork::Allowlist {
		let seen = service::network(&s, &caller(&ctx), ctx.team.id, id)
			.await
			.map_err(|e| error::page(&ctx, &e))?;
		Some(network_card(
			&base,
			&seen,
			running && can(&ctx, Action::Update),
		))
	} else {
		None
	};
	let signals = json!({
		"_error": "", "sb_cmd": "", "sb_dir": directory,
		"sb_allow": sandbox.allow.join("\n"), "sb_host": "",
	});
	let body = html! {
		div class="ui-wide ui-later-page" data-signals=(signals.to_string()) {
			(page_head(&sandbox.name, Some(&lede), Some(&actions)))
			p class="flex flex-wrap items-center gap-3" {
				(mark(sandbox.status))
				@if running {
					span class="cn-badge cn-badge-warning cn-badge-plain" { (left(sandbox.expires_at, now)) " left" }
				}
			}
			@if let Some(message) = &sandbox.status_message {
				p role="status" { (message) }
			}
			p class="cn-help" { (isolation(&sandbox.runtime)) }
			@if running && can(&ctx, Action::Create) {
				div class="ui-grid-main" {
					(run_card(&base))
					(files_card(&base, directory))
				}
			}
			@if let Some(network) = &network { (network) }
			@if let Some(shell) = &shell {
				(card(&html! {
					(card_section("Terminal", None, None))
					(card_content(shell))
				}))
			}
			@if let Some(history) = &history { (history) }
		}
	};
	let crumbs = [
		("Sandboxes", Some(url(ctx.team.id))),
		(sandbox.name.as_str(), None),
	];
	Ok(app_page(&ctx, &sandbox.name, &crumbs, &body))
}

/// The allow list, the credentials and what the proxy refused. Host names among the refused are
/// whatever the sandbox asked for.
fn network_card(base: &str, seen: &service::Network, edit: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/allow"))
	);
	let rows: Vec<Vec<Markup>> = seen
		.recent
		.iter()
		.rev()
		.map(|b| {
			let entry = match b.port {
				443 | 80 => b.host.clone(),
				port => format!("{}:{port}", b.host),
			};
			// Only what the list could hold is offered.
			let addable = outbound::allow::Rule::parse(&entry)
				.is_ok_and(|r| !r.below && !seen.allow.contains(&r.to_string()));
			let click = format!(
				"$sb_host = {}; @post({})",
				js_string(&entry),
				js_string(&format!("{base}/allow-blocked"))
			);
			vec![
				html! { span class="ui-mono break-all" { (b.host) } },
				html! { (b.port) },
				html! { (b.reason) },
				html! {
					@if edit && addable {
						button type="button" class=(button_class(Variant::Outline, Size::Sm))
							aria-label={ "Allow " (entry) } "data-on:click"=(click) { "Allow" }
					}
				},
			]
		})
		.collect();
	card(&html! {
		(card_section("Network", Some("Reaches the hosts below through its proxy, and nothing else."), None))
		(card_content(&html! {
			@if edit {
				form class="flex flex-col gap-2" "data-on:submit"=(save) {
					label class=(LABEL) {
						"Allowed hosts"
						textarea class={ (INPUT) " font-mono" } rows="5" spellcheck="false" "data-bind"="sb_allow" {}
					}
					div class="flex justify-end" {
						button type="submit" class=(button_class(Variant::Outline, Size::Md)) { "Save list" }
					}
				}
			} @else {
				ul class="ui-mono break-all" {
					@for host in &seen.allow { li { (host) } }
				}
				@if seen.allow.is_empty() { p class="text-muted-foreground" { "No hosts." } }
			}
			@for i in &seen.injections {
				p class="cn-help break-all" { code { (i.variable) } " is added as " code { (i.header) } " to requests to " code { (i.host) } "." }
			}
			@if seen.blocked > 0 {
				p { (seen.blocked) " refused since the proxy started. The latest:" }
				(table("sandbox-blocked", "Refused connections", &["Host", "Port", "Why", "Allow"], &rows))
			} @else {
				p class="cn-help" { "Nothing was refused." }
			}
			(form_error())
		}))
	})
}

async fn change_allow(
	s: &AppState,
	ctx: &TeamCtx,
	id: SandboxId,
	change: service::AllowChange<'_>,
) -> Response {
	match service::set_allow(s, &caller(ctx), ctx.team.id, id, change).await {
		Ok(_) => sse::reload().into_response(),
		Err(e) => error::action(&e),
	}
}

async fn save_allow(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let entries = lines(&sent, "sb_allow");
	change_allow(&s, &ctx, id, service::AllowChange::Set(&entries)).await
}

async fn allow_blocked(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let entry = field(&sent, "sb_host");
	change_allow(&s, &ctx, id, service::AllowChange::Add(&entry)).await
}

async fn run(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let cmd = sent["sb_cmd"].as_str().unwrap_or_default().to_owned();
	let command = Command {
		cmd: cmd.clone(),
		cwd: None,
		env: BTreeMap::new(),
		timeout: None,
	};
	match service::exec(&s, &caller(&ctx), ctx.team.id, id, command).await {
		Ok(result) => {
			let output = html! {
				span class="block" { "$ " (cmd) }
				@if !result.stdout.is_empty() { span class="block" { (result.stdout) } }
				@if !result.stderr.is_empty() { span class="block text-destructive" { (result.stderr) } }
				span class="block text-muted-foreground" {
					"exit " (result.exit_code)
					@if result.timed_out { ", timed out" }
					@if result.truncated { ", output cut at 1 MB" }
				}
			};
			sse::patch_into("#sb-output", ElementPatchMode::Append, &output)
				.and(sse::signals(&json!({ "_error": "", "sb_cmd": "" })))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn files(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let directory = field(&sent, "sb_dir");
	match service::list_files(&s, &caller(&ctx), ctx.team.id, id, &directory).await {
		Ok(listed) => {
			let base = one_url(ctx.team.id, id);
			let rows: Vec<Vec<Markup>> = listed
				.entries
				.iter()
				.map(|f| {
					let path = format!("{}/{}", directory.trim_end_matches('/'), f.name);
					let query: String =
						url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
					vec![
						html! { span class="ui-mono break-all" { (f.name) @if f.kind == "dir" { "/" } } },
						html! { (f.size) " B" },
						html! {
							@if f.kind == "file" {
								a class="underline underline-offset-4" href={ (base) "/file?path=" (query) } download { "Download" }
							}
						},
					]
				})
				.collect();
			let shown = html! {
				div id="sb-files" {
					@if rows.is_empty() {
						p class="text-muted-foreground" { "No files." }
					} @else {
						(table("sandbox-files", "Files", &["File", "Size", "Download"], &rows))
					}
					@if listed.truncated { p class="cn-help" { "Only the first 1000 entries are listed." } }
				}
			};
			sse::patch(&shown)
				.and(sse::signals(&json!({ "_error": "" })))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct At {
	path: String,
}

async fn download(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
	Query(at): Query<At>,
) -> Result<Response, Response> {
	let content = service::read_file(&s, &caller(&ctx), ctx.team.id, id, &at.path)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	Ok(routes::download(&at.path, content))
}

async fn upload(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): OnePath,
	mut form: Multipart,
) -> Result<Redirect, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e);
	let bad = || ServerError::Validation("The upload could not be read.".to_owned());
	let mut directory = String::new();
	let mut sent: Vec<(String, Bytes)> = Vec::new();
	while let Some(part) = form.next_field().await.map_err(|_| fail(bad()))? {
		match part.name() {
			Some("directory") => directory = part.text().await.map_err(|_| fail(bad()))?,
			Some("files") => {
				// The last part only, so a name cannot leave the folder.
				let name = part
					.file_name()
					.and_then(|n| n.rsplit(['/', '\\']).next())
					.filter(|n| !matches!(*n, "" | "." | ".."))
					.ok_or_else(|| fail(bad()))?
					.to_owned();
				let content = part.bytes().await.map_err(|_| fail(bad()))?;
				sent.push((name, content));
			}
			_ => {}
		}
	}
	for (name, content) in sent {
		let path = format!("{}/{name}", directory.trim_end_matches('/'));
		service::write_file(&s, &caller(&ctx), ctx.team.id, id, &path, content)
			.await
			.map_err(fail)?;
	}
	Ok(Redirect::to(&one_url(ctx.team.id, id)))
}

async fn extend(State(s): State<AppState>, ctx: TeamCtx, Path((_, id)): OnePath) -> Response {
	let caller = caller(&ctx);
	let done = async {
		let sandbox = service::get(&s, &caller, ctx.team.id, id).await?;
		let idle = sandbox
			.idle_s
			.saturating_add(MORE_IDLE_S)
			.min(podkit_core::sandboxes::MAX_LIFETIME_S);
		service::extend(&s, &caller, ctx.team.id, id, idle).await
	}
	.await;
	match done {
		Ok(_) => sse::toast("Idle timeout extended").into_response(),
		Err(e) => error::action(&e),
	}
}

async fn stop(State(s): State<AppState>, ctx: TeamCtx, Path((_, id)): OnePath) -> Response {
	match service::kill(&s, &caller(&ctx), ctx.team.id, id).await {
		Ok(_) => sse::reload().into_response(),
		Err(e) => error::action(&e),
	}
}

async fn remove(State(s): State<AppState>, ctx: TeamCtx, Path((_, id)): OnePath) -> Response {
	match service::delete(&s, &caller(&ctx), ctx.team.id, id).await {
		Ok(()) => sse::redirect(&url(ctx.team.id)).into_response(),
		Err(e) => error::action(&e),
	}
}
