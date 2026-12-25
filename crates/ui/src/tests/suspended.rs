//! A suspended person is a stranger on every route: the router is walked, and each route
//! (every path the API and the web UI registered, with every method) answers the old session
//! and the old API token of a suspended person exactly as it answers someone who is not signed
//! in. The routes that answer a stranger with a page or data are listed below, each with the
//! reason it is public; a route added tomorrow that does is not on the list, so this fails
//! until someone says why. `cargo test -p podkit-ui -- suspended`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use sqlx::PgPool;
use tower::ServiceExt;

use super::foreign_team_404::{fill, paths};
use crate::tests::{app, user_with_team};

const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

/// Routes that serve a stranger on purpose: a prefix of the registered path, and why.
pub(super) const PUBLIC: &[(&str, &str)] = &[
	("/health", "the load balancer's probe"),
	(
		"/api/v1/openapi.json",
		"the description of the API, the same on every installation",
	),
	(
		"/_test/live/",
		"the live-view test harness, compiled into the tests only",
	),
	(
		"/market/",
		"where the catalog's website sends a visitor: it asks the browser to come back with its cookie",
	),
	(
		"/api/v1/teams/{team_id}/notifications/events",
		"a constant list of event kinds that holds nothing of any team",
	),
	(
		"/theme",
		"the light and dark switch is a cookie of the browser, not of an account",
	),
	(
		"/static/",
		"the stylesheet, scripts, fonts and icons the sign-in page itself needs",
	),
	("/login", "the sign-in page"),
	(
		"/register",
		"the sign-up page; it checks the registration policy and the setup token itself",
	),
	(
		"/logout",
		"signing out of a session that is already gone is not an error",
	),
	("/api/v1/auth/login", "signing in"),
	(
		"/api/v1/auth/register",
		"signing up, under the registration policy and the setup token",
	),
	("/api/v1/auth/logout", "signing out"),
	("/api/v1/catalog", "the public template and image catalog"),
	("/api/v1/huggingface", "the public model search"),
	("/api/v1/templates", "the public template catalog"),
	(
		"/{*",
		"the fallback, which answers 404 to every path that is not a route",
	),
	(
		"/api/v1/webhooks/",
		"authenticated by the secret in the request, not by a person",
	),
	(
		"/webhooks/",
		"authenticated by the secret in the request, not by a person",
	),
	(
		"/hooks/",
		"authenticated by the secret in the request, not by a person",
	),
	(
		"/auth/",
		"the identity provider sign-in and callback, which end in a session of their own",
	),
	(
		"/sso/",
		"the identity provider sign-in and callback, which end in a session of their own",
	),
	(
		"/invite",
		"an invitation link: the page explains it and asks to sign in",
	),
	(
		"/api/v1/auth/password/forgot",
		"asks for a reset link: whoever forgot a password has no session",
	),
	(
		"/api/v1/auth/password/reset",
		"the reset link's token is the credential",
	),
	(
		"/setup",
		"the first-run page, closed once an account exists",
	),
	("/s/", "a team's public status page"),
	("/status/", "a team's public status page"),
	(
		"/avatars/",
		"pictures shown to people who are not signed in (the sign-in page, invites)",
	),
	("/.well-known/", "protocol discovery documents"),
	(
		"/mcp",
		"authenticated by the API token's own checks, which refuse a suspended owner",
	),
	(
		"/api/v1/mcp",
		"authenticated by the API token's own checks, which refuse a suspended owner",
	),
];

pub(super) fn public(path: &str) -> Option<&'static str> {
	PUBLIC
		.iter()
		.find(|(prefix, _)| path == *prefix || path.starts_with(prefix))
		.map(|(_, why)| *why)
}

/// What came back: the status, and where it sends the caller (a `Location`, or the script of a
/// Datastar action that navigates).
type Answer = (StatusCode, Option<String>);

fn to_login(location: Option<&str>) -> bool {
	location.is_some_and(|l| l.starts_with("/login"))
}

/// A stranger got something: not an error, and not sent to sign in.
fn served(answer: &Answer) -> bool {
	(answer.0.is_success() || answer.0.is_redirection()) && !to_login(answer.1.as_deref())
}

