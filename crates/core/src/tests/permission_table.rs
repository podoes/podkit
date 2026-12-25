//! What every route of the JSON API answers to someone who should not get far: nobody, a
//! stranger to the team, a read-only member, a read-only token and a token limited to another
//! project. The answers are `permission_table.txt`; the routes and their methods come from
//! the router, so a route added tomorrow fails here until it has a row.
//!
//! `cargo test -p podkit-core --lib -- permission_table`. On a failure the table as the
//! router answers now is written to the temporary directory, to copy from once every changed
//! cell is known to be right.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use super::route_table::{fill, methods, paths};
use super::{call, rich, state};
use crate::auth::permission::ASKED;

const TABLE: &str = include_str!("permission_table.txt");

/// `METHOD route resource:action…`: what [`authorize`](crate::auth::permission::authorize)
/// was asked for while the Viewer called the route, for the `x-podkit-permission` of the API
/// description. A write stops at the first refusal, so it names the one that gates it.
const PERMISSIONS: &str = include_str!("../openapi/permissions.txt");

/// The columns of the table.
const CALLERS: [&str; 5] = [
	"no credential",
	"a member of another team",
	"a member with the Viewer role",
	"an owner's token with the read scope",
	"an owner's token limited to another project",
];

/// The column whose request is sent first: the one that gets furthest without changing
/// anything, so the body the route wants is learnt from its refusals.
const LEARNER: usize = 2;

