//! Password change and reset, end to end through the JSON API and the mail it sends. Every
//! test name holds `password`, so `-- password` runs them.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::auth::{flow, session, verify_password};
use crate::notifications::settings::Security;
use crate::state::Smtp;
use crate::tests::smtp::{self, Transcript};
use crate::tests::throttle::login;
use crate::tests::two_factor::{PASSWORD, code, enrol};
use crate::tests::{PgPool, call, db_test, state, user_id, user_with_team};

const NEW: &str = "a brand new passphrase";
const BASE: &str = "https://podkit.example.com";
const LINK: &str = "https://podkit.example.com/login/reset/";

/// An instance with a mail relay (a stub that keeps what it is sent) and a public address.
async fn world(db: PgPool) -> (AppState, Router, Transcript) {
	let (port, log) = smtp::stub().await;
	let mut st = state(db);
	let config = Arc::make_mut(&mut st.config);
	config.public_url = Some(BASE.to_owned());
	config.smtp = Some(Smtp {
		host: "127.0.0.1".to_owned(),
		port,
		security: Security::None,
		username: None,
		password: None,
		from: "podkit <podkit@example.com>".to_owned(),
	});
	let app = crate::routes::routes(st.clone()).await.unwrap();
	(st, app, log)
}

fn email(name: &str) -> String {
	format!("{name}@example.com")
}

async fn change(
	app: &Router,
	session: &str,
	current: &str,
	new: &str,
	code: Option<&str>,
) -> (StatusCode, Value) {
	let mut body = json!({ "current_password": current, "new_password": new });
	if let Some(code) = code {
		body["code"] = json!(code);
	}
	call(
		app,
		"POST",
		"/api/v1/auth/password",
		Some(session),
		Some(body),
	)
	.await
}

async fn sign_in(app: &Router, name: &str, password: &str) -> StatusCode {
	login(app, &email(name), password, None).await.0
}

