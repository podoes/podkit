//! Team pages: creating a team. A user with no team lands here from `/`.

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::Input;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;

use crate::extract::UiUser;
use crate::layout::{self, form_error};
use crate::{error, shell, sse};
use podkit_core::error::ServerError;
use podkit_core::state::AppState;
use podkit_core::teams::service;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/new", get(new_page).post(create))
}

/// The slug a team name suggests: lower-case letters and digits, one dash between words.
/// Runs in the browser while the slug has not been typed by hand (`_slugEdited`).
const SLUG_FROM_NAME: &str = "if (!$_slugEdited) $slug = $name.toLowerCase().normalize('NFKD').replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 60).replace(/-+$/g, '')";

/// What someone with no team sees: the create form, or, where only the administrator creates
/// teams, a line telling them to ask for an invite.
pub async fn no_team_page(s: &AppState, user: &UiUser) -> Response {
	let body = match service::can_create(&s.db, s.config.team_creation, user.id).await {
		Ok(true) => create_form("You aren't in a team yet. Create one to get started."),
		Ok(false) => html! {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "No team yet" }
					p class="ui-lede" { "You are not in a team yet. Ask the administrator for an invite." }
				}
			}
		},
		Err(e) => return error::bare(Some(user), &e.into()),
	};
	layout::bare_page(Some(&user.name), "Teams", &body).into_response()
}

/// The create-team form, as a page body.
fn create_form(intro: &str) -> Markup {
	let form = html! {
		form class="ui-auth-form" method="post" "data-on:submit"="evt.preventDefault(); @post('/teams/new')" {
			(Input::new(Label("Name"), "name")
				.id("team-name")
				.autocomplete("off")
				.required()
				.attr("maxlength", 60)
				.flag("autofocus")
				.flag("data-bind:name")
				.attr("data-effect", SLUG_FROM_NAME))
			(Input::new(Label("Slug"), "slug")
				.id("team-slug")
				.autocomplete("off")
				.placeholder("my-team")
				.required()
				.help("Lower-case letters, digits and dashes. It is filled in from the name until you change it.")
				.class("font-mono")
				.attr("maxlength", 60)
				.attr("pattern", "[a-z0-9]([a-z0-9\\-]*[a-z0-9])?")
				.flag("data-bind:slug")
				.attr("data-on:input", "$_slugEdited = true"))
			(form_error())
			div class="ui-form-actions" {
				(Button::new("Create team")
					.variant(Variant::Primary)
					.submit()
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", "$_busy"))
			}
		}
	};
	html! {
		div class="ui-create-team" data-signals="{name: '', slug: '', _slugEdited: false, _error: ''}" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Create a team" }
					p class="ui-lede" { (intro) }
				}
			}
			(Card::new().body(form))
		}
	}
}

async fn new_page(State(s): State<AppState>, user: UiUser) -> Response {
	match service::can_create(&s.db, s.config.team_creation, user.id).await {
		Ok(true) => layout::bare_page(
			Some(&user.name),
			"New team",
			&create_form("A team holds your projects, servers and members."),
		)
		.into_response(),
		Ok(false) => error::bare(Some(&user), &ServerError::TeamCreationRestricted),
		Err(e) => error::bare(Some(&user), &e.into()),
	}
}

/// "Team X created.", and where to see the limits it starts with when the instance set any.
async fn created_message(s: &AppState, team: &podkit_core::teams::Team) -> String {
	let limited = podkit_core::quotas::service::limits(&s.db, team.id)
		.await
		.is_ok_and(|l| !l.is_empty());
	if limited {
		format!(
			"Team {} created with this instance's default limits. See Settings, Usage & limits.",
			team.name
		)
	} else {
		format!("Team {} created.", team.name)
	}
}

#[derive(Deserialize)]
struct CreateSignals {
	name: String,
	slug: String,
}