/// Bodies the services want before they ask who is calling, by method and the path under the
/// team. Everything else is learnt from the extractors' refusals.
const BODIES: &[(&str, &str)] = &[
	("POST /api-tokens", r#"{"name":"x","scopes":["read"]}"#),
	("PUT /dns-providers/{id}", DNS),
	("POST /dns-providers", DNS),
	("POST /import/plan", FILE),
	("POST /import/apply", FILE),
	(
		"POST /servers",
		r#"{"name":"x","hostname":"x","ssh_user":"x","ssh_key_id":1}"#,
	),
	(
		"POST /networks/{network_id}/members",
		r#"{"kind":"application","id":2}"#,
	),
	("POST /presets/needs", PRESET),
	("POST /presets/plan", PRESET_NEW),
	("POST /presets/apply", PRESET_NEW),
	("POST /projects/{project_id}/plan", FILE),
	("POST /projects/{project_id}/apply", FILE),
	(
		"POST /projects/{project_id}/bundle-export",
		r#"{"passphrase":"correct horse battery"}"#,
	),
	(
		"POST /projects/{project_id}/applications",
		r#"{"name":"x","slug":"x","container_port":1,"server_id":1,"image":"nginx:1"}"#,
	),
	(
		"POST /projects/{project_id}/databases",
		r#"{"name":"x","engine":"postgres","server_id":1}"#,
	),
	(
		"POST /projects/{project_id}/stacks",
		r#"{"name":"x","server_id":1,"compose_yaml":"services:\n  web:\n    image: nginx\n"}"#,
	),
	(
		"POST /projects/{project_id}/mcp-servers",
		r#"{"name":"x","server_id":1,"transport":"http","image":"nginx:1","port":8000}"#,
	),
	(
		"POST /projects/{project_id}/databases/{database_id}/pitr/restore",
		r#"{"name":"x","target_time":"2026-01-01T00:00:00Z"}"#,
	),
	(
		"POST /projects/{project_id}/templates/import",
		r#"{"template":"x","compose":"x","server_id":1}"#,
	),
	(
		"POST /projects/{project_id}/templates/{template_id}/deploy",
		r#"{"server_id":1}"#,
	),
];

const DNS: &str = r#"{"name":"x","config":{"kind":"webhook","url":"https://dns.example.com"},"zones":["example.org"]}"#;
/// It changes something (one environment more), so writing it needs more than reading.
const FILE: &str = r#"{"file":"version = 1\n\n[projects.shop]\nname = \"Shop\"\n\n[projects.shop.environments.qa]\nname = \"QA\"\n"}"#;
const PRESET: &str = r#"{"preset":"version = 1\n\n[projects.p]\nname = \"P\"\n"}"#;
const PRESET_NEW: &str =
	r#"{"preset":"version = 1\n\n[projects.p]\nname = \"P\"\n","target":{"new":{}}}"#;

/// The query strings, likewise.
const QUERIES: &[(&str, &str, &str)] = &[
	(
		"GET /git-providers/{provider_id}/branches",
		"repo",
		"acme/shop",
	),
	("GET /sandboxes/{sandbox_id}/files", "path", "/"),
	("GET /sandboxes/{sandbox_id}/file", "path", "/a"),
	("PUT /sandboxes/{sandbox_id}/file", "path", "/a"),
];

/// A form with one file, for the avatar uploads.
const UPLOAD: &str = "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\r\nPNG\r\n--x--\r\n";

/// The header a bundle import takes its key in: base64 of `{"passphrase":"x"}`.
const BUNDLE_HEADER: (&str, &str) = ("x-podkit-bundle", "eyJwYXNzcGhyYXNlIjoieCJ9");

/// The seeded row or the known name a path parameter stands for on `route`.
pub(crate) fn param(route: &str, name: &str) -> String {
	match name {
		"env_slug" => "production",
		"kind" if route.contains("/security/") => "applications",
		"kind" => "application",
		"service" => "grafana",
		"volume_key" => "data",
		"container" => return "a".repeat(64),
		"name" => "vault",
		"rule" => "allowed_registries",
		"source" => "coolify",
		"template_id" => "answer",
		"model_id" if route.starts_with("/api/v1/catalog/") => "qwen3-8-flash-next",
		"id" if route.contains("/mcp-servers/") => "4",
		_ => "1",
	}
	.to_owned()
}

/// A request that gets past the extractors, as far as it could be worked out.
pub(crate) struct Payload {
	body: Value,
	query: BTreeMap<String, String>,
}

impl Payload {
	/// What is known about the route before asking it.
	pub(crate) fn of(method: &str, route: &str) -> Self {
		let under = route.trim_start_matches("/api/v1/teams/{team_id}");
		let key = format!("{method} {under}");
		let body = BODIES.iter().find(|(k, _)| *k == key);
		let query = QUERIES.iter().filter(|(k, ..)| *k == key);
		Self {
			body: body.map_or_else(|| json!({}), |(_, b)| serde_json::from_str(b).unwrap()),
			query: query
				.map(|(_, name, value)| ((*name).to_owned(), (*value).to_owned()))
				.collect(),
		}
	}

	pub(crate) fn uri(&self, path: &str) -> String {
		let query: Vec<String> = self.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
		if query.is_empty() {
			path.to_owned()
		} else {
			format!("{path}?{}", query.join("&"))
		}
	}

	/// Changes what the extractor's `refusal` names; `false` when there is nothing to change.
	pub(crate) fn amend(&mut self, refusal: &str) -> bool {
		let in_query = refusal.contains("query string");
		let Some(reason) = refusal
			.split_once("target type: ")
			.or_else(|| refusal.split_once("query string: "))
			.map(|(_, reason)| reason)
		else {
			return false;
		};
		// `a.b[0]: missing field `c``, or no path at the top level.
		let (at, reason) = match reason.split_once(": ") {
			Some((at, rest)) if !at.contains(' ') => (at, rest),
			_ => ("", reason),
		};
		let quoted = |after: &str| {
			let rest = reason.split_once(after)?.1;
			Some(rest.split_once('`')?.0.to_owned())
		};
		if in_query {
			let field = quoted("missing field `").unwrap_or_else(|| at.to_owned());
			let value = quoted("expected one of `").unwrap_or_else(|| "1".to_owned());
			return !field.is_empty() && self.query.insert(field, value.clone()) != Some(value);
		}
		let Some(target) = place(&mut self.body, at) else {
			return false;
		};
		if let Some(field) = quoted("missing field `") {
			target[field] = json!("x");
			return true;
		}
		let new = if let Some(variant) =
			quoted("expected one of `").or_else(|| quoted("`, expected `"))
		{
			json!(variant)
		} else {
			let expected = reason.split_once("expected ").map_or("", |(_, e)| e);
			match expected {
				e if e.starts_with("a boolean") => json!(true),
				e if e.starts_with("a sequence") => json!([]),
				e if e.starts_with("a map") || e.starts_with("struct") => json!({}),
				e if e.starts_with("a string") || e.starts_with("a borrowed") => json!("x"),
				e if e.starts_with(['i', 'u', 'f']) => json!(1),
				_ => return false,
			}
		};
		let changed = *target != new;
		*target = new;
		changed
	}
}

/// The value at serde's path (`a.b[0]`) in `body`, made where it is missing; `None` when
/// something else is in the way.
fn place<'a>(body: &'a mut Value, at: &str) -> Option<&'a mut Value> {
	let mut target = body;
	for step in at
		.split(['.', '[', ']'])
		.filter(|s| !s.is_empty() && *s != "?")
	{
		target = match step.parse::<usize>() {
			Ok(i) => target.as_array_mut()?.get_mut(i)?,
			Err(_) if target.is_object() || target.is_null() => &mut target[step],
			Err(_) => return None,
		};
	}
	Some(target)
}

