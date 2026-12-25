//! The head of a database's page: logo, name, engine and version, status, and the actions
//! Start, Stop and Restart with a menu that holds Delete (a dialog that asks for the name,
//! with an optional data purge), with a line of address, server, size and live CPU and memory.
//!
//! Every action comes back as an SSE stream. A refusal ("a job is running", a missing
//! permission) lands in the `_action_error` signal, which the header shows, so no tab needs
//! its own line. While a job or a status change is in flight the header polls itself.

use crate::fmt;
use crate::pages::project_url;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::choice::Checkbox;
use chadcn_components::field::Input;
use chadcn_components::menu::{Item, Menu};
use maud::{Markup, Render, html};

use super::{Tab, action_error, busy, database_url, engine_label, engine_value, load};
use crate::components::{
	BannerKind, LogoSize, Status as Shape, dialog, glyph, icon, logo, notice, signal_error,
};
use crate::extract::TeamCtx;
use crate::pages::apps::chrome;
use crate::pages::security;
use crate::sse::js_string;
use crate::status::{Status, poll};
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::databases::service::{self, Consumer, DatabaseDetail};
use podkit_core::databases::{Database, DatabaseStatus};
use podkit_core::deployments::service as deployments;
use podkit_core::error::ServerError;
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::metrics::service as metrics;
use podkit_core::metrics::{Range, ResourcePoint};
use podkit_core::scanning::Subject;
use podkit_core::state::AppState;

const DB: &str = "/teams/{team_id}/projects/{project_id}/databases/{database_id}";

const DELETE: Id<'static> = Id::new("delete-dialog");

pub fn router() -> Router<AppState> {
	let at = |path: &str| format!("{DB}{path}");
	Router::new()
		.route(&at("/header"), get(fragment))
		.route(&at("/start"), post(start))
		.route(&at("/stop"), post(stop))
		.route(&at("/restart"), post(restart))
		.route(&at("/delete"), post(remove))
		.route(&at("/redeploy"), post(redeploy))
}

fn fail(e: &ServerError) -> Response {
	action_error(&error::message(e)).into_response()
}

/// The shape of a database's state; one being removed reads as at rest.
const fn shape(status: DatabaseStatus) -> Shape {
	match status {
		DatabaseStatus::Pending | DatabaseStatus::Upgrading => Shape::Pending,
		DatabaseStatus::Running => Shape::Running,
		DatabaseStatus::Stopped | DatabaseStatus::Deleting => Shape::Stopped,
		DatabaseStatus::Failed => Shape::Failed,
	}
}

/// What the header offers. A running database can be restarted, and stopped from the menu; one that is
/// stopped or failed can be started, and only that: Start is not shown while it runs, and
/// Stop is not shown while it does not. While a job or a status change is in flight nothing
/// can be pressed, so the row keeps one disabled Restart in place. A stale page still gets
/// the server's refusal in the error line. Restart and Open console fold into the menu on a
/// narrow screen.
fn actions(ctx: &TeamCtx, d: &DatabaseDetail) -> Markup {
	let database = &d.database;
	let base = database_url(ctx.team.id, database.project_id, database.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Database);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Database);
	let busy = busy(d);
	let status = database.status;
	let console = status == DatabaseStatus::Running && Tab::Terminal.allowed(ctx);
	let can_start = !busy && matches!(status, DatabaseStatus::Stopped | DatabaseStatus::Failed);
	let can_stop = !busy && status == DatabaseStatus::Running;
	let post = |action: &str| format!("@post({})", js_string(&format!("{base}/{action}")));
	let console_url = format!("{base}/terminal");
	let menu_label = format!("Actions for {}", database.name);
	let menu = (can_update || can_delete).then(|| {
		let mut menu = Menu::new(Id::new("db-menu"), Label(&menu_label))
			.icon_only(glyph("ellipsis"))
			.class("ui-menu-trigger")
			.heading("Database");
		if console {
			menu = menu.item(
				Item::link("Open console", &console_url)
					.icon(glyph("terminal"))
					.class("ui-app-collapsed"),
			);
		}
		if can_update && can_stop {
			menu = menu
				.item(
					Item::button("Restart")
						.icon(glyph("refresh-cw"))
						.class("ui-app-collapsed")
						.attr("data-on:click", post("restart")),
				)
				.item(
					Item::button("Stop")
						.icon(glyph("square"))
						.danger()
						.attr("data-on:click", post("stop"))
						.attr("data-attr:disabled", "$_acting"),
				);
		}
		if can_delete {
			menu = menu.separator().item(
				Item::button("Delete")
					.icon(glyph("trash-2"))
					.danger()
					.opens(DELETE)
					.attr(
						"data-on:click",
						"$confirm = ''; $purge = false; $_delete_error = ''; el.commandForElement || document.getElementById('delete-dialog').showModal()",
					),
			);
		}
		menu
	});
	let restart = Button::new("Restart")
		.icon(glyph("refresh-cw"))
		.class("ui-app-secondary");
	html! {
		// On a phone Restart and the console live in the menu, so unless Start is showing the menu
		// is all there is and it stays beside the name.
		div class=(if can_update && can_start { "ui-app-actions" } else { "ui-app-actions ui-app-compact" }) {
			@if can_update {
				@if can_start {
					(Button::new("Start")
						.variant(Variant::Primary)
						.icon(glyph("play"))
						.attr("data-on:click", post("start"))
						.attr("data-busy-label", "Starting\u{2026}")
						.flag("data-indicator:_acting")
						.attr("data-attr:disabled", "$_acting"))
				}
				@if can_stop {
					(restart
						.attr("data-on:click", post("restart"))
						.attr("data-busy-label", "Restarting\u{2026}")
						.flag("data-indicator:_acting")
						.attr("data-attr:disabled", "$_acting"))
				} @else if !can_start {
					(restart.disabled(true))
				}
			}
			@if console {
				(Button::link("Open console", &console_url).icon(glyph("terminal")).class("ui-app-secondary"))
			}
			@if let Some(menu) = menu { (menu) }
		}
	}
}