async fn create(
	State(s): State<AppState>,
	user: UiUser,
	cookies: tower_cookies::Cookies,
	ReadSignals(sig): ReadSignals<CreateSignals>,
) -> Response {
	match service::create(
		&s.db,
		s.config.team_creation,
		user.id,
		&sig.name,
		&sig.slug,
		"",
	)
	.await
	{
		Ok(team) => {
			podkit_core::billing::team_created(&s, &team).await;
			shell::flash(
				&cookies,
				crate::components::Tone::Success,
				&created_message(&s, &team).await,
			);
			sse::redirect(&format!("/teams/{}/projects", team.id)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use crate::tests::{PgPool, db_test};
	use axum::http::StatusCode;
	use serde_json::json;

	use crate::testing::{assert_contains, get_html, post_signals, ui_session};
	use crate::tests::app;

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn creating_a_team_redirects_to_its_projects(db: PgPool) {
		let app = app(db).await;
		let (cookie, _) = ui_session(&app, "alice").await;

		let (s, _, body) = get_html(&app, "/teams/new", Some(&cookie)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "Create a team");

		let (s, _, body) = post_signals(
			&app,
			"/teams/new",
			Some(&cookie),
			&json!({ "name": "Second", "slug": "second" }),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "window.location.assign('/teams/");
		assert_contains(&body, "/projects')");
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn the_create_form_fills_the_slug_from_the_name_until_it_is_typed(db: PgPool) {
		let app = app(db).await;
		let (cookie, _) = ui_session(&app, "alice").await;
		let (_, _, body) = get_html(&app, "/teams/new", Some(&cookie)).await;
		assert_contains(&body, "_slugEdited: false");
		assert_contains(&body, "data-effect=\"if (!$_slugEdited) $slug = $name");
		assert_contains(&body, "data-on:input=\"$_slugEdited = true\"");
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_taken_or_invalid_slug_is_reported(db: PgPool) {
		let app = app(db).await;
		let (cookie, _) = ui_session(&app, "alice").await;

		let (_, _, body) = post_signals(
			&app,
			"/teams/new",
			Some(&cookie),
			&json!({ "name": "Again", "slug": "alice" }),
		)
		.await;
		assert_contains(&body, "A team with that slug already exists.");

		let (_, _, body) = post_signals(
			&app,
			"/teams/new",
			Some(&cookie),
			&json!({ "name": "Bad", "slug": "Not Valid" }),
		)
		.await;
		assert_contains(&body, "Slug must be");
	}
}

#[cfg(test)]
mod no_team_tests {
	use crate::tests::{PgPool, db_test};
	use axum::http::StatusCode;
	use serde_json::json;

	use crate::testing::{assert_contains, get_html, ui_login};
	use crate::tests::{app, call};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_user_with_no_team_is_offered_the_create_team_form(db: PgPool) {
		let app = app(db).await;
		let creds = json!({ "name": "dana", "email": "dana@example.com", "password": "correct horse battery" });
		let (s, _) = call(&app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		assert!(s.is_success());
		let cookie = ui_login(&app, "dana").await;

		let (s, _, body) = get_html(&app, "/", Some(&cookie)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "Create a team");
		assert_contains(&body, "dana");
	}
}

#[cfg(test)]
mod gate_tests {
	use crate::tests::{PgPool, db_test};
	use axum::http::StatusCode;
	use podkit_core::state::TeamCreation;
	use podkit_core::tests::avatars::add_member;
	use serde_json::json;

	use crate::testing::{
		assert_contains, assert_not_contains, get_html, post_signals, ui_login, ui_session,
	};
	use crate::tests::{app_with_team_creation, call, count};

	const REFUSAL: &str =
		"Only the instance administrator can create teams. Ask them to invite you to a team.";
	const EMPTY: &str = "You are not in a team yet. Ask the administrator for an invite.";

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn only_the_administrator_is_offered_to_create_a_team_in_admin_mode(db: PgPool) {
		let app = app_with_team_creation(db.clone(), TeamCreation::Admin).await;
		let (alice, alice_team) = ui_session(&app, "alice").await;
		let creds = json!({ "name": "bob", "email": "bob@example.com", "password": "correct horse battery" });
		call(&app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		add_member(&db, alice_team, "bob").await;
		let bob = ui_login(&app, "bob").await;
		let projects = format!("/teams/{alice_team}/projects");

		let (_, _, body) = get_html(&app, &projects, Some(&alice)).await;
		assert_contains(&body, "href=\"/teams/new\"");
		let (s, _, body) = get_html(&app, "/teams/new", Some(&alice)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "Create a team");

		let (_, _, body) = get_html(&app, &projects, Some(&bob)).await;
		assert_not_contains(&body, "/teams/new");
		let (s, _, body) = get_html(&app, "/teams/new", Some(&bob)).await;
		assert_eq!(s, StatusCode::FORBIDDEN);
		assert_contains(&body, REFUSAL);
		assert_not_contains(&body, "Create team");

		let (_, _, body) = post_signals(
			&app,
			"/teams/new",
			Some(&bob),
			&json!({ "name": "Bobs", "slug": "bobs" }),
		)
		.await;
		assert_contains(&body, REFUSAL);
		assert_eq!(count(&db, "teams").await, 1);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn an_account_with_no_team_is_told_to_ask_for_an_invite_in_admin_mode(db: PgPool) {
		let app = app_with_team_creation(db, TeamCreation::Admin).await;
		ui_session(&app, "alice").await;
		let creds = json!({ "name": "dana", "email": "dana@example.com", "password": "correct horse battery" });
		let (s, _) = call(&app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		assert!(s.is_success());
		let dana = ui_login(&app, "dana").await;

		let (s, _, body) = get_html(&app, "/", Some(&dana)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, EMPTY);
		assert_not_contains(&body, "Create team");
		assert_not_contains(&body, "/teams/new");
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_team_with_no_server_is_told_how_to_get_one(db: PgPool) {
		let app = app_with_team_creation(db, TeamCreation::Anyone).await;
		ui_session(&app, "alice").await;
		let (bob, team) = ui_session(&app, "bob").await;

		let (s, _, body) = get_html(&app, &format!("/teams/{team}/servers"), Some(&bob)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(
			&body,
			"Add a server, or ask the administrator to lend you one.",
		);
	}
}