/// The status of one request, and the refusal when the request did not get past extraction.
async fn send(
	app: &Router,
	method: &str,
	path: &str,
	token: Option<&str>,
	payload: &Payload,
) -> (u16, Option<String>) {
	let mut request = Request::builder().method(method).uri(payload.uri(path));
	if let Some(token) = token {
		request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
	}
	if path.contains("/bundles/") {
		request = request.header(BUNDLE_HEADER.0, BUNDLE_HEADER.1);
	}
	let body = if method == "GET" {
		Body::empty()
	} else if path.ends_with("/avatar") {
		request = request.header(header::CONTENT_TYPE, "multipart/form-data; boundary=x");
		Body::from(UPLOAD)
	} else {
		request = request.header(header::CONTENT_TYPE, "application/json");
		Body::from(payload.body.to_string())
	};
	let answer = app.clone().oneshot(request.body(body).unwrap());
	let answer = tokio::time::timeout(Duration::from_secs(10), answer)
		.await
		.unwrap_or_else(|_| panic!("{method} {path} did not answer"))
		.unwrap();
	let status = answer.status();
	if !matches!(
		status,
		StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
	) {
		return (status.as_u16(), None);
	}
	let text = axum::body::to_bytes(answer.into_body(), 1 << 20)
		.await
		.unwrap();
	(
		status.as_u16(),
		Some(String::from_utf8_lossy(&text).into_owned()),
	)
}

/// Every `(method, route)` of the API: reads first and deletes last, so an answer does not
/// depend on what a request that got through removed. Signing out comes after all.
async fn api_routes(app: &Router) -> Vec<(String, String)> {
	let mut routes = Vec::new();
	for route in paths(app) {
		if route.starts_with("/api/") {
			for method in methods(app, &fill(&route, |name| param(&route, name))).await {
				routes.push((method, route.clone()));
			}
		}
	}
	routes.sort_by_key(|(method, route)| {
		let turn = match method.as_str() {
			"GET" => 0,
			"DELETE" => 2,
			_ => 1,
		};
		(
			route.starts_with("/api/v1/auth/"),
			turn,
			route.clone(),
			method.clone(),
		)
	});
	routes
}

async fn token_of(app: &Router, owner: &str, body: Value) -> String {
	let (status, answer) = call(
		app,
		"POST",
		"/api/v1/teams/1/api-tokens",
		Some(owner),
		Some(body),
	)
	.await;
	assert!(status.is_success(), "make token: {status} {answer}");
	answer["secret"].as_str().unwrap().to_owned()
}

/// What each caller got, and the request it was.
struct Row {
	got: [u16; 5],
	/// What the Viewer's request was checked against, and whether it held it.
	asked: BTreeMap<String, bool>,
	request: String,
}

impl Row {
	fn line(&self, key: &str) -> String {
		let mut line = key.to_owned();
		for status in self.got {
			let _ = write!(line, " {status}");
		}
		line
	}
}

async fn probe(app: &Router, method: &str, route: &str, tokens: &[Option<String>; 5]) -> Row {
	let path = fill(route, |name| param(route, name));
	let mut payload = Payload::of(method, route);
	let mut got = [0; 5];
	let mut asked = BTreeMap::new();
	for _ in 0..24 {
		let ((status, refusal), now) = ASKED
			.scope(RefCell::default(), async {
				let answer = send(app, method, &path, tokens[LEARNER].as_deref(), &payload).await;
				(answer, ASKED.with(RefCell::take))
			})
			.await;
		got[LEARNER] = status;
		asked = now;
		if !refusal.is_some_and(|r| payload.amend(&r)) {
			break;
		}
	}
	for (caller, token) in tokens.iter().enumerate() {
		if caller != LEARNER {
			got[caller] = send(app, method, &path, token.as_deref(), &payload).await.0;
		}
	}
	let mut request = format!("{method} {}", payload.uri(&path));
	if method != "GET" {
		let _ = write!(request, " {}", payload.body);
	}
	Row {
		got,
		asked,
		request,
	}
}

fn expected() -> BTreeMap<String, Vec<u16>> {
	TABLE
		.lines()
		.filter(|l| !l.is_empty() && !l.starts_with('#'))
		.map(|line| {
			let mut words = line.split_whitespace();
			let key = format!("{} {}", words.next().unwrap(), words.next().unwrap());
			let statuses = words.map(|w| w.parse().unwrap()).collect();
			(key, statuses)
		})
		.collect()
}