/// The newest CPU and memory reading, for the head's status line.
async fn usage(s: &AppState, ctx: &TeamCtx, database: &Database) -> Option<ResourcePoint> {
	metrics::database(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		database.project_id,
		database.id,
		Range::Hour,
	)
	.await
	.ok()
	.and_then(|points| points.last().cloned())
}

/// The data volume's newest size.
async fn size(s: &AppState, ctx: &TeamCtx, database: &Database) -> Option<i64> {
	metrics::extras(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		metrics::Target::Database(database.project_id, database.id),
		Range::Hour,
	)
	.await
	.ok()
	.and_then(|extras| extras.points.iter().rev().find_map(|p| p.db_size))
}

/// The internal `host:port`, for those who may see the connection details.
async fn address(s: &AppState, ctx: &TeamCtx, database: &Database) -> Option<String> {
	service::connection_info(
		s,
		ctx.user.id,
		ctx.team.id,
		database.project_id,
		database.id,
	)
	.await
	.ok()
	.flatten()
	.map(|info| format!("{}:{}", info.internal_host, info.port))
}

/// The head of a resource page as the design draws it: the mark, the kind above the name,
/// the status beside the name, one line of facts under it, and the actions at the end. A
/// long message (an agent that does not answer) goes under the facts, on a line of its own,
/// so it never breaks them.
pub(crate) fn resource_head(
	mark: &Markup,
	kind: &Markup,
	name: &str,
	state: &Markup,
	facts: &Markup,
	note: Option<&str>,
	actions: &Markup,
) -> Markup {
	html! {
		div class="ui-head ui-reshead" {
			span class="ui-head-logo" { (mark) }
			div class="ui-head-id" {
				p class="ui-reshead-kind" { (kind) }
				div class="ui-reshead-title" {
					h1 { (name) }
					(state)
				}
				div class="ui-head-sub" { (facts) }
				@if let Some(note) = note {
					p class="ui-reshead-note" { (icon("triangle-alert")) span { (note) } }
				}
			}
			(actions)
		}
	}
}

