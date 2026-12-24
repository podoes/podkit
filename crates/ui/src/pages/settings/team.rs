//! Team settings: the team's name. Renaming needs `update team`; without it the page is
//! read-only and a forged request is refused by the service.

use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use time::macros::format_description;
use tower_cookies::Cookies;

use super::administration::confirm_dialog;
use super::frame::{settings_body_with, settings_crumbs};
use crate::components::{
	AvatarField, INPUT, LABEL, MarkSize, SELECT, Size, Tone, Variant, avatar_field, button_class,
	card, card_content, card_heading, card_section, dialog_open_button, icon, later_controls,
	save_bar, save_bar_in, save_bar_saved, save_bar_saved_in, soon_tag, team_mark,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::profile::answer;
use crate::sse::js_string;
use crate::{error, shell, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::avatars::{self, MAX_UPLOAD};
use podkit_core::databases::data;
use podkit_core::state::AppState;
use podkit_core::teams::service;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings", get(page).post(rename))
		.route(
			"/teams/{team_id}/settings/avatar",
			post(upload_avatar).layer(DefaultBodyLimit::max(MAX_UPLOAD + 64 * 1024)),
		)
		.route(
			"/teams/{team_id}/settings/avatar/remove",
			post(remove_avatar),
		)
		.route("/teams/{team_id}/settings/delete", post(delete_team))
		.route(
			"/teams/{team_id}/settings/database-data",
			post(save_data_view),
		)
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let created = podkit_core::teams::created_at(&s.db, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_rename = ctx.perms.can(Action::Update, Resource::Team);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Team);
	let data_view = data::settings(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let signals = format!(
		"{{name: {}, confirm: '', _error: '', _busy: false, data_write: {}, data_timeout: '{}', _data_error: ''}}",
		js_string(&ctx.team.name),
		data_view.write_mode,
		data_view.timeout_s
	);
	let url = format!("/teams/{}/settings", ctx.team.id);
	let remove = format!("{url}/avatar/remove");
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals) {
			@if can_rename {
				form class="flex flex-col gap-6" "data-on:submit"={ "evt.preventDefault(); @post(" (js_string(&url)) ")" } {
					(card(&html! {
						(card_heading("Team", None))
						(card_content(&html! {
							label class=(LABEL) {
								"Team name"
								input class=(INPUT) type="text" required maxlength="60" autocomplete="off" "data-bind:name";
								span class="ui-hint" { "Shown in the sidebar and the team switcher." }
							}
							(slug(&ctx))
							(default_server())
						}))
					}))
					(save_bar(&["name"]))
				}
			} @else {
				(card(&html! {
					(card_heading("Team", None))
					(card_content(&html! {
						div class="ui-field-group" {
							span class="ui-hint" { "Team name" }
							p class="text-sm" { (ctx.team.name) }
							p class="ui-hint" { "Only people who can update the team may rename it." }
						}
						(slug(&ctx))
					}))
				}))
			}
			(data_view_card(&url, can_rename, data_view))
			(smtp_card(&s, &ctx))
			(integrations_card(&ctx))
			(card(&html! {
				(card_heading("Team picture", Some("Shown beside the team's name in the sidebar and the team switcher.")))
				(card_content(&html! {
					@if can_rename {
						(avatar_field(&AvatarField {
							id: "team-picture",
							subject: "team",
							current: &team_mark(&ctx.team, MarkSize::Large),
							action: &format!("{url}/avatar"),
							remove_action: ctx.team.avatar.is_some().then_some(remove.as_str()),
						}))
					} @else {
						div class="ui-avatar-field" {
							div class="ui-avatar-field-pic" { (team_mark(&ctx.team, MarkSize::Large)) }
							p class="text-sm text-muted-foreground" { "Only people who can update the team may change its picture." }
						}
					}
				}))
			}))
			@if let Some(eject) = crate::pages::quadlet::team_card(&ctx) {
				(eject)
			}
			@if can_delete { (danger_zone(&ctx, &url)) }
		}
	};
	let lede = format!(
		"{} · created {}",
		ctx.team.name,
		created
			.format(format_description!(
				"[day padding:none] [month repr:long] [year]"
			))
			.unwrap_or_default()
	);
	Ok(app_page(
		&ctx,
		"Team",
		&settings_crumbs(&ctx, "Team"),
		&settings_body_with("Team settings", &lede, None, &content),
	))
}

/// Deleting the team, behind a dialog that asks for the slug.
fn danger_zone(ctx: &TeamCtx, url: &str) -> Markup {
	html! {
		div class="ui-danger-zone" {
			(card(&html! {
				(card_section("Danger zone", None, None))
				(card_content(&html! {
					div class="flex flex-wrap items-center justify-between gap-4" {
						div class="flex max-w-prose flex-col gap-1" {
							p class="text-sm font-medium" { "Delete team" }
							p class="text-sm text-muted-foreground" {
								"Removes the team's members, roles, invites, API tokens, settings and audit log. Applications, databases, models, stacks and servers must be deleted first. A suspended team can only be deleted by the instance administrator."
							}
						}
						(dialog_open_button(
							"delete-team",
							&button_class(Variant::Destructive, Size::Md),
							&html! { (icon("trash-2")) "Delete team" },
						))
					}
				}))
			}))
		}
		(confirm_dialog(
			"delete-team",
			"Delete this team?",
			"Its members, roles, invites, API tokens, settings and audit log go, and this cannot be undone.",
			&ctx.team.slug,
			&format!("{url}/delete"),
			"Delete team",
			&html! {},
		))
	}
}