/// What differs between the rows the router gave and the table's.
fn differences(rows: &BTreeMap<String, Row>) -> Vec<String> {
	let mut table = expected();
	let mut wrong = Vec::new();
	for (key, row) in rows {
		let Some(want) = table.remove(key) else {
			wrong.push(format!(
				"{key} has no row in permission_table.txt. Check each answer is right, then add:\n  {}",
				row.line(key)
			));
			continue;
		};
		for (caller, (got, want)) in row.got.iter().zip(want).enumerate() {
			if *got != want {
				wrong.push(format!(
					"{key}: {} got {got}, the table says {want}\n  request: {}",
					CALLERS[caller], row.request
				));
			}
		}
	}
	wrong.extend(
		table
			.keys()
			.map(|key| format!("{key} is in permission_table.txt and not in the router")),
	);
	wrong
}

/// What differs between the permissions the walk saw and the committed ones, which
/// `PODKIT_BLESS=1` rewrites.
fn permissions_differ(rows: &BTreeMap<String, Row>) -> Option<String> {
	let mut now = String::new();
	for line in PERMISSIONS.lines().take_while(|l| l.starts_with('#')) {
		let _ = writeln!(now, "{line}");
	}
	for (key, row) in rows.iter().filter(|(_, row)| !row.asked.is_empty()) {
		let asked: Vec<&str> = row.asked.keys().map(String::as_str).collect();
		let _ = writeln!(now, "{key} {}", asked.join(" "));
	}
	if now == PERMISSIONS {
		return None;
	}
	if std::env::var_os("PODKIT_BLESS").is_some() {
		let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/openapi/permissions.txt");
		std::fs::write(path, now).unwrap();
		return None;
	}
	let was: Vec<&str> = PERMISSIONS.lines().collect();
	let is: Vec<&str> = now.lines().collect();
	let added = is
		.iter()
		.filter(|l| !was.contains(l))
		.map(|l| format!("  + {l}"));
	let gone = was
		.iter()
		.filter(|l| !is.contains(l))
		.map(|l| format!("  - {l}"));
	Some(format!(
		"src/openapi/permissions.txt is not what the routes ask for (`PODKIT_BLESS=1` writes it, \
		 then regenerate openapi.json):\n{}",
		added.chain(gone).collect::<Vec<_>>().join("\n")
	))
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn permission_table_every_api_route_answers_as_listed(db: PgPool) {
	let state = state(db);
	let app = crate::routes::routes(state.clone()).await.unwrap();
	let people = rich::seed(&app, &state).await;
	let read = token_of(
		&app,
		&people.owner,
		json!({ "name": "r", "scopes": ["read"] }),
	)
	.await;
	let limited = json!({
		"name": "p",
		"scopes": ["read", "write", "deploy", "delete"],
		"project_ids": [2],
	});
	let limited = token_of(&app, &people.owner, limited).await;
	let tokens = [
		None,
		Some(people.outsider),
		Some(people.viewer),
		Some(read),
		Some(limited),
	];

	let routes = api_routes(&app).await;
	assert!(routes.len() > 300, "only {} routes found", routes.len());
	let mut rows = BTreeMap::new();
	for (method, route) in &routes {
		let row = probe(&app, method, route, &tokens).await;
		rows.insert(format!("{method} {route}"), row);
	}

	let mut wrong = differences(&rows);
	// A refused Viewer whose every check passed was refused by something the description
	// does not name.
	wrong.extend(rows.iter().filter_map(|(key, row)| {
		let unnamed = row.got[LEARNER] == 403 && row.asked.values().all(|held| *held);
		(unnamed && !row.asked.is_empty())
			.then(|| format!("{key}: the Viewer is refused by no permission the route asked for"))
	}));
	wrong.extend(permissions_differ(&rows));
	if !wrong.is_empty() {
		let now: String = rows.iter().map(|(k, r)| r.line(k) + "\n").collect();
		let requests: String = rows.values().map(|r| r.request.clone() + "\n").collect();
		let dir = std::env::temp_dir();
		std::fs::write(dir.join("podkit-permission-table.txt"), now).unwrap();
		std::fs::write(dir.join("podkit-permission-requests.txt"), requests).unwrap();
	}
	assert!(
		wrong.is_empty(),
		"{} differences over {} routes (as answered now: {}/podkit-permission-table.txt):\n\n{}",
		wrong.len(),
		rows.len(),
		std::env::temp_dir().display(),
		wrong.join("\n\n")
	);
}
