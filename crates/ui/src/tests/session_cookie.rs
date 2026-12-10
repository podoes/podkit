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
	send_headers(app, https, method, uri, cookie.as_slice(), body).await
}

/// Like [`send`], one `Cookie` header for each of `cookies`.
async fn send_headers(
	app: &axum::Router,
	https: bool,
	method: &str,
	uri: &str,
	cookies: &[&str],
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
	for c in cookies {
		req = req.header(header::COOKIE, *c);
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
	whoami_headers(app, https, &[cookie]).await
}

async fn whoami_headers(app: &axum::Router, https: bool, cookies: &[&str]) -> Option<String> {
	let (s, _, body) = send_headers(app, https, "GET", "/api/v1/me", cookies, None).await;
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
	// A browser refuses a `__Host-` Set-Cookie without `Secure`, a deletion too.
	let host = cookies
		.iter()
		.find(|c| c.starts_with("__Host-session="))
		.unwrap_or_else(|| panic!("{cookies:?}"));
	for want in ["Secure", "Path=/", "Max-Age=0"] {
		assert!(host.contains(want), "{want} in {host}");
	}
	assert!(!host.contains("Domain"), "{host}");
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

/// A name that only looks like `__Host-session` to a server that decodes it is another cookie to
/// a browser, which lets a sibling subdomain set it with `Domain=`. None of them, and no
/// repeated name, may sign anyone in or beat the real cookie.
#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn session_cookie_an_encoded_or_repeated_name_is_not_the_cookie(db: PgPool) {
	let app = app(db).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (mallory, _) = user_with_team(&app, "mallory").await;
	let real = format!("__Host-session={alice}");
	let page = format!("/teams/{team}/projects");

	for name in [
		"%5F%5FHost-session",
		"%5f%5fhost-session",
		"__Host-sess%69on",
		"%255F%255FHost-session",
		"__host-session",
		"__Host-Session",
	] {
		let planted = format!("{name}={mallory}");
		assert_eq!(whoami(&app, true, &planted).await, None, "{name} alone");
		for both in [format!("{real}; {planted}"), format!("{planted}; {real}")] {
			assert_eq!(
				whoami(&app, true, &both).await.as_deref(),
				Some("alice"),
				"{both}"
			);
		}
		assert_eq!(
			whoami_headers(&app, true, &[&real, &planted])
				.await
				.as_deref(),
			Some("alice")
		);
		assert_eq!(
			whoami_headers(&app, true, &[&planted, &real])
				.await
				.as_deref(),
			Some("alice")
		);
		// The dashboard's pages read it the same way.
		let (s, _, _) = send_headers(&app, true, "GET", &page, &[&planted], None).await;
		assert_eq!(s, StatusCode::SEE_OTHER, "{name}");
	}

	// The same name twice, in one header or across two, is no session whichever comes first.
	let planted = format!("__Host-session={mallory}");
	for cookies in [
		vec![format!("{real}; {planted}")],
		vec![format!("{planted}; {real}")],
		vec![real.clone(), planted.clone()],
		vec![planted.clone(), real.clone()],
		vec![format!("{planted}; {planted}")],
	] {
		let refs: Vec<&str> = cookies.iter().map(String::as_str).collect();
		assert_eq!(whoami_headers(&app, true, &refs).await, None, "{cookies:?}");
		let (s, _, _) = send_headers(&app, true, "GET", &page, &refs, None).await;
		assert_eq!(s, StatusCode::SEE_OTHER, "{cookies:?}");
	}

	// The value is the token as sent: encoding it or quoting it makes it another string.
	for value in [
		alice.replace(&alice[..1], &format!("%{:02X}", alice.as_bytes()[0])),
		format!("\"{alice}\""),
		format!("{alice}%00"),
	] {
		let cookie = format!("__Host-session={value}");
		assert_eq!(whoami(&app, true, &cookie).await, None, "{cookie}");
	}
	// A cookie that is not text does not spoil the real one next to it.
	let mut h = axum::http::HeaderMap::new();
	h.insert(header::COOKIE, "x=1".parse().unwrap());
	let req = Request::builder()
		.uri("/api/v1/me")
		.header(header::HOST, HOST)
		.header("x-forwarded-proto", "https")
		.header(
			header::COOKIE,
			axum::http::HeaderValue::from_bytes(
				format!("junk=\u{e9}\u{e9}; __Host-session={alice}").as_bytes(),
			)
			.unwrap(),
		)
		.body(Body::empty())
		.unwrap();
	let resp = app.clone().oneshot(req).await.unwrap();
	assert_eq!(resp.status(), StatusCode::OK);
	// And the terminal's WebSocket asks the same: a planted name is not a session there.
	let uri = format!("/ws/terminal/app-1?team={team}&project=1");
	for planted in [
		format!("%5F%5FHost-session={alice}"),
		format!("session={alice}"),
	] {
		let (s, _, _) = send_headers(&app, true, "GET", &uri, &[&planted], None).await;
		assert_eq!(s, StatusCode::UNAUTHORIZED, "{planted}");
	}
	let (s, _, _) = send_headers(&app, true, "GET", &uri, &[&real], None).await;
	assert_ne!(
		s,
		StatusCode::UNAUTHORIZED,
		"the real cookie passes the session check"
	);
}

/// The sign-in steps keep state in `pk_*` cookies that `tower-cookies` reads: a repeated name
/// or an encoded one is not that cookie either.
#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn session_cookie_the_second_step_cookie_is_read_by_exact_unique_name(db: PgPool) {
	use crate::testing::Browser;
	use podkit_core::tests::two_factor::enrol;

	let st = crate::tests::state(db.clone());
	let app = crate::routes(st.clone()).await.unwrap();
	user_with_team(&app, "dave").await;
	let dave = podkit_core::ids::UserId(podkit_core::tests::user_id(&db, "dave").await);
	enrol(&st, dave).await;
	let mut b = Browser::default();
	let (_, _, body) = b
		.post(
			&app,
			"/login",
			&json!({ "email": "dave@example.com", "password": "correct horse battery", "next": "/" }),
		)
		.await;
	assert!(body.contains("/login/two-step"), "{body}");
	let flow = b.jar["pk_2fa"].clone();

	let step = |cookies: Vec<String>| {
		let app = app.clone();
		async move {
			let refs: Vec<&str> = cookies.iter().map(String::as_str).collect();
			send_headers(&app, true, "GET", "/login/two-step", &refs, None)
				.await
				.0
		}
	};
	assert_eq!(step(vec![format!("pk_2fa={flow}")]).await, StatusCode::OK);
	for cookies in [
		vec![format!("%70k_2fa={flow}")],
		vec![format!("pk%5F2fa={flow}")],
		vec![format!("pk_2fa={flow}; pk_2fa=other")],
		vec!["pk_2fa=other".to_owned(), format!("pk_2fa={flow}")],
	] {
		let got = step(cookies.clone()).await;
		assert_eq!(got, StatusCode::SEE_OTHER, "{cookies:?}");
	}
}