pub(super) async fn ask(
	app: &axum::Router,
	method: &str,
	uri: &str,
	credential: Option<(&str, &str)>,
) -> Answer {
	let mut req = Request::builder()
		.method(method)
		.uri(uri)
		.header(header::HOST, "podkit.test")
		.header("x-forwarded-proto", "https")
		.header(header::ORIGIN, "https://podkit.test");
	if let Some((how, token)) = credential {
		req = match how {
			"cookie" => req.header(header::COOKIE, format!("__Host-session={token}")),
			// What a sibling subdomain can plant: none of these is the `__Host-` cookie.
			"plain" => req.header(header::COOKIE, format!("session={token}")),
			"encoded" => req.header(header::COOKIE, format!("%5F%5FHost-session={token}")),
			"encoded-lower" => req.header(header::COOKIE, format!("%5f%5fhost-session={token}")),
			"partly-encoded" => req.header(header::COOKIE, format!("__Host-sess%69on={token}")),
			"twice" => req.header(
				header::COOKIE,
				format!("__Host-session={token}; __Host-session={token}"),
			),
			"twice-headers" => req
				.header(header::COOKIE, format!("__Host-session={token}"))
				.header(header::COOKIE, format!("__Host-session={token}")),
			_ => req.header(header::AUTHORIZATION, format!("Bearer {token}")),
		};
	}
	let body = if method == "GET" {
		Body::empty()
	} else {
		req = req
			.header(header::CONTENT_TYPE, "application/json")
			.header("datastar-request", "true");
		Body::from("{}")
	};
	let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
	let status = resp.status();
	let mut location = resp
		.headers()
		.get(header::LOCATION)
		.and_then(|l| l.to_str().ok())
		.map(str::to_owned);
	if location.is_none() && status.is_success() {
		let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
			.await
			.unwrap();
		let text = String::from_utf8_lossy(&bytes);
		// `window.location.assign('/login')`: the answer of an action to someone not signed in.
		if let Some(at) = text.find("window.location.assign('") {
			location = Some(
				text[at + "window.location.assign('".len()..]
					.chars()
					.take_while(|c| *c != '\'')
					.collect(),
			);
		}
	}
	(status, location)
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn suspended_every_route_treats_a_suspended_person_as_a_stranger(db: PgPool) {
	let app = app(db.clone()).await;
	let (_admin, _) = user_with_team(&app, "alice").await;
	let (bob, team) = user_with_team(&app, "bob").await;
	let alice: i64 = sqlx::query_scalar("SELECT id FROM users WHERE name = 'alice'")
		.fetch_one(&db)
		.await
		.unwrap();
	let bob_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
		.fetch_one(&db)
		.await
		.unwrap();
	let all = paths(&app);
	assert!(all.len() > 300, "only {} paths found", all.len());

	// Before: the credentials are good, so the walk below is not looking at routes that
	// refuse everyone. A good session is served on a fair share of them.
	let mut served_before = 0;
	for path in &all {
		let uri = fill(path, team);
		let (status, location) = ask(&app, "GET", &uri, Some(("cookie", &bob))).await;
		if served(&(status, location)) {
			served_before += 1;
		}
	}
	assert!(
		served_before > 100,
		"a good session reached only {served_before} routes"
	);

	podkit_core::admin::service::suspend_user(
		&db,
		podkit_core::ids::UserId(alice),
		podkit_core::ids::UserId(bob_id),
	)
	.await
	.unwrap();
	// Credentials of a suspended person that still exist: put them back as if the revocation
	// had missed them, so the central check is what refuses, not the delete.
	let session = podkit_core::auth::session::create_with(
		&db,
		podkit_core::ids::UserId(alice),
		podkit_core::auth::session::Method::Password,
	)
	.await
	.unwrap();
	sqlx::query("UPDATE sessions SET user_id = $1")
		.bind(bob_id)
		.execute(&db)
		.await
		.unwrap();
	// A token row of the suspended person that the revocation missed: the check in the
	// token lookup is what refuses it.
	let token = podkit_core::auth::tokens::service::create(
		&db,
		podkit_core::ids::UserId(bob_id),
		podkit_core::ids::TeamId(team),
		podkit_core::auth::tokens::service::CreateInput {
			name: "leftover".to_owned(),
			scopes: podkit_core::auth::tokens::Scope::ALL.to_vec(),
			project_ids: Vec::new(),
			ceiling: None,
			expires_at: None,
		},
	)
	.await
	.unwrap()
	.secret;

	let mut wrong = Vec::new();
	let mut stranger_served = Vec::new();
	let mut probes = 0;
	for path in &all {
		let uri = fill(path, team);
		for method in METHODS {
			let stranger = ask(&app, method, &uri, None).await;
			if served(&stranger) {
				stranger_served.push(format!("{method} {path}: {}", stranger.0));
				if public(path).is_none() {
					wrong.push(format!(
						"{method} {path} serves a stranger ({}) and is not on the public list",
						stranger.0
					));
				}
				continue;
			}
			for (how, credential) in [
				("cookie", session.as_str()),
				("bearer", session.as_str()),
				("bearer", token.as_str()),
			] {
				probes += 1;
				let got = ask(&app, method, &uri, Some((how, credential))).await;
				let refused = got.0.is_client_error()
					|| (got.0.is_redirection()
						&& got.1.as_deref().is_some_and(|l| l.starts_with("/login")))
					|| (got.0 == stranger.0 && got.1 == stranger.1);
				let like_a_stranger = got.0 == stranger.0
					|| (got.0.is_client_error() && stranger.0.is_client_error());
				if !refused || !like_a_stranger {
					wrong.push(format!(
						"{method} {path} with a suspended {how} credential: {} {:?}, a stranger gets {} {:?}",
						got.0, got.1, stranger.0, stranger.1
					));
				}
			}
		}
	}
	assert!(probes > 3000, "only {probes} probes");
	assert!(
		stranger_served.len() >= 5,
		"the public list is read from the router: {stranger_served:?}"
	);
	assert!(
		wrong.is_empty(),
		"{} of {probes} probes:\n{}",
		wrong.len(),
		wrong.join("\n")
	);
}

#[test]
fn suspended_the_public_list_names_a_reason_for_every_entry() {
	for (prefix, why) in PUBLIC {
		assert!(prefix.starts_with('/'), "{prefix}");
		assert!(why.len() >= 10, "{prefix}: say why it is public");
	}
	assert_eq!(public("/health").map(|_| ()), Some(()));
	assert!(public("/api/v1/teams/1/projects").is_none());
	assert!(public("/teams/1/settings/administration").is_none());
}

/// The dashboard's sign-in tells a suspended person why they cannot sign in, but only once they
/// proved who they are: a wrong password, an unknown email and a suspended account with a
/// wrong password all get the same answer. `cargo test -p podkit-ui -- suspended_sign_in`.
#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn suspended_sign_in_on_the_dashboard_says_so_only_after_the_password(db: PgPool) {
	use crate::testing::Browser;
	use podkit_core::tests::two_factor::{PASSWORD, code, enrol, uid};
	use serde_json::json;

	let st = crate::tests::state(db.clone());
	let app = crate::routes(st.clone()).await.unwrap();
	for name in ["alice", "bob", "carol", "dave"] {
		user_with_team(&app, name).await;
	}
	let (secret, _) = enrol(&st, uid(&db, "dave").await).await;
	sqlx::query("UPDATE users SET suspended_at = NOW() WHERE name IN ('bob', 'dave')")
		.execute(&db)
		.await
		.unwrap();
	let sessions = || async {
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sessions")
			.fetch_one(&db)
			.await
			.unwrap()
	};
	let before = sessions().await;

	let try_login = |email: &'static str, password: &'static str| {
		let (app, creds) = (
			app.clone(),
			json!({ "email": email, "password": password, "next": "/" }),
		);
		async move {
			let mut b = Browser::default();
			let (status, headers, body) = b.post(&app, "/login", &creds).await;
			assert_eq!(status, StatusCode::OK);
			assert!(!b.has_session(), "{email}: {body}");
			(headers, body, b)
		}
	};
	let wrong = "wrong password here";

	// What a wrong password gets, for an active account: the reference answer.
	let (_, generic, _) = try_login("carol@example.com", wrong).await;
	assert!(generic.contains("Wrong email or password."), "{generic}");
	// A suspended account with a wrong password, and an email nobody has, get the same bytes.
	for email in ["bob@example.com", "dave@example.com", "nobody@example.com"] {
		let (_, body, _) = try_login(email, wrong).await;
		assert_eq!(body, generic, "{email}");
	}

	// The right password of a suspended account: the clear message, and no session.
	let (_, body, _) = try_login("bob@example.com", PASSWORD).await;
	assert!(
		body.contains("This account is suspended by the administrator of this podkit instance."),
		"{body}"
	);
	assert!(!body.contains("Sign-in failed"), "{body}");
	assert_eq!(sessions().await, before, "no session was opened");

	// With two-step verification the password alone says nothing about the account; the
	// message comes after the second factor, as the JSON API's does.
	let (_, body, mut b) = try_login("dave@example.com", PASSWORD).await;
	assert!(body.contains("/login/two-step"), "{body}");
	assert!(!body.contains("suspended"), "{body}");
	let (status, _, body) = b
		.post(
			&app,
			"/login/two-step",
			&json!({ "code": "000000", "recovery": "" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK);
	assert!(!body.contains("suspended"), "{body}");
	let (_, _, body) = b
		.post(
			&app,
			"/login/two-step",
			&json!({ "code": code(&secret, 0), "recovery": "" }),
		)
		.await;
	assert!(
		body.contains("This account is suspended by the administrator of this podkit instance."),
		"{body}"
	);
	assert_eq!(sessions().await, before, "no session was opened");

	// The JSON API says the same, with 403.
	let (s, body) = crate::tests::call(
		&app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(json!({ "email": "bob@example.com", "password": PASSWORD })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
}
