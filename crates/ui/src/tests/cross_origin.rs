//! A cookie is the browser's, and a browser can be driven from a sibling subdomain (other
//! people's applications run on `*.podkit.chiko.dev`, and `SameSite=Strict` lets those through).
//! So a request authenticated by the session cookie changes nothing unless it comes from
//! podkit's own origin; a request that names its token in an `Authorization` header is a
//! script's and is not asked. `cargo test -p podkit-ui -- cross_origin`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;

use super::foreign_team_404::{fill, paths};
use super::suspended::public;
use crate::tests::{app, call, user_with_team};

const HOST: &str = "dash.podkit.chiko.dev";

struct Sent<'a> {
	method: &'a str,
	uri: &'a str,
	credential: Option<(&'a str, &'a str)>,
	origin: Option<&'a str>,
	site: Option<&'a str>,
}

async fn send(app: &axum::Router, r: Sent<'_>) -> StatusCode {
	let mut req = Request::builder()
		.method(r.method)
		.uri(r.uri)
		.header(header::HOST, HOST)
		.header("x-forwarded-proto", "https")
		.header(header::CONTENT_TYPE, "text/plain");
	if let Some(o) = r.origin {
		req = req.header(header::ORIGIN, o);
	}
	if let Some(s) = r.site {
		req = req.header("sec-fetch-site", s);
	}
	if let Some((how, token)) = r.credential {
		req = if how == "cookie" {
			req.header(header::COOKIE, format!("__Host-session={token}"))
		} else {
			req.header(header::AUTHORIZATION, format!("Bearer {token}"))
		};
	}
	app.clone()
		.oneshot(req.body(Body::from("{}")).unwrap())
		.await
		.unwrap()
		.status()
}

const EVIL: [&str; 5] = [
	"http://dash.podkit.chiko.dev",
	"https://evil.podkit.chiko.dev",
	"https://podkit.chiko.dev",
	"https://dash.podkit.chiko.dev.evil.com",
	"null",
];

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn cross_origin_a_foreign_origin_cannot_use_the_administrators_cookie(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = user_with_team(&app, "alice").await;
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob: i64 = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
		.fetch_one(&db)
		.await
		.unwrap();
	let state = |db: PgPool| async move {
		sqlx::query_as::<_, (bool, bool)>(
			"SELECT (SELECT suspended_at IS NOT NULL FROM users WHERE name = 'bob'),
				(SELECT suspended_at IS NOT NULL FROM teams WHERE slug = 'bob')",
		)
		.fetch_one(&db)
		.await
		.unwrap()
	};
	let routes = [
		format!("/api/v1/instance/users/{bob}/suspend"),
		format!("/api/v1/instance/users/{bob}/unsuspend"),
		format!("/api/v1/instance/teams/{bob_team}/suspend"),
		format!("/api/v1/instance/teams/{bob_team}/unsuspend"),
		// Not an administrator route: any no-body POST of the API.
		format!("/api/v1/teams/{alice_team}/projects/1/applications/1/stop"),
	];
	for uri in &routes {
		for origin in EVIL {
			for site in [Some("same-site"), Some("cross-site"), None] {
				let got = send(
					&app,
					Sent {
						method: "POST",
						uri,
						credential: Some(("cookie", &alice)),
						origin: Some(origin),
						site,
					},
				)
				.await;
				assert_eq!(got, StatusCode::FORBIDDEN, "{uri} from {origin} ({site:?})");
			}
		}
		// No Origin but the browser says it is another site.
		for site in ["same-site", "cross-site"] {
			let got = send(
				&app,
				Sent {
					method: "POST",
					uri,
					credential: Some(("cookie", &alice)),
					origin: None,
					site: Some(site),
				},
			)
			.await;
			assert_eq!(
				got,
				StatusCode::FORBIDDEN,
				"{uri} with only sec-fetch-site {site}"
			);
		}
	}
	assert_eq!(state(db.clone()).await, (false, false), "nothing happened");

	// Its own origin: the real public address, as a proxy hands it over.
	let own = format!("https://{HOST}");
	let ok = |uri: &str, origin: Option<&str>, credential| {
		let app = app.clone();
		let (uri, origin) = (uri.to_owned(), origin.map(str::to_owned));
		async move {
			send(
				&app,
				Sent {
					method: "POST",
					uri: &uri,
					credential: Some(credential),
					origin: origin.as_deref(),
					site: None,
				},
			)
			.await
		}
	};
	let suspend = &routes[0];
	assert_eq!(
		ok(suspend, Some(&own), ("cookie", &alice)).await,
		StatusCode::OK
	);
	assert!(state(db.clone()).await.0);
	assert_eq!(
		ok(&routes[1], None, ("cookie", &alice)).await,
		StatusCode::OK,
		"no Origin: a command line with a cookie jar"
	);
	assert!(!state(db.clone()).await.0);
	// A token in a header is a script's: no Origin is asked, whatever it says.
	for origin in [Some("https://evil.podkit.chiko.dev"), None] {
		assert_eq!(
			ok(suspend, origin, ("bearer", &alice)).await,
			StatusCode::OK,
			"{origin:?}"
		);
		assert_eq!(
			ok(&routes[1], origin, ("bearer", &alice)).await,
			StatusCode::OK
		);
	}
	// Reads are not changes.
	let (s, _) = call(&app, "GET", "/api/v1/instance/users", Some(&alice), None).await;
	assert_eq!(s, StatusCode::OK);
	let got = send(
		&app,
		Sent {
			method: "GET",
			uri: "/api/v1/instance/users",
			credential: Some(("cookie", &alice)),
			origin: Some("https://evil.podkit.chiko.dev"),
			site: Some("same-site"),
		},
	)
	.await;
	assert_eq!(got, StatusCode::OK);
	let _ = json!(null);
}

/// Every route that changes something, probed with a good cookie from a foreign origin: each
/// is refused, or is on the list of routes that answer strangers (with the reason).
#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn cross_origin_every_changing_route_refuses_a_foreign_origin_with_a_good_cookie(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = user_with_team(&app, "alice").await;
	let all = paths(&app);
	assert!(all.len() > 300, "only {} paths", all.len());
	let mut wrong = Vec::new();
	let mut refused = 0;
	for path in &all {
		if public(path).is_some() {
			continue;
		}
		let uri = fill(path, alice_team);
		for method in ["POST", "PUT", "PATCH", "DELETE"] {
			let got = send(
				&app,
				Sent {
					method,
					uri: &uri,
					credential: Some(("cookie", &alice)),
					origin: Some("https://evil.podkit.chiko.dev"),
					site: Some("same-site"),
				},
			)
			.await;
			match got {
				StatusCode::FORBIDDEN => refused += 1,
				// The route does not answer this method at all.
				StatusCode::METHOD_NOT_ALLOWED => {}
				other => wrong.push(format!("{method} {path}: {other}")),
			}
		}
	}
	assert!(refused > 500, "only {refused} refusals");
	assert!(
		wrong.is_empty(),
		"{} routes:\n{}",
		wrong.len(),
		wrong.join("\n")
	);
}