fn slug(ctx: &TeamCtx) -> Markup {
	html! {
		div class="ui-field-group" {
			label class=(LABEL) for="team-slug" { "Slug" }
			input id="team-slug" class={ (INPUT) " font-mono" } type="text" readonly value=(ctx.team.slug) aria-describedby="team-slug-why";
			p id="team-slug-why" class="ui-hint" { "The short name the team was created with. It does not change." }
		}
	}
}

/// Designed, not built: every application picks its server when it is made.
fn default_server() -> Markup {
	later_controls(
		"default-server",
		&html! {
			label class=(LABEL) {
				span { "Default server for new apps " (soon_tag()) }
				select class=(SELECT) { option { "Chosen for each app" } }
			}
		},
	)
}

/// The instance's mail relay, read-only: it comes from the environment, so it is shown and
/// not edited. Its address and login are the administrator's business; everyone else sees
/// only whether mail works.
fn smtp_card(s: &AppState, ctx: &TeamCtx) -> Markup {
	let relay = s.config.smtp.as_ref();
	let field = |id: &str, label: &str, value: &str| {
		html! {
			div class="ui-field-group" {
				label class=(LABEL) for=(id) { (label) }
				input id=(id) class={ (INPUT) " font-mono" } type="text" readonly value=(value);
			}
		}
	};
	card(&html! {
		(card_heading("Email (SMTP)", Some("Sends password resets and invitations. Alert emails have their own channel under Notifications.")))
		(card_content(&html! {
			@match relay {
				Some(relay) if ctx.instance_admin => {
					div class="ui-pair" {
						(field("smtp-host", "SMTP host", &relay.host))
						(field("smtp-port", "Port", &relay.port.to_string()))
					}
					div class="ui-pair" {
						(field("smtp-user", "Username", relay.username.as_deref().unwrap_or("None")))
						(field("smtp-password", "Password", if relay.password.is_some() { "Set, never shown" } else { "None" }))
					}
					(field("smtp-from", "Send as", &relay.from))
					p class="ui-hint" { "Set with the SMTP_* variables where podkit runs; restart to change it." }
				}
				Some(_) => { p class="text-sm" { "Email is set up on this podkit. Its administrator manages it." } }
				None => {
					p class="text-sm" { "Email is not set up, so podkit cannot send password resets or invitations." }
					p class="ui-hint" { "Whoever runs podkit turns it on with SMTP_HOST, SMTP_FROM and PUBLIC_URL." }
				}
			}
			(later_controls("smtp-test", &html! {
				div { button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Send a test email " (soon_tag()) } }
			}))
		}))
	})
}

/// Whether the data view of the team's databases may edit rows, and how long a statement runs.
fn data_view_card(url: &str, can_update: bool, current: data::Settings) -> Markup {
	let heading = card_heading(
		"Database data view",
		Some("The Data tab of Postgres and MySQL databases. Reads are always read only."),
	);
	if !can_update {
		let write = if current.write_mode { "on" } else { "off" };
		return card(&html! {
			(heading)
			(card_content(&html! {
				p class="text-sm" { "Write mode is " (write) ". A statement runs for at most " (current.timeout_s) " s." }
				p class="ui-hint" { "Only people who can update the team may change this." }
			}))
		});
	}
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{url}/database-data"))
	);
	html! {
		form class="flex flex-col gap-6" "data-on:submit"=(save) {
			(card(&html! {
				(heading)
				(card_content(&html! {
					label class="ui-check" {
						input type="checkbox" data-bind="data_write" checked[current.write_mode];
						"Write mode: edit, add and delete single rows"
					}
					label class=(LABEL) {
						"Statement timeout in seconds"
						input class=(INPUT) type="number" min="1" max="60" required inputmode="numeric" data-bind="data_timeout" value=(current.timeout_s);
					}
				}))
			}))
			(save_bar_in("data", &["data_write", "data_timeout"]))
		}
	}
}

#[derive(Deserialize)]
struct DataViewSignals {
	data_write: bool,
	/// A number input gives a number or, emptied, a string.
	data_timeout: serde_json::Value,
}

