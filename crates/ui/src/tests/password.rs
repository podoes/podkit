//! Changing a password on the Security page and resetting a forgotten one from the sign-in
//! page. The rules (sessions, second factors, rate limits) are tested next to the code, in
//! `podkit_core::auth::password`; these read the pages and the answers of their forms. Every
//! test name holds `password`.

use std::sync::Arc;

use axum::Router;
use axum::http::{StatusCode, header};
use serde_json::json;

use crate::testing::{
	Browser, assert_contains, assert_not_contains, get_html, post_signals, ui_login, ui_session,
};
use crate::tests::{PgPool, call, db_test, state, user_with_team};
use podkit_core::notifications::settings::Security;
use podkit_core::state::{AppState, Smtp};
use podkit_core::tests::smtp::{self, Transcript};
use podkit_core::tests::two_factor::{PASSWORD, enrol};

const NEW: &str = "a brand new passphrase";
const LINK: &str = "https://podkit.example.com/login/reset/";

/// An instance that can send mail to a stub; `without_mail` leaves the relay out.
async fn world(db: PgPool, mail: bool) -> (AppState, Router, Transcript) {
	let (port, log) = smtp::stub().await;
	let mut st = state(db);
	let config = Arc::make_mut(&mut st.config);
	if mail {
		config.public_url = Some("https://podkit.example.com".to_owned());
		config.smtp = Some(Smtp {
			host: "127.0.0.1".to_owned(),
			port,
			security: Security::None,
			username: None,
			password: None,
			from: "podkit <podkit@example.com>".to_owned(),
		});
	}
	let app = crate::routes(st.clone()).await.unwrap();
	(st, app, log)
}

