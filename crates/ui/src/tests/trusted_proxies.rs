//! Behind a proxy podkit does not trust, the Security page tells the administrator which
//! address to add to `TRUSTED_PROXIES`. `cargo test -p podkit-ui -- trusted_proxies`.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::tests::{PgPool, app, db_test, team_id, user_with_team};
use podkit_core::client_ip::{TrustedProxies, set_trusted};

const VISITOR: &str = "203.0.113.9";
const HINT: &str = "TRUSTED_PROXIES";

/// Sends a request from the socket address `peer`, forwarded for [`VISITOR`] or not.
async fn from(app: &Router, peer: &str, forwarded: bool, req: Request<Body>) -> String {
	let (mut parts, body) = req.into_parts();
	if forwarded {
		parts
			.headers
			.insert("x-forwarded-for", VISITOR.parse().unwrap());
	}
	parts
		.extensions
		.insert(ConnectInfo(SocketAddr::new(peer.parse().unwrap(), 40000)));
	let resp = app
		.clone()
		.oneshot(Request::from_parts(parts, body))
		.await
		.unwrap();
	assert_eq!(resp.status(), StatusCode::OK);
	let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
		.await
		.unwrap();
	String::from_utf8(bytes.to_vec()).unwrap()
}

/// Signs `name` in through `peer` and returns the session's token.
async fn sign_in(app: &Router, peer: &str, name: &str) -> String {
	let login = Request::post("/api/v1/auth/login")
		.header(header::CONTENT_TYPE, "application/json")
		.body(Body::from(
			json!({ "email": format!("{name}@example.com"), "password": "correct horse battery" })
				.to_string(),
		))
		.unwrap();
	let body: Value = serde_json::from_str(&from(app, peer, true, login).await).unwrap();
	body["token"].as_str().unwrap().to_owned()
}

async fn security_page(
	app: &Router,
	peer: &str,
	forwarded: bool,
	team: i64,
	session: &str,
) -> String {
	let req = Request::get(format!("/teams/{team}/account/security"))
		.header(header::COOKIE, format!("session={session}"))
		.body(Body::empty())
		.unwrap();
	from(app, peer, forwarded, req).await
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn trusted_proxies_the_administrator_is_told_which_proxy_is_not_trusted(db: PgPool) {
	let app = app(db.clone()).await;
	let (_, team) = user_with_team(&app, "ann").await;
	user_with_team(&app, "bob").await;
	let bobs_team = team_id(&db, "bob").await;
	let ann = sign_in(&app, "127.0.0.1", "ann").await;
	let bob = sign_in(&app, "127.0.0.1", "bob").await;

	let html = security_page(&app, "127.0.0.1", true, team, &ann).await;
	let hint = html
		.split("proxy's address instead of yours")
		.nth(1)
		.unwrap();
	let hint = hint.split("docs/trusted-proxies.md").next().unwrap();
	assert!(hint.contains(HINT) && hint.contains("127.0.0.1"), "{hint}");
	assert!(
		!html.contains(VISITOR),
		"the forwarded address is not believed"
	);

	let member = security_page(&app, "127.0.0.1", true, bobs_team, &bob).await;
	assert!(
		member.contains("127.0.0.1"),
		"the session keeps the peer's address"
	);
	assert!(!member.contains(HINT));

	let direct = security_page(&app, "127.0.0.1", false, team, &ann).await;
	assert!(!direct.contains(HINT));
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn trusted_proxies_a_trusted_one_names_the_visitor_and_the_hint_is_gone(db: PgPool) {
	// The list is one per process, so this proxy is one no other test comes from.
	let proxy = "192.0.2.53";
	set_trusted(TrustedProxies::parse(proxy).unwrap());
	let app = app(db).await;
	let (_, team) = user_with_team(&app, "ann").await;
	let ann = sign_in(&app, proxy, "ann").await;

	let html = security_page(&app, proxy, true, team, &ann).await;

	assert!(html.contains(VISITOR));
	assert!(!html.contains(proxy));
	assert!(!html.contains(HINT));
}