/// `#db-header`: what polling and the actions re-render.
pub async fn header(s: &AppState, ctx: &TeamCtx, d: &DatabaseDetail) -> Markup {
	let database = &d.database;
	let base = database_url(ctx.team.id, database.project_id, database.id);
	let busy = busy(d);
	let running = database.status == DatabaseStatus::Running;
	let point = usage(s, ctx, database).await.filter(|_| running);
	let size = size(s, ctx, database).await;
	let address = address(s, ctx, database).await;
	let security =
		security::header_badge(s, ctx, database.project_id, Subject::Database(database.id)).await;
	html! {
		div id="db-header" class="flex flex-col gap-5" {
			(poll(&format!("{base}/header"), busy))
			(resource_head(
				&logo(engine_value(database.engine), LogoSize::Lg),
				&html! { "Database \u{b7} " (engine_label(database.engine)) " " (database.version) },
				&database.name,
				&html! {
					(chrome::dot(shape(database.status), Status::label(database.status)))
					@if busy && !Status::in_flight(database.status) {
						span class="text-sm text-muted-foreground" { "A job is running" }
					}
					(security)
				},
				&html! {
					@if let Some(address) = &address {
						span class="ui-head-ref" { (address) }
					}
					span { (d.server_name) }
					@if let Some(size) = size {
						span { (fmt::decimal_size(size)) }
					}
					@if let Some(point) = &point {
						@if let Some(cpu) = point.cpu {
							span { "CPU " (format!("{cpu:.1}%")) }
						}
						span { (fmt::decimal_size(point.mem)) " memory" }
					}
				},
				database.status_message.as_deref(),
				&actions(ctx, d),
			))
			(signal_error("_action_error"))
		}
	}
}

/// `#db-redeploy`: the applications whose containers still have what a reference to this
/// database used to resolve to, with the button that redeploys them. Nothing does so on its own.
pub fn outdated(ctx: &TeamCtx, database: &Database, apps: &[Consumer]) -> Markup {
	let base = database_url(ctx.team.id, database.project_id, database.id);
	let post = format!("@post({})", js_string(&format!("{base}/redeploy")));
	let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
	let label = format!("Redeploy {}", applications(apps.len()));
	let button = ctx
		.perms
		.can(Action::Create, Resource::Deployment)
		.then(|| {
			Button::new(&label)
				.size(Size::Small)
				.attr("data-on:click", post)
				.flag("data-indicator:_redeploying")
				.attr("data-attr:disabled", "$_redeploying")
				.render()
		});
	html! {
		div id="db-redeploy" {
			@if !apps.is_empty() {
				(notice(BannerKind::Warning, &html! {
					strong { "Redeploy needed: " (names.join(", ")) }
					" still " @if apps.len() == 1 { "runs" } @else { "run" }
					" with old connection details of this database."
				}, button.as_ref()))
			}
		}
	}
}

fn applications(n: usize) -> String {
	format!("{n} application{}", if n == 1 { "" } else { "s" })
}

async fn redeploy(State(s): State<AppState>, ctx: TeamCtx, path: DbPath) -> Response {
	let Path((_, project, database)) = path;
	let result = async {
		let found = service::find(&s.db, ctx.user.id, ctx.team.id, project, database).await?;
		let apps =
			service::outdated_consumers(&s, ctx.user.id, ctx.team.id, project, database).await?;
		for app in &apps {
			deployments::deploy(&s, ctx.user.id, ctx.team.id, project, app.app).await?;
		}
		Ok::<_, ServerError>((found, apps.len()))
	}
	.await;
	match result {
		// The deploys are queued; the list is right again once they have run.
		Ok((found, n)) => sse::patch(&outdated(&ctx, &found, &[]))
			.and(sse::toast(&format!("Redeploying {}", applications(n))))
			.into_response(),
		Err(e) => fail(&e),
	}
}