async fn can_sign_in(app: &Router, name: &str, password: &str) -> bool {
	let (_, _, body) = post_signals(
		app,
		"/login",
		None,
		&json!({ "email": format!("{name}@example.com"), "password": password }),
	)
	.await;
	!body.contains("Wrong email or password")
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_forgot_link_shows_only_where_mail_can_be_sent(db: PgPool) {
	let (_, app, _) = world(db.clone(), false).await;
	let (_, _, login) = get_html(&app, "/login", None).await;
	assert_not_contains(&login, "Forgot password?");
	let (status, _, page) = get_html(&app, "/login/forgot", None).await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert_contains(&page, "cannot send email");

	let (_, app, _) = world(db, true).await;
	let (_, _, login) = get_html(&app, "/login", None).await;
	assert_contains(&login, "Forgot password?");
	let (status, _, page) = get_html(&app, "/login/forgot", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_contains(&page, "Send reset link");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_forgot_form_answers_alike_for_every_address_and_mails_the_known_one(db: PgPool) {
	let (_, app, log) = world(db, true).await;
	user_with_team(&app, "ann").await;
	let known = post_signals(
		&app,
		"/login/forgot",
		None,
		&json!({ "email": "ann@example.com" }),
	)
	.await;
	let unknown = post_signals(
		&app,
		"/login/forgot",
		None,
		&json!({ "email": "nobody@example.com" }),
	)
	.await;
	assert_eq!(known.0, StatusCode::OK);
	assert_eq!((known.0, known.2.as_str()), (unknown.0, unknown.2.as_str()));
	assert_contains(&known.2, "_sent");
	let mail = smtp::wait_for(&log, LINK).await;
	assert_contains(&mail, "RCPT TO:<ann@example.com>");
	assert_not_contains(&mail, "nobody@example.com");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_reset_page_and_form_follow_the_link(db: PgPool) {
	let (_, app, log) = world(db, true).await;
	user_with_team(&app, "ann").await;
	let (status, _, page) = get_html(&app, &format!("/login/reset/{}", "a".repeat(64)), None).await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert_contains(&page, "not valid any more");

	post_signals(
		&app,
		"/login/forgot",
		None,
		&json!({ "email": "ann@example.com" }),
	)
	.await;
	let mail = smtp::wait_for(&log, LINK).await;
	let token = smtp::token_after(&mail, LINK);
	let uri = format!("/login/reset/{token}");

	let (status, headers, page) = get_html(&app, &uri, None).await;
	assert_eq!(status, StatusCode::OK);
	assert_contains(&page, "Choose a new password");
	assert_contains(&page, "For ann@example.com.");
	assert_eq!(headers[header::CACHE_CONTROL], "no-store");
	assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");

	let (_, _, body) = post_signals(
		&app,
		&uri,
		None,
		&json!({ "password": NEW, "confirm": "different one" }),
	)
	.await;
	assert_contains(&body, "don't match");
	assert!(can_sign_in(&app, "ann", PASSWORD).await, "nothing changed");

	let (_, _, body) = post_signals(
		&app,
		&uri,
		None,
		&json!({ "password": NEW, "confirm": NEW }),
	)
	.await;
	assert_contains(&body, "_done");
	assert!(can_sign_in(&app, "ann", NEW).await);
	assert!(!can_sign_in(&app, "ann", PASSWORD).await);

	let (_, _, body) = post_signals(
		&app,
		&uri,
		None,
		&json!({ "password": "x".repeat(12), "confirm": "x".repeat(12) }),
	)
	.await;
	assert_contains(&body, "not valid any more");
	let (status, _, _) = get_html(&app, &uri, None).await;
	assert_eq!(status, StatusCode::NOT_FOUND, "the link is used up");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_security_page_changes_it_and_signs_the_others_out(db: PgPool) {
	let (_, app, _) = world(db.clone(), false).await;
	let (cookie, team) = ui_session(&app, "ann").await;
	let other = ui_login(&app, "ann").await;
	let page = format!("/teams/{team}/account/security");
	let change = format!("{page}/password");
	let (_, _, html) = get_html(&app, &page, Some(&cookie)).await;
	assert_contains(&html, "Change password");
	assert_not_contains(&html, "recovery code</label>");

	let (_, _, body) = post_signals(
		&app,
		&change,
		Some(&cookie),
		&json!({ "cur": "wrong", "npw": NEW, "ncf": NEW }),
	)
	.await;
	assert_contains(&body, "not right");
	let (_, _, body) = post_signals(
		&app,
		&change,
		Some(&cookie),
		&json!({ "cur": PASSWORD, "npw": NEW, "ncf": "other" }),
	)
	.await;
	assert_contains(&body, "don't match");
	assert!(can_sign_in(&app, "ann", PASSWORD).await, "nothing changed");

	let (status, _, body) = post_signals(
		&app,
		&change,
		Some(&cookie),
		&json!({ "cur": PASSWORD, "npw": NEW, "ncf": NEW }),
	)
	.await;
	assert_eq!(status, StatusCode::OK);
	assert_contains(&body, &page);
	assert!(can_sign_in(&app, "ann", NEW).await);
	assert_eq!(
		get_html(&app, &page, Some(&cookie)).await.0,
		StatusCode::OK,
		"this session stays"
	);
	assert_ne!(
		get_html(&app, &page, Some(&other)).await.0,
		StatusCode::OK,
		"the other one is gone"
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_security_page_asks_for_a_code_when_there_is_a_second_factor(db: PgPool) {
	let (st, app, _) = world(db.clone(), false).await;
	let (cookie, team) = ui_session(&app, "ann").await;
	let ann = podkit_core::tests::two_factor::uid(&db, "ann").await;
	let (secret, _) = enrol(&st, ann).await;
	let page = format!("/teams/{team}/account/security");
	let (_, _, html) = get_html(&app, &page, Some(&cookie)).await;
	assert_contains(&html, "Code from your app, or a recovery code");

	let change = format!("{page}/password");
	let (_, _, body) = post_signals(
		&app,
		&change,
		Some(&cookie),
		&json!({ "cur": PASSWORD, "npw": NEW, "ncf": NEW }),
	)
	.await;
	assert_contains(&body, "Enter a code");
	let (status, _, body) = post_signals(
		&app,
		&change,
		Some(&cookie),
		&json!({ "cur": PASSWORD, "npw": NEW, "ncf": NEW, "tfcode": podkit_core::tests::two_factor::code(&secret, 1) }),
	)
	.await;
	assert_eq!(status, StatusCode::OK);
	assert_contains(&body, &page);
	let (s, _) = call(
		&app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(json!({ "email": "ann@example.com", "password": NEW })),
	)
	.await;
	assert_eq!(
		s,
		StatusCode::UNAUTHORIZED,
		"the new password still needs the code"
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_security_page_has_no_form_for_an_identity_provider_account(db: PgPool) {
	let (_, app, _) = world(db.clone(), false).await;
	let (cookie, team) = ui_session(&app, "ann").await;
	sqlx::query("UPDATE users SET has_password = FALSE")
		.execute(&db)
		.await
		.unwrap();
	let (_, _, html) = get_html(
		&app,
		&format!("/teams/{team}/account/security"),
		Some(&cookie),
	)
	.await;
	assert_contains(&html, "has no podkit password");
	assert_not_contains(&html, "Current password");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn password_second_step_begun_with_the_old_password_cannot_finish_after_a_change(db: PgPool) {
	let (st, app, _) = world(db.clone(), false).await;
	let (token, _) = user_with_team(&app, "ann").await;
	let ann = podkit_core::tests::two_factor::uid(&db, "ann").await;
	let (secret, recovery) = enrol(&st, ann).await;

	// The password is right and the second step is waiting...
	let mut b = Browser::default();
	let creds = json!({ "email": "ann@example.com", "password": PASSWORD, "next": "/" });
	let (_, _, body) = b.post(&app, "/login", &creds).await;
	assert!(body.contains("/login/two-step"), "{body}");
	// ...when the password is changed from another session.
	let (s, body) = call(
		&app,
		"POST",
		"/api/v1/auth/password",
		Some(&token),
		Some(json!({
			"current_password": PASSWORD, "new_password": NEW,
			"code": podkit_core::tests::two_factor::code(&secret, 1),
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");

	b.post(
		&app,
		"/login/two-step",
		&json!({ "code": "", "recovery": recovery[0] }),
	)
	.await;
	assert!(
		!b.has_session(),
		"the old password's second step opened a session"
	);
	let sessions: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE method = 'password'")
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(sessions, 1, "only the session that changed the password");
}
