//! The **Connection strings** card of the Overview: how to reach the database from inside
//! podkit and from outside, with a copy button on every value. The password and the URLs that
//! carry it exist only in the response to **Reveal**: no page, signal or stored response has
//! them, and a page loaded after a reveal is as clean as before. The `/connection` address the
//! card had when it was a tab redirects to the Overview.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, IconButton};
use chadcn_components::card::Card;
use chadcn_components::disclosure::Disclosure;
use chadcn_components::field::Input;
use maud::{Markup, Render, html};
use serde_json::json;

use super::{Tab, copy_row, database_url, engine_label, forbid_unless_allowed};
use crate::components::{glyph, signal_error};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::databases::service::{self, ConnectionInfo};
use podkit_core::databases::{Database, EngineKind};
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::state::AppState;

const DB: &str = "/teams/{team_id}/projects/{project_id}/databases/{database_id}";

pub fn router() -> Router<AppState> {
	let at = |path: &str| format!("{DB}{path}");
	Router::new()
		.route(&at("/connection"), get(connection_page))
		.route(&at("/connection/hide"), get(hide))
		.route(&at("/reveal"), post(reveal))
}

/// The password row before **Reveal**: bullets and the eye. `#db-secret` is what the reveal
/// and the hide patch.
fn masked(base: &str) -> Markup {
	let reveal = format!("@post({})", js_string(&format!("{base}/reveal")));
	html! {
		div id="db-secret" class="cn-field" {
			div class="ui-copy" {
				(Input::new(Label("Password"), "db-password")
					.value("••••••••••••••••")
					.flag("readonly")
					.attr("tabindex", -1))
				(IconButton::new(Label("Reveal password and URLs"), glyph("eye"))
					.attr("data-on:click", reveal)
					.flag("data-indicator:_revealing")
					.attr("data-attr:disabled", "$_revealing"))
			}
			(signal_error("_reveal_error"))
		}
	}
}

/// The connection strings before **Reveal**: they carry the password, so none is written
/// into the page.
fn urls_masked() -> Markup {
	html! {
		div id="db-urls" class="ui-bare" {
			(Input::new(Label("Connection string (hidden)"), "db-url")
				.value("••••••••••••••••••••••••")
				.help("The connection strings carry the password, so they appear only after you reveal it.")
				.flag("readonly")
				.attr("tabindex", -1))
		}
	}
}

/// The Connection tab is gone: its rows are the Overview's **Connection strings** card. The
/// address still works, and still refuses somebody who may not see the card.
async fn connection_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> Result<Redirect, Response> {
	forbid_unless_allowed(&ctx, Tab::Connection)?;
	let found = service::find(&s.db, ctx.user.id, ctx.team.id, project, database)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	Ok(Redirect::to(&database_url(ctx.team.id, project, found.id)))
}

/// The Overview's **Connection strings** card: the string applications use (hidden until
/// **Reveal**), the password, what there is of the pooled string, and the parts of the
/// address under a disclosure. Nothing here holds a secret.
pub(super) fn card_of(info: Option<&ConnectionInfo>, database: &Database, base: &str) -> Markup {
	let engine = database.engine;
	let keyed = engine != EngineKind::Redis;
	let body = html! {
		div class="flex flex-col gap-5" {
			div class="cn-field" {
				p class="text-sm font-medium" { "Direct (apps, migrations, admin)" }
				(urls_masked())
				@if let Some(info) = info {
					p class="cn-help" { "Straight to " (engine_label(engine)) ", port " (info.port) "." }
				}
			}
			(masked(base))
			@if engine == EngineKind::Postgres {
				div class="cn-field" {
					p class="text-sm font-medium" { "Pooled (apps)" }
					@if let Some((_, port)) = info.and_then(|i| i.pooled.as_ref()) {
						p class="cn-help" {
							"Through PgBouncer, port " (port) ". Reference it as "
							code { "${{db." (database.name) ".pooled_url}}" } "."
						}
					} @else {
						p class="cn-help" { "Turn connection pooling on to get a second string." }
					}
				}
			}
			@if let Some(info) = info {
				(Disclosure::new(Label("Host, port and user"), html! {
					div class="cn-field" {
						(internal_rows(info, keyed))
						@if let Some((host, port)) = &info.public {
							(copy_row("Public address", &format!("{host}:{port}")))
						} @else {
							p class="cn-help" {
								"Not published. Set a public port under "
								a class="ui-link" href={ (base) "/settings" } { "Settings" }
								" to reach it from outside the server."
							}
						}
					}
				}))
			}
		}
	};
	Card::new().title("Connection strings").body(body).render()
}

fn internal_rows(info: &ConnectionInfo, keyed: bool) -> Markup {
	html! {
		(copy_row("Host", &info.internal_host))
		div class="ui-pair" {
			(copy_row("Port", &info.port.to_string()))
			@if keyed {
				(copy_row("Database", &info.database))
			}
		}
		@if keyed {
			(copy_row("User", &info.username))
		}
	}
}

/// The masked rows again, after **Hide**.
async fn hide(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> Response {
	match service::find(&s.db, ctx.user.id, ctx.team.id, project, database).await {
		Ok(found) => sse::patch(&masked(&database_url(ctx.team.id, project, found.id)))
			.and(sse::patch(&urls_masked()))
			.and(sse::signals(&json!({ "_reveal_error": "" })))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

/// The password and URLs, patched into `#db-secret` and `#db-urls`. They exist in a page only
/// after this click, and the response may not be stored.
async fn reveal(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): Path<(TeamId, ProjectId, DatabaseId)>,
) -> Response {
	let connection = match service::reveal(&s, ctx.user.id, ctx.team.id, project, database).await {
		Ok(connection) => connection,
		Err(e) => {
			return sse::signals(&json!({ "_reveal_error": error::message(&e) })).into_response();
		}
	};
	let hide = format!(
		"@get({})",
		js_string(&format!(
			"{}/connection/hide",
			database_url(ctx.team.id, project, database)
		))
	);
	let secret = html! {
		div id="db-secret" class="cn-field" {
			(copy_row("Password", &connection.password))
			div { (Button::new("Hide").icon(glyph("eye-off")).attr("data-on:click", hide)) }
		}
	};
	let urls = html! {
		div id="db-urls" class="cn-field" {
			(copy_row("Internal URL", &connection.internal_url))
			@if let Some(public) = &connection.public_url {
				(copy_row("Public URL", public))
			}
			@if let Some(pooled) = &connection.pooled_url {
				(copy_row("Pooled URL", pooled))
			}
			@if let Some(public) = &connection.pooled_public_url {
				(copy_row("Public pooled URL", public))
			}
		}
	};
	let mut response = sse::patch(&secret)
		.and(sse::patch(&urls))
		.and(sse::signals(&json!({ "_reveal_error": "" })))
		.into_response();
	response
		.headers_mut()
		.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
	response
}