/// Every route, with the session of a signed-in person sent under a name that is not the
/// request's (the plain one on HTTPS) or spelled so that only a decoder takes it for the
/// `__Host-` cookie: each answers exactly as it answers a stranger.
#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn session_cookie_a_planted_cookie_is_a_stranger_on_every_route(db: PgPool) {
	use super::foreign_team_404::{fill, paths};
	use super::suspended::ask;

	let app = app(db).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let all = paths(&app);
	assert!(all.len() > 300, "only {} paths", all.len());

	let mut served = 0;
	let mut wrong = Vec::new();
	let mut probes = 0;
	for path in &all {
		let uri = fill(path, team);
		for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
			let stranger = ask(&app, method, &uri, None).await;
			let good = ask(&app, method, &uri, Some(("cookie", &alice))).await;
			if good != stranger {
				served += 1;
			}
			for how in [
				"plain",
				"encoded",
				"encoded-lower",
				"partly-encoded",
				"twice",
				"twice-headers",
			] {
				probes += 1;
				let got = ask(&app, method, &uri, Some((how, &alice))).await;
				if got != stranger {
					wrong.push(format!(
						"{method} {path} with {how}: {got:?}, a stranger gets {stranger:?}"
					));
				}
			}
		}
	}
	assert!(
		served > 100,
		"the real cookie changed the answer of only {served} probes"
	);
	assert!(probes > 9000, "only {probes} probes");
	assert!(
		wrong.is_empty(),
		"{} probes:\n{}",
		wrong.len(),
		wrong.join("\n")
	);
}