/// The delete dialog, opened from the header's menu and from the Advanced page. It sits
/// outside the header so a poll never closes it. `users` are the applications that hold the
/// database's address, so the dialog can name what breaks.
pub fn dialogs(ctx: &TeamCtx, database: &Database, users: &[String]) -> Markup {
	let can_delete = ctx.perms.can(Action::Delete, Resource::Database);
	let base = database_url(ctx.team.id, database.project_id, database.id);
	let delete = format!("@post({})", js_string(&format!("{base}/delete")));
	let differs = format!("$confirm !== {}", js_string(&database.name));
	html! {
		@if can_delete {
			(dialog(
				DELETE.as_str(),
				"Delete this database?",
				Some("Deleting stops and removes the database's container."),
				&html! {
					div class="flex flex-col gap-3" {
						@if !users.is_empty() {
							p class="text-sm" {
								strong { (users.join(", ")) }
								@if users.len() == 1 { " has" } @else { " have" }
								" a variable that points at it and will not be able to connect. The next deploy of one that refers to it fails."
							}
						}
						p class="text-sm text-muted-foreground" {
							"podkit forgets its backups and restore drills, so they can no longer be restored from here. The files already in the destination stay there."
						}
						(Input::new(Label(&format!("Type {} to confirm", database.name)), "confirm")
							.id("delete-confirm")
							.autocomplete("off")
							.attr("spellcheck", "false")
							.attr("autocapitalize", "off")
							.attr("aria-label", "Database name")
							.flag("data-bind:confirm"))
						(Checkbox::new(Label("Also delete the data"), "purge").flag("data-bind:purge"))
						p class="text-sm text-destructive" "data-show"="$purge" style="display: none" {
							"The data volume is deleted too. This can't be undone."
						}
						p class="text-sm text-muted-foreground" "data-show"="!$purge" {
							"Without this, the data volume stays on the server."
						}
						(signal_error("_delete_error"))
					}
				},
				&html! {
					(Button::new("Cancel")
						.closes(DELETE)
						.flag("autofocus")
						.attr("data-on:click", "$confirm = ''; $purge = false; $_delete_error = ''"))
					(Button::new("Delete database")
						.variant(Variant::DangerSolid)
						.disabled(true)
						.attr("data-on:click", delete)
						.flag("data-indicator:_deleting")
						.attr("data-attr:disabled", format_args!("$_deleting || {differs}")))
				},
			))
		}
	}
}

// --- actions ------------------------------------------------------------------------------

type DbPath = Path<(TeamId, ProjectId, DatabaseId)>;

/// What polling fetches: the header again, which drops its own poller once nothing is in
/// flight. A lost or foreign database is a real 404, so the poll stops.
async fn fragment(State(s): State<AppState>, ctx: TeamCtx, path: DbPath) -> Response {
	let Path((_, project, database)) = path;
	match load(&s, &ctx, project, database).await {
		Ok((_, d)) => sse::patch(&header(&s, &ctx, &d).await).into_response(),
		Err(response) => response,
	}
}

/// Starts a lifecycle job and reloads the page, which then follows its log.
pub(crate) fn reloaded(ctx: &TeamCtx, database: &Database) -> Events {
	sse::redirect(&database_url(ctx.team.id, database.project_id, database.id))
}

async fn start(State(s): State<AppState>, ctx: TeamCtx, path: DbPath) -> Response {
	let Path((_, project, database)) = path;
	match service::start(&s, ctx.user.id, ctx.team.id, project, database).await {
		Ok(d) => reloaded(&ctx, &d).into_response(),
		Err(e) => fail(&e),
	}
}

async fn stop(State(s): State<AppState>, ctx: TeamCtx, path: DbPath) -> Response {
	let Path((_, project, database)) = path;
	match service::stop(&s, ctx.user.id, ctx.team.id, project, database).await {
		Ok(d) => reloaded(&ctx, &d).into_response(),
		Err(e) => fail(&e),
	}
}

async fn restart(State(s): State<AppState>, ctx: TeamCtx, path: DbPath) -> Response {
	let Path((_, project, database)) = path;
	match service::restart(&s, ctx.user.id, ctx.team.id, project, database).await {
		Ok(d) => reloaded(&ctx, &d).into_response(),
		Err(e) => fail(&e),
	}
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct DeleteSignals {
	confirm: String,
	purge: bool,
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: DbPath,
	datastar::axum::ReadSignals(sig): datastar::axum::ReadSignals<DeleteSignals>,
) -> Response {
	let Path((_, project, database)) = path;
	let result = async {
		// The name is checked after a read, so a mistyped one never reaches the delete;
		// `remove` still authorizes the delete itself.
		let found = service::find(&s.db, ctx.user.id, ctx.team.id, project, database).await?;
		if sig.confirm != found.name {
			return Ok(false);
		}
		service::remove(
			&s,
			ctx.user.id,
			ctx.team.id,
			project,
			database,
			sig.purge,
			None,
		)
		.await?;
		Ok::<_, ServerError>(true)
	}
	.await;
	match result {
		Ok(true) => sse::redirect(&project_url(ctx.team.id, project)).into_response(),
		Ok(false) => sse::signals(&serde_json::json!({
			"_delete_error": "The name doesn't match. Type it exactly to confirm.",
		}))
		.into_response(),
		Err(e) => sse::signals(&serde_json::json!({ "_delete_error": error::message(&e) }))
			.into_response(),
	}
}