async fn session(app: &Router, name: &str) -> String {
	let (s, body) = login(app, &email(name), PASSWORD, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	body["token"].as_str().unwrap().to_owned()
}

async fn me(app: &Router, token: &str) -> StatusCode {
	call(app, "GET", "/api/v1/me", Some(token), None).await.0
}

async fn forgot(app: &Router, address: &str) -> (StatusCode, Value) {
	call(
		app,
		"POST",
		"/api/v1/auth/password/forgot",
		None,
		Some(json!({ "email": address })),
	)
	.await
}

async fn reset_with(app: &Router, token: &str, password: &str) -> (StatusCode, Value) {
	call(
		app,
		"POST",
		"/api/v1/auth/password/reset",
		None,
		Some(json!({ "token": token, "password": password })),
	)
	.await
}

/// Asks for a link for `name` and returns the token the mail carries.
async fn link_for(st: &AppState, log: &Transcript, name: &str) -> String {
	let before = smtp::text(log).matches(LINK).count();
	assert!(issue(st, &email(name)).await.unwrap(), "a mail goes out");
	let text = smtp::text(log);
	assert_eq!(text.matches(LINK).count(), before + 1, "{text}");
	smtp::token_after(&text[text.rfind(LINK).unwrap()..], LINK)
}

macro_rules! count_rows {
	($db:expr, $table:literal, $user:expr) => {
		sqlx::query_scalar::<_, i64>(concat!(
			"SELECT COUNT(*) FROM ",
			$table,
			" WHERE user_id = $1"
		))
		.bind($user)
		.fetch_one($db)
		.await
		.unwrap()
	};
}

// --- change ----------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_needs_the_current_password(db: PgPool) {
	let (_, app, _) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;

	let (s, body) = change(&app, &alice, "not the password", NEW, None).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		sign_in(&app, "alice", PASSWORD).await,
		StatusCode::OK,
		"unchanged"
	);

	let (s, body) = change(&app, &alice, PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(sign_in(&app, "alice", NEW).await, StatusCode::OK);
	assert_eq!(
		sign_in(&app, "alice", PASSWORD).await,
		StatusCode::UNAUTHORIZED
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_refuses_a_short_new_password_and_an_unknown_caller(db: PgPool) {
	let (_, app, _) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	let (s, body) = change(&app, &alice, PASSWORD, "short", None).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(sign_in(&app, "alice", PASSWORD).await, StatusCode::OK);

	let (s, _) = change(&app, "no-such-session", PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_ends_the_other_sessions_and_keeps_this_one(db: PgPool) {
	let (_, app, _) = world(db.clone()).await;
	let (here, _) = user_with_team(&app, "alice").await;
	let elsewhere = session(&app, "alice").await;
	assert_eq!(me(&app, &elsewhere).await, StatusCode::OK);

	let (s, body) = change(&app, &here, PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["sessions_ended"], 1);
	assert_eq!(
		me(&app, &here).await,
		StatusCode::OK,
		"the session that changed it stays"
	);
	assert_eq!(me(&app, &elsewhere).await, StatusCode::UNAUTHORIZED);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_with_two_factor_needs_a_code(db: PgPool) {
	let (st, app, _) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	let user = UserId(user_id(&db, "alice").await);
	let (secret, recovery) = enrol(&st, user).await;

	let (s, body) = change(&app, &alice, PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::UNAUTHORIZED, "{body}");
	let (s, body) = change(&app, &alice, PASSWORD, NEW, Some("000000")).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		login(&app, &email("alice"), PASSWORD, Some(&code(&secret, 0)))
			.await
			.0,
		StatusCode::OK,
		"nothing changed"
	);

	let (s, body) = change(&app, &alice, PASSWORD, NEW, Some(&code(&secret, 1))).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	// A recovery code is a second factor too, and the only one a passkey-only person has here.
	let (s, body) = change(&app, &alice, NEW, PASSWORD, Some(&recovery[0])).await;
	assert_eq!(s, StatusCode::OK, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_guesses_at_the_current_password_are_throttled(db: PgPool) {
	let (_, app, _) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	for _ in 0..throttle::ACCOUNT_LIMIT {
		let (s, _) = change(&app, &alice, "wrong wrong wrong", NEW, None).await;
		assert_eq!(s, StatusCode::BAD_REQUEST);
	}
	let (s, _) = change(&app, &alice, PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "even the right one waits");
	assert_eq!(
		sign_in(&app, "alice", PASSWORD).await,
		StatusCode::TOO_MANY_REQUESTS
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_is_for_sessions_not_api_tokens(db: PgPool) {
	let (_, app, _) = world(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let token =
		crate::tests::api_tokens::make(&app, &alice, team, json!({ "scopes": ["root"] })).await;
	let (s, _) = change(
		&app,
		crate::tests::api_tokens::secret(&token),
		PASSWORD,
		NEW,
		None,
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(sign_in(&app, "alice", PASSWORD).await, StatusCode::OK);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_an_identity_provider_account_has_none_to_change_or_reset(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	sqlx::query("UPDATE users SET has_password = FALSE")
		.execute(&db)
		.await
		.unwrap();
	let hash: String = sqlx::query_scalar("SELECT password_hash FROM users")
		.fetch_one(&db)
		.await
		.unwrap();

	let (s, body) = change(&app, &alice, PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("identity provider"),
		"{body}"
	);

	assert!(
		!issue(&st, &email("alice")).await.unwrap(),
		"no mail for it"
	);
	assert_eq!(
		count_rows!(&db, "password_resets", user_id(&db, "alice").await),
		0
	);
	assert!(smtp::text(&log).is_empty());

	// Even a link made before the account lost its password does nothing.
	sqlx::query("UPDATE users SET has_password = TRUE")
		.execute(&db)
		.await
		.unwrap();
	let token = link_for(&st, &log, "alice").await;
	sqlx::query("UPDATE users SET has_password = FALSE")
		.execute(&db)
		.await
		.unwrap();
	let (s, _) = reset_with(&app, &token, NEW).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	let after: String = sqlx::query_scalar("SELECT password_hash FROM users")
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(after, hash);
}

// --- reset: asking ----------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_request_does_not_say_whether_the_address_has_an_account(db: PgPool) {
	let (_, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;

	let known = forgot(&app, &email("alice")).await;
	let unknown = forgot(&app, "nobody@example.com").await;
	let malformed = forgot(&app, "not an address").await;
	assert_eq!(known, unknown);
	assert_eq!(known, malformed);
	assert_eq!(known.0, StatusCode::ACCEPTED);

	// Only the inbox of the account learns anything.
	let text = smtp::wait_for(&log, LINK).await;
	assert!(text.contains("RCPT TO:<alice@example.com>"), "{text}");
	tokio::time::sleep(std::time::Duration::from_millis(300)).await;
	let text = smtp::text(&log);
	assert!(
		!text.contains("nobody@example.com") && !text.contains("not an address"),
		"{text}"
	);
	assert_eq!(text.matches("RCPT TO:").count(), 1, "{text}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_is_offered_only_where_mail_can_be_sent(db: PgPool) {
	let app = crate::tests::app(db.clone()).await;
	user_with_team(&app, "alice").await;
	let (s, body) = forgot(&app, &email("alice")).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("cannot send email"),
		"{body}"
	);
	assert_eq!(
		count_rows!(&db, "password_resets", user_id(&db, "alice").await),
		0
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_requests_are_limited_per_address_and_per_account(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;

	// An account is mailed at most RESETS_PER_HOUR times an hour; past it, silence.
	for _ in 0..RESETS_PER_HOUR {
		assert!(issue(&st, &email("alice")).await.unwrap());
	}
	assert!(!issue(&st, &email("alice")).await.unwrap());
	assert_eq!(smtp::text(&log).matches("RCPT TO:").count(), 3);

	// An address is booked for every request, known email or not.
	for i in 0..throttle::RESET_LIMIT {
		let (s, _) = forgot(&app, &format!("nobody{i}@example.com")).await;
		assert_eq!(s, StatusCode::ACCEPTED, "{i}");
	}
	let (s, _) = forgot(&app, "one-more@example.com").await;
	assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_sends_nothing_for_a_suspended_account(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	sqlx::query("UPDATE users SET instance_admin = FALSE, suspended_at = NOW()")
		.execute(&db)
		.await
		.unwrap();
	assert!(!issue(&st, &email("alice")).await.unwrap());
	assert!(smtp::text(&log).is_empty());
}

// --- reset: using the link ---------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_link_is_random_hashed_public_url_based_and_short_lived(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	let alice = user_id(&db, "alice").await;
	let first = link_for(&st, &log, "alice").await;
	let second = link_for(&st, &log, "alice").await;
	assert_ne!(first, second);
	assert!(crate::members::invites::well_formed(&first));
	assert!(smtp::text(&log).contains("Reset your podkit password"));

	// The database holds the digest, not the token.
	let stored: Vec<Vec<u8>> =
		sqlx::query_scalar("SELECT token_hash FROM password_resets ORDER BY created_at")
			.fetch_all(&db)
			.await
			.unwrap();
	assert_eq!(
		stored,
		[
			Sha256::digest(first.as_bytes()).to_vec(),
			Sha256::digest(second.as_bytes()).to_vec()
		]
	);

	let minutes: f64 = sqlx::query_scalar(
		"SELECT (EXTRACT(EPOCH FROM (expires_at - created_at)) / 60)::float8 FROM password_resets LIMIT 1",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	assert!((minutes - 30.0).abs() < 1.0, "{minutes}");

	sqlx::query(
		"UPDATE password_resets SET expires_at = NOW() - INTERVAL '1 second' WHERE token_hash = $1",
	)
	.bind(Sha256::digest(first.as_bytes()).to_vec())
	.execute(&db)
	.await
	.unwrap();
	let (s, _) = reset_with(&app, &first, NEW).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "expired");
	assert_eq!(sign_in(&app, "alice", PASSWORD).await, StatusCode::OK);
	assert_eq!(
		count_rows!(&db, "password_resets", alice),
		2,
		"rows stay for the hourly count"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_link_works_once_and_takes_every_other_link_with_it(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	let first = link_for(&st, &log, "alice").await;
	let second = link_for(&st, &log, "alice").await;

	// The page a link opens names whose password it changes.
	assert_eq!(link_email(&st, &first).await.unwrap(), Some(email("alice")));
	// A password that is too short does not use the link up.
	let (s, _) = reset_with(&app, &first, "short").await;
	assert_eq!(s, StatusCode::BAD_REQUEST);

	let (s, body) = reset_with(&app, &first, NEW).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
	assert_eq!(sign_in(&app, "alice", NEW).await, StatusCode::OK);
	assert_eq!(
		sign_in(&app, "alice", PASSWORD).await,
		StatusCode::UNAUTHORIZED
	);

	for token in [&first, &second] {
		assert_eq!(link_email(&st, token).await.unwrap(), None);
		let (s, _) = reset_with(&app, token, "yet another passphrase").await;
		assert_eq!(s, StatusCode::BAD_REQUEST);
	}
	assert_eq!(
		sign_in(&app, "alice", NEW).await,
		StatusCode::OK,
		"the replay changed nothing"
	);
	for token in ["", "nope", &"A".repeat(64)] {
		assert_eq!(
			reset_with(&app, token, NEW).await.0,
			StatusCode::BAD_REQUEST
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_ends_every_session_but_signs_nobody_in(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	let (first, _) = user_with_team(&app, "alice").await;
	let second = session(&app, "alice").await;
	let token = link_for(&st, &log, "alice").await;

	let (s, _) = reset_with(&app, &token, NEW).await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	assert_eq!(me(&app, &first).await, StatusCode::UNAUTHORIZED);
	assert_eq!(me(&app, &second).await, StatusCode::UNAUTHORIZED);
	assert_eq!(count_rows!(&db, "sessions", user_id(&db, "alice").await), 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_leaves_the_second_factor_and_api_tokens_alone(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let user = UserId(user_id(&db, "alice").await);
	let (secret, _) = enrol(&st, user).await;
	let api =
		crate::tests::api_tokens::make(&app, &alice, team, json!({ "scopes": ["read"] })).await;
	let api = crate::tests::api_tokens::secret(&api).to_owned();

	let token = link_for(&st, &log, "alice").await;
	let (s, _) = reset_with(&app, &token, NEW).await;
	assert_eq!(s, StatusCode::NO_CONTENT);

	// The inbox alone does not get anybody in: the new password still wants the factor.
	let (s, body) = login(&app, &email("alice"), NEW, None).await;
	assert_eq!(s, StatusCode::UNAUTHORIZED, "{body}");
	assert!(
		body["error"].as_str().unwrap().contains("two-step"),
		"{body}"
	);
	assert!(tf::enrolled(&db, user).await.unwrap());
	let (s, _) = login(&app, &email("alice"), NEW, Some(&code(&secret, 1))).await;
	assert_eq!(s, StatusCode::OK);
	// Scripts keep working; the owner revokes tokens one by one if they fear a leak.
	assert_eq!(me(&app, &api).await, StatusCode::OK);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_lifts_the_lockout_and_drops_half_finished_sign_ins(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	let alice = user_id(&db, "alice").await;
	for _ in 0..throttle::ACCOUNT_LIMIT {
		assert_eq!(
			sign_in(&app, "alice", "wrong wrong wrong").await,
			StatusCode::UNAUTHORIZED
		);
	}
	assert_eq!(
		sign_in(&app, "alice", PASSWORD).await,
		StatusCode::TOO_MANY_REQUESTS
	);
	sqlx::query("INSERT INTO auth_flows (token_hash, kind, user_id, data, expires_at) VALUES ('\\x00', 'second_factor', $1, '{}', NOW() + INTERVAL '5 minutes')")
		.bind(alice)
		.execute(&db)
		.await
		.unwrap();

	let token = link_for(&st, &log, "alice").await;
	let (s, _) = reset_with(&app, &token, NEW).await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	assert_eq!(sign_in(&app, "alice", NEW).await, StatusCode::OK);
	assert_eq!(count_rows!(&db, "auth_flows", alice), 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_and_change_are_in_the_audit_log(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	change(&app, &alice, PASSWORD, NEW, None).await;
	let token = link_for(&st, &log, "alice").await;
	reset_with(&app, &token, PASSWORD).await;
	let actions = crate::tests::two_factor::audit_actions(&db).await;
	assert!(
		actions.iter().any(|a| a == "password.change"),
		"{actions:?}"
	);
	assert!(actions.iter().any(|a| a == "password.reset"), "{actions:?}");
}

#[test]
fn password_reset_email_names_the_expiry_and_no_one() {
	let (subject, body) = email_text(
		"https://podkit.example.com/login/reset/abc",
		time::macros::datetime!(2026-12-01 10:05 UTC),
	);
	assert!(!subject.contains('\n'));
	assert!(body.contains("https://podkit.example.com/login/reset/abc"));
	assert!(body.contains("2026-12-01 10:05 UTC"), "{body}");
}

// --- races and the shared lockout ---------------------------------------------------------

/// Spends a link of `name` to reset the password, the way the person does.
async fn reset_now(st: &AppState, app: &Router, log: &Transcript, name: &str, new: &str) {
	let token = link_for(st, log, name).await;
	let (s, body) = reset_with(app, &token, new).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_does_not_clear_the_lockout_of_an_account_with_a_second_factor(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	enrol(&st, alice).await;
	// Guesses at the factor and the password share the account's counter.
	for _ in 0..throttle::ACCOUNT_LIMIT {
		sqlx::query("INSERT INTO auth_failures (subject, at) VALUES ($1, NOW())")
			.bind(throttle::Who::User(alice).subject())
			.execute(&db)
			.await
			.unwrap();
	}
	crate::tests::throttle::hold(&db).await;
	reset_now(&st, &app, &log, "alice", NEW).await;
	let (status, _) = login(&app, &email("alice"), NEW, None).await;
	assert_eq!(
		status,
		StatusCode::TOO_MANY_REQUESTS,
		"a reset gave five fresh guesses"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_reset_does_not_give_the_mail_allowance_back(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	for _ in 0..RESETS_PER_HOUR {
		assert!(issue(&st, &email("alice")).await.unwrap());
	}
	let token = smtp::token_after(&smtp::text(&log), LINK);
	assert_eq!(
		reset_with(&app, &token, NEW).await.0,
		StatusCode::NO_CONTENT
	);
	assert!(
		!issue(&st, &email("alice")).await.unwrap(),
		"using a link zeroed the count of mails sent this hour"
	);
	assert_eq!(smtp::text(&log).matches("RCPT TO:").count(), 3);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_mail_limit_holds_for_requests_that_overlap(db: PgPool) {
	let (st, _app, log) = world(db.clone()).await;
	let alice = {
		let app = crate::routes::routes(st.clone()).await.unwrap();
		user_with_team(&app, "alice").await;
		user_id(&db, "alice").await
	};
	// Hold the account's lock the way a request in the middle of its count would.
	let mut holder = db.begin().await.unwrap();
	sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('password_resets', $1))")
		.bind(alice)
		.execute(&mut *holder)
		.await
		.unwrap();
	let waiting = {
		let st = st.clone();
		tokio::spawn(async move { issue(&st, &email("alice")).await })
	};
	// A request that counts without the lock never waits on it.
	let mut waited = false;
	for _ in 0..200 {
		let n: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
		)
		.fetch_one(&db)
		.await
		.unwrap();
		if n > 0 {
			waited = true;
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(25)).await;
	}
	assert!(waited, "issuing a link does not take the account's lock");
	assert!(!waiting.is_finished());
	holder.rollback().await.unwrap();
	assert!(waiting.await.unwrap().unwrap());
	assert_eq!(smtp::text(&log).matches("RCPT TO:").count(), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_links_are_kept_for_the_hourly_count_and_pruned_after_an_hour(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	link_for(&st, &log, "alice").await;
	sqlx::query("UPDATE password_resets SET created_at = NOW() - INTERVAL '40 minutes', expires_at = NOW() - INTERVAL '10 minutes'")
		.execute(&db)
		.await
		.unwrap();
	assert_eq!(
		purge_expired(&db).await.unwrap(),
		0,
		"still inside the hour it counts for"
	);
	sqlx::query("UPDATE password_resets SET created_at = NOW() - INTERVAL '61 minutes'")
		.execute(&db)
		.await
		.unwrap();
	assert_eq!(purge_expired(&db).await.unwrap(), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_sign_in_that_checked_the_old_password_cannot_open_a_session_after_a_reset(
	db: PgPool,
) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	// The sign-in has checked the password and is about to open its session...
	let who = verify_password(&db, &email("alice"), PASSWORD.to_owned())
		.await
		.unwrap();
	assert!(
		session::create_checked(&db, alice, session::Method::Password, Some(who.version))
			.await
			.is_ok()
	);
	sqlx::query("DELETE FROM sessions")
		.execute(&db)
		.await
		.unwrap();
	// ...when the reset lands.
	reset_now(&st, &app, &log, "alice", NEW).await;
	let late =
		session::create_checked(&db, alice, session::Method::Password, Some(who.version)).await;
	assert!(
		matches!(late, Err(ServerError::InvalidCredentials)),
		"{late:?}"
	);
	assert_eq!(count_rows!(&db, "sessions", alice.0), 0);

	// The same through a change.
	let who = verify_password(&db, &email("alice"), NEW.to_owned())
		.await
		.unwrap();
	let here = session::create(&db, alice).await.unwrap();
	change(&app, &here, NEW, "yet another passphrase", None).await;
	let late =
		session::create_checked(&db, alice, session::Method::Password, Some(who.version)).await;
	assert!(
		matches!(late, Err(ServerError::InvalidCredentials)),
		"{late:?}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_second_step_that_waited_on_the_old_password_is_refused_after_a_reset(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	user_with_team(&app, "alice").await;
	let alice = user_id(&db, "alice").await;
	enrol(&st, UserId(alice)).await;
	let who = verify_password(&db, &email("alice"), PASSWORD.to_owned())
		.await
		.unwrap();
	reset_now(&st, &app, &log, "alice", NEW).await;
	let parked = flow::start_checked(&db, flow::Kind::SecondFactor, &who, &json!({}))
		.await
		.unwrap();
	assert!(
		parked.is_none(),
		"a second step was parked for a password that no longer exists"
	);
	assert_eq!(count_rows!(&db, "auth_flows", alice), 0);
	let fresh = verify_password(&db, &email("alice"), NEW.to_owned())
		.await
		.unwrap();
	assert!(
		flow::start_checked(&db, flow::Kind::SecondFactor, &fresh, &json!({}))
			.await
			.unwrap()
			.is_some()
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_that_was_checking_cannot_overwrite_a_reset_that_landed(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	let (attacker, _) = user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	// The attacker's change has proved the old password...
	let checked = verify_change(
		&st,
		alice,
		Change {
			current: PASSWORD,
			new: "the attackers passphrase",
			code: None,
		},
	)
	.await
	.unwrap();
	// ...when the owner's reset lands.
	reset_now(&st, &app, &log, "alice", NEW).await;
	let late = apply_change(&st, checked, &attacker, "the attackers passphrase").await;
	assert!(matches!(late, Err(ServerError::Validation(_))), "{late:?}");
	assert_eq!(
		sign_in(&app, "alice", NEW).await,
		StatusCode::OK,
		"the owner's password stands"
	);
	assert_eq!(
		sign_in(&app, "alice", "the attackers passphrase").await,
		StatusCode::UNAUTHORIZED
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn password_change_spends_the_links_that_were_out(db: PgPool) {
	let (st, app, log) = world(db.clone()).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	let token = link_for(&st, &log, "alice").await;
	let (s, body) = change(&app, &alice, PASSWORD, NEW, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let (s, _) = reset_with(&app, &token, "the takeover passphrase").await;
	assert_eq!(
		s,
		StatusCode::BAD_REQUEST,
		"a link from before the change still works"
	);
	assert_eq!(sign_in(&app, "alice", NEW).await, StatusCode::OK);
}

#[test]
fn password_reset_mail_and_page_say_what_a_reset_leaves_working() {
	let (_, body) = email_text(
		"https://x/login/reset/a",
		time::macros::datetime!(2026-12-01 10:05 UTC),
	);
	for word in ["API tokens", "passkeys", "linked"] {
		assert!(body.contains(word), "{word}: {body}");
	}
}
