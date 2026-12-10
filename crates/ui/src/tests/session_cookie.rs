//! The session cookie is `__Host-session` over HTTPS, so a tenant application on a sibling
//! subdomain cannot plant a `session` cookie (`Domain=podkit.chiko.dev`) that the dashboard
//! then reads; on plain HTTP (an SSH tunnel) it stays a host-only `session`. Only the name
//! that belongs to the request's scheme is a credential.
//! `cargo test -p podkit-ui -- session_cookie`.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::tests::{app, user_with_team};

const HOST: &str = "dash.podkit.chiko.dev";

async fn send(
	app: &axum::Router,
	https: bool,
	method: &str,
	uri: &str,
	cookie: Option<&str>,
	body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
	let origin = if https {
		format!("https://{HOST}")
	} else {
		format!("http://{HOST}")
	};
	let mut req = Request::builder()
		.method(method)
		.uri(uri)
		.header(header::HOST, HOST)
		.header(header::ORIGIN, origin);
	if https {
		req = req.header("x-forwarded-proto", "https");
	}
	if let Some(c) = cookie {
		req = req.header(header::COOKIE, c);
	}
	let body = match body {
		Some(b) => {
			req = req.header(header::CONTENT_TYPE, "application/json");
			Body::from(b.to_string())
		}
		None => Body::empty(),
	};
	let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
	let (parts, body) = resp.into_parts();
	let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
	(
		parts.status,
		parts.headers,
		serde_json::from_slice(&bytes).unwrap_or(Value::Null),
	)
}

fn set_cookies(h: &HeaderMap) -> Vec<String> {
	h.get_all(header::SET_COOKIE)
		.iter()
		.map(|v| v.to_str().unwrap().to_owned())
		.collect()
}

/// The user a request is served as, or `None` when it is a stranger's.
async fn whoami(app: &axum::Router, https: bool, cookie: &str) -> Option<String> {
	let (s, _, body) = send(app, https, "GET", "/api/v1/me", Some(cookie), None).await;
	match s {
		StatusCode::OK => Some(body["name"].as_str().unwrap().to_owned()),
		// No token at all (a cookie of the other name is not one), or one that is no session.
		StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST => None,
		other => panic!("{other} {body}"),
	}
}

async fn login(app: &axum::Router, https: bool, name: &str) -> (HeaderMap, String) {
	let (s, h, body) = send(
		app,
		https,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(
			json!({ "email": format!("{name}@example.com"), "password": "correct horse battery" }),
		),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	(h, body["token"].as_str().unwrap().to_owned())
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn session_cookie_over_https_is_host_prefixed_and_over_http_is_plain(db: PgPool) {
	let app = app(db).await;
	user_with_team(&app, "alice").await;

	let (h, token) = login(&app, true, "alice").await;
	let cookies = set_cookies(&h);
	let host = cookies
		.iter()
		.find(|c| c.starts_with("__Host-session="))
		.unwrap_or_else(|| panic!("{cookies:?}"));
	for want in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
		assert!(host.contains(want), "{want} in {host}");
	}
	assert!(!host.contains("Domain"), "{host}");
	assert!(
		host.starts_with(&format!("__Host-session={token};")),
		"{host}"
	);
	assert!(
		cookies
			.iter()
			.all(|c| !c.starts_with("session=") || c.contains("Max-Age=0")),
		"a plain cookie is only ever removed on HTTPS: {cookies:?}"
	);

	// An SSH tunnel to http://127.0.0.1:18080: no Secure, no prefix, still host-only.
	let (h, token) = login(&app, false, "alice").await;
	let cookies = set_cookies(&h);
	assert_eq!(cookies.len(), 1, "{cookies:?}");
	assert!(
		cookies[0].starts_with(&format!("session={token};")),
		"{cookies:?}"
	);
	assert!(
		!cookies[0].contains("Secure") && !cookies[0].contains("Domain"),
		"{cookies:?}"
	);
	assert!(cookies[0].contains("SameSite=Strict") && cookies[0].contains("HttpOnly"));
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn session_cookie_only_the_name_of_the_requests_scheme_is_a_credential(db: PgPool) {
	let app = app(db).await;
	let (alice, _) = user_with_team(&app, "alice").await;
	let (mallory, _) = user_with_team(&app, "mallory").await;

	// Each name on the scheme it belongs to.
	assert_eq!(
		whoami(&app, true, &format!("__Host-session={alice}"))
			.await
			.as_deref(),
		Some("alice")
	);
	assert_eq!(
		whoami(&app, false, &format!("session={alice}"))
			.await
			.as_deref(),
		Some("alice")
	);

	// A `session` cookie a sibling subdomain planted (it is mallory's own, valid, session)
	// is nothing on HTTPS: it neither signs the browser in as mallory nor shadows alice's.
	assert_eq!(
		whoami(&app, true, &format!("session={mallory}")).await,
		None
	);
	for order in [
		format!("session={mallory}; __Host-session={alice}"),
		format!("__Host-session={alice}; session={mallory}"),
	] {
		assert_eq!(
			whoami(&app, true, &order).await.as_deref(),
			Some("alice"),
			"{order}"
		);
	}
	// A `__Host-` cookie that is not a live session is not rescued by a plain one.
	assert_eq!(
		whoami(&app, true, &format!("__Host-session=nope; session={alice}")).await,
		None
	);
	// And the prefixed name is not read on plain HTTP.
	assert_eq!(
		whoami(&app, false, &format!("__Host-session={alice}")).await,
		None
	);
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn session_cookie_a_page_and_logout_follow_the_same_rule(db: PgPool) {
	let app = app(db).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (mallory, _) = user_with_team(&app, "mallory").await;

	let page = format!("/teams/{team}/projects");
	let (s, _, _) = send(
		&app,
		true,
		"GET",
		&page,
		Some(&format!("__Host-session={alice}")),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let (s, h, _) = send(
		&app,
		true,
		"GET",
		&page,
		Some(&format!("session={alice}")),
		None,
	)
	.await;
	assert_eq!(
		s,
		StatusCode::SEE_OTHER,
		"a plain cookie on HTTPS is not signed in"
	);
	assert!(h[header::LOCATION].to_str().unwrap().starts_with("/login"));

	// Logout (the page's) ends the session and removes both names.
	let both = format!("__Host-session={alice}; session={mallory}");
	let (s, h, _) = send(&app, true, "POST", "/logout", Some(&both), None).await;
	assert_eq!(s, StatusCode::SEE_OTHER);
	let cookies = set_cookies(&h);
	for name in ["__Host-session=", "session="] {
		assert!(
			cookies
				.iter()
				.any(|c| c.starts_with(name) && c.contains("Max-Age=0") && c.contains("Path=/")),
			"{name} removed: {cookies:?}"
		);
	}
	assert_eq!(
		whoami(&app, true, &format!("__Host-session={alice}")).await,
		None
	);
	assert_eq!(
		whoami(&app, true, &format!("__Host-session={mallory}"))
			.await
			.as_deref(),
		Some("mallory"),
		"the planted cookie's session is not the one that was ended"
	);
}