async fn save_data_view(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<DataViewSignals>,
) -> Response {
	let timeout = sig
		.data_timeout
		.as_i64()
		.or_else(|| sig.data_timeout.as_str()?.trim().parse().ok())
		.and_then(|n| i32::try_from(n).ok());
	let settings = data::Settings {
		write_mode: sig.data_write,
		// Out of range is refused with the message that names the range.
		timeout_s: timeout.unwrap_or(0),
	};
	match data::set_settings(&s, ctx.user.id, ctx.team.id, settings).await {
		Ok(()) => sse::signals(&serde_json::json!({ "_data_error": "" }))
			.and(sse::toast("Data view settings saved"))
			.and(save_bar_saved_in("data"))
			.into_response(),
		Err(e) => {
			sse::signals(&serde_json::json!({ "_data_error": error::message(&e) })).into_response()
		}
	}
}

/// The integrations whose keys live on pages of their own.
fn integrations_card(ctx: &TeamCtx) -> Markup {
	let base = format!("/teams/{}", ctx.team.id);
	let row = |title: &str, text: &str, href: String| {
		html! {
			li class="ui-sec-item" {
				div class="ui-sec-main" { b { (title) } small class="ui-hint" { (text) } }
				div class="ui-actions" {
					a class=(button_class(Variant::Outline, Size::Md)) href=(href) {
						"Manage" span class="ui-visually-hidden" { " " (title) }
					}
				}
			}
		}
	};
	card(&html! {
		(card_heading("Integrations", Some("Keys podkit uses on your behalf.")))
		ul class="ui-sec-list" aria-label="Integrations" {
			(row("Tailscale auth key", "Puts applications on your tailnet.", format!("{base}/settings/tailscale")))
			@if ctx.perms.can(Action::Read, Resource::Model) {
				(row("Hugging Face token", "For gated models and higher download limits.", format!("{base}/models/settings")))
			}
		}
	})
}

#[derive(Deserialize)]
struct RenameSignals {
	name: String,
}

async fn rename(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<RenameSignals>,
) -> Response {
	match service::rename(&s.db, ctx.user.id, ctx.team.id, &sig.name).await {
		Ok(team) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("Team renamed to {}.", team.name),
			);
			sse::signals(&serde_json::json!({ "_error": "" }))
				.and(save_bar_saved())
				.and(sse::redirect(&format!("/teams/{}/settings", team.id)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn upload_avatar(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	form: Multipart,
) -> Response {
	let result = match avatars::read_upload(form).await {
		Ok((declared, bytes)) => {
			avatars::service::set_team(&s.db, ctx.user.id, ctx.team.id, declared.as_deref(), &bytes)
				.await
				.map(|_| ())
		}
		Err(e) => Err(e),
	};
	answer(
		&cookies,
		&format!("/teams/{}/settings", ctx.team.id),
		result,
		"Team picture updated.",
	)
}

async fn remove_avatar(State(s): State<AppState>, ctx: TeamCtx, cookies: Cookies) -> Response {
	let result = avatars::service::clear_team(&s.db, ctx.user.id, ctx.team.id).await;
	answer(
		&cookies,
		&format!("/teams/{}/settings", ctx.team.id),
		result,
		"Team picture removed.",
	)
}

#[derive(Deserialize)]
struct DeleteSignals {
	#[serde(default)]
	confirm: String,
}

/// The same service as the API's `DELETE /api/v1/teams/{team}`: the slug must be typed again
/// here, so a forged request does not skip the question. Afterwards the person lands on
/// their next team, or on the page that says they have none.
async fn delete_team(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<DeleteSignals>,
) -> Response {
	match service::delete(&s, ctx.user.id, ctx.team.id, &sig.confirm).await {
		Ok(()) => sse::redirect("/").into_response(),
		Err(e) => error::action(&e),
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
	use crate::tests::{PgPool, app, call, count, db_test};

	const DEVELOPER: i64 = 4;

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
	async fn the_danger_zone_asks_for_the_slug_and_only_the_owner_sees_it(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, bob, team) = team_with(&app, DEVELOPER).await;
		let page = format!("/teams/{team}/settings");
		let delete = format!("{page}/delete");

		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		let main = page_main(&body);
		assert_contains(main, "Danger zone");
		assert_contains(main, "Delete this team?");
		assert_contains(
			main,
			"Type <strong class=\"break-all\">alice</strong> to confirm",
		);
		let (_, _, body) = get_html(&app, &page, Some(&bob)).await;
		assert_not_contains(page_main(&body), "Danger zone");
		assert_not_contains(page_main(&body), "Delete this team?");

		// A forged post from the Developer is refused, and so is one with the wrong name.
		let (_, _, body) =
			post_signals(&app, &delete, Some(&bob), &json!({ "confirm": "alice" })).await;
		assert_contains(&body, "You don't have permission to do that.");
		let (_, _, body) =
			post_signals(&app, &delete, Some(&alice), &json!({ "confirm": "Alice" })).await;
		assert_contains(&body, "Type alice to confirm.");
		assert_eq!(count(&db, "teams").await, 1);

		let (s, _, body) =
			post_signals(&app, &delete, Some(&alice), &json!({ "confirm": "alice" })).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "window.location.assign('/')");
		assert_eq!(count(&db, "teams").await, 0);
	}
}
