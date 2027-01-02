//! Every GET page of the dashboard, rendered over one seeded database and compared with the
//! copy in `snapshots/`: the net under a change that must not change what a page says. The
//! pages come from the router itself, so one added tomorrow fails here until it has a copy.
//!
//! One file per route holds the `<main>` of the page as the owner sees it, then what a
//! read-only member, the owner of an empty team and resources in other states see, where that
//! differs. `_shell.html` holds one whole page.
//!
//! To accept a change, then read the diff:
//! `PODKIT_SNAPSHOTS=update cargo test -p podkit-ui --all-features -- page_snapshots`

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use podkit_core::notifications::settings::Security;
use podkit_core::state::Smtp;
use regex::Regex;
use sqlx::PgPool;
use tower::ServiceExt;

use crate::testing::ui_login;
use crate::tests::rich;
use crate::tests::route_table::{fill, methods, paths};

const UPDATE: &str =
	"PODKIT_SNAPSHOTS=update cargo test -p podkit-ui --all-features -- page_snapshots";

/// The page kept whole, for the frame around every page.
const SHELL: &str = "/teams/{team_id}/projects";

/// GET routes that are not pages, by the start of the path.
const NOT_PAGES_UNDER: &[&str] = &[
	"/api/",     // the JSON API
	"/static/",  // files
	"/_test/",   // test fixtures
	"/avatars/", // images
	"/ws/",      // sockets
	"/mcp",      // the MCP endpoint
];

/// GET routes that are not pages, by the end of the path: live streams.
const STREAMS: &[&str] = &["/logs/stream", "/requests/stream", "/job-log", "/log"];

/// Pages a signed-in person is sent away from.
const SIGNED_OUT: &[&str] = &[
	"/login",
	"/login/forgot",
	"/login/reset/{token}",
	"/register",
];

/// Routes that answer something other than 200 over the seed, and why that is right.
const OTHER_STATUS: &[(&str, u16)] = &[
	// To the first team's projects.
	("/", 303),
	("/market/{template_id}", 303),
	// No invite link was opened in this browser.
	("/invite", 404),
	// Returns from GitHub without the state podkit sent there.
	("/git-providers/github/callback", 400),
	("/git-providers/github/installed", 303),
	// No sign-in is half done.
	("/login/two-step", 303),
	("/sso/link", 303),
	("/sso/{provider_id}/callback", 400),
	// The seeded provider cannot be discovered: nothing answers at its issuer.
	("/sso/{provider_id}/start", 400),
	// Nothing to poll: the first application runs one copy. The second runs two.
	(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/monitoring/replicas",
		204,
	),
	(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/replicas/running",
		204,
	),
	// Old addresses of tabs that moved.
	(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/failover",
		303,
	),
	(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/mcp",
		303,
	),
	(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/sleep",
		303,
	),
	(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/tailnet",
		303,
	),
	(
		"/teams/{team_id}/projects/{project_id}/databases/{database_id}/connection",
		303,
	),
	// No agent is running: the pages that need the host say so.
	(
		"/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/objects/download",
		502,
	),
	("/teams/{team_id}/sandboxes/{sandbox_id}/file", 502),
	(
		"/teams/{team_id}/servers/{server_id}/containers/{container}",
		502,
	),
	(
		"/teams/{team_id}/servers/{server_id}/containers/{container}/terminal",
		502,
	),
	("/teams/{team_id}/servers/{server_id}/unused", 502),
	// Nothing was stored for the seeded scan.
	("/teams/{team_id}/security/scans/{scan_id}/sbom", 404),
];

/// Routes that change something by being read (the export is audited): rendered once.
const ONCE: &[&str] = &["/teams/{team_id}/settings/audit/export"];

/// Parameters of one route that `param` does not answer for.
const PARAMS: &[(&str, &str, &str)] = &[
	(
		"/login/reset/{token}",
		"token",
		"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
	),
	("/market/{template_id}", "template_id", "answer"),
	(
		"/teams/{team_id}/models/catalog/{catalog_id}",
		"catalog_id",
		"qwen3-8-flash-next",
	),
	("/teams/{team_id}/presets/{source}/{id}", "source", "kept"),
	(
		"/teams/{team_id}/projects/{project_id}/mcp/{app_id}",
		"app_id",
		"4",
	),
	(
		"/teams/{team_id}/projects/{project_id}/security/{kind}/{id}/line",
		"kind",
		"application",
	),
	(
		"/teams/{team_id}/settings/authentication/{scope}/providers/{provider_id}",
		"scope",
		"team",
	),
	(
		"/teams/{team_id}/templates/{template_id}",
		"template_id",
		"answer",
	),
	(
		"/teams/{team_id}/templates/{template_id}/environments",
		"template_id",
		"answer",
	),
	(
		"/teams/{team_id}/projects/{project_id}/templates/{template_id}",
		"template_id",
		"answer",
	),
];

/// Query strings of routes that want one.
const QUERIES: &[(&str, &str, &str)] = &[
	(
		"/teams/{team_id}/models/catalog/search",
		"datastar",
		r#"{"q":"qwen"}"#,
	),
	(
		"/teams/{team_id}/projects/{project_id}/canvas/unlink/preview",
		"datastar",
		r#"{"cvFrom":"a-1","cvTo":"m-1","cvKind":"gateway"}"#,
	),
	(
		"/teams/{team_id}/projects/{project_id}/canvas/wire/preview",
		"datastar",
		r#"{"cvFrom":"a-1","cvTo":"d-1"}"#,
	),
	(
		"/teams/{team_id}/projects/{project_id}/models/{model_id}/link-preview",
		"datastar",
		r#"{"linkApp":"1"}"#,
	),
	(
		"/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/objects/download",
		"key",
		"a.txt",
	),
	(
		"/teams/{team_id}/sandboxes/{sandbox_id}/file",
		"path",
		"/a.txt",
	),
];

/// The seeded rows in other states, rendered too on every page that names one.
const VARIANTS: &[(&str, &str)] = &[
	("app_id", "2"),
	("app_id", "3"),
	("database_id", "2"),
	("database_id", "3"),
	("model_id", "2"),
	("stack_id", "2"),
	("server_id", "10"),
	("task_id", "2"),
	("check_id", "2"),
	("sandbox_id", "2"),
	("file_id", "2"),
	("env_slug", "staging"),
];

fn param(name: &str) -> String {
	match name {
		"env_slug" => "production".to_owned(),
		"slug" => "alice".to_owned(),
		"token" | "container" => "a".repeat(64),
		_ => "1".to_owned(),
	}
}

/// The address of `route`, with the parameter `variant` names set to its value.
fn uri_of(route: &str, variant: Option<(&str, &str)>) -> String {
	let mut uri = fill(route, |name| {
		if let Some((_, value)) = variant.filter(|(n, _)| *n == name) {
			return value.to_owned();
		}
		PARAMS
			.iter()
			.find(|(r, n, _)| *r == route && *n == name)
			.map_or_else(|| param(name), |(.., value)| (*value).to_owned())
	});
	if let Some((_, key, value)) = QUERIES.iter().find(|(r, ..)| *r == route) {
		let query = url::form_urlencoded::Serializer::new(String::new())
			.append_pair(key, value)
			.finish();
		uri = format!("{uri}?{query}");
	}
	uri
}

/// What differs from one run to the next, and what it is replaced by.
static VOLATILE: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
	[
		(r"\?v=[A-Za-z0-9_-]{8}", "?v=HASH"),
		(r"\d{4}-\d{2}-\d{2}([ T]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z| UTC|[+-]\d{2}:\d{2})?)?", "DATE"),
		(r"\b\d{1,2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*( \d{4})?(,? \d{2}:\d{2}( UTC)?)?", "DATE"),
		(r"\b(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{1,2}\b(, \d{4})?", "DATE"),
		// A clock time, also as a script string spells it, and a timestamp for the charts.
		(r"\d{2}:\d{2}(:\d{2})?( |\\u0020)UTC", "TIME UTC"),
		(r"\b1[7-9]\d{8}\b", "EPOCH"),
		// How long ago or until: the next run of a task depends on the hour the test runs.
		(r">(just now|\d+ (min|h|d) ago|in \d+ (min|h|d))<", ">WHEN<"),
		// What a sandbox has left counts down while the test runs.
		(r#"(Time left">)\d+ min<"#, "${1}WHEN<"),
		(r">\d+ min left<", ">WHEN left<"),
		// A line that podkit itself writes into a log says when.
		(
			r#"(class="cn-log-time">)\d\d:\d\d:\d\d<"#,
			"${1}WHEN<",
		),
		// The seed's builds are from the days before, which early in a month is last month.
		(
			r#"(Build minutes</(?:span|th)>\n<(?:span class="cn-meter-value"|td data-label="Used")>)\d+ min"#,
			"${1}N min",
		),
		// The test process's own memory.
		(r"(Control plane</dt>\n<dd>)\d+ MB", "${1}SIZE"),
		// The version of a template's image moves with every update of it.
		(
			r#"(<span class="block max-w-64 truncate font-mono text-xs" title=")([^":]+):[^":]+">[^<]*<"#,
			"${1}${2}:TAG\">${2}:TAG<",
		),
		// Snowflake ids of rows the run itself made (sessions and the like).
		(r"\b\d{15,}\b", "ID"),
		(
			concat!(
				r"\b",
				env!("CARGO_PKG_VERSION_MAJOR"),
				r"\.",
				env!("CARGO_PKG_VERSION_MINOR"),
				r"\.",
				env!("CARGO_PKG_VERSION_PATCH"),
				r"\b"
			),
			"VERSION",
		),
	]
	.into_iter()
	.map(|(pattern, to)| (Regex::new(pattern).unwrap(), to))
	.collect()
});

/// One element per line, so a failure and a diff point at it.
pub(super) fn normalise(html: &str) -> String {
	let mut text = html.replace("><", ">\n<");
	for (pattern, to) in VOLATILE.iter() {
		text = pattern.replace_all(&text, *to).into_owned();
	}
	text
}

/// The `<main>` of a page; all of an answer that has none.
fn main_of(html: &str) -> &str {
	let Some(start) = html.find("<main") else {
		return html;
	};
	let end = html
		.rfind("</main>")
		.map_or(html.len(), |e| e + "</main>".len());
	&html[start..end]
}

struct Answer {
	status: StatusCode,
	/// The body, behind a `Location:` line when the answer is a redirect.
	body: String,
}

async fn get(app: &Router, uri: &str, cookie: Option<&str>) -> Answer {
	let mut request = Request::builder().uri(uri);
	if let Some(cookie) = cookie {
		request = request.header(header::COOKIE, cookie);
	}
	let response = app
		.clone()
		.oneshot(request.body(Body::empty()).unwrap())
		.await
		.unwrap();
	let status = response.status();
	let location = response
		.headers()
		.get(header::LOCATION)
		.map(|to| format!("Location: {}\n", to.to_str().unwrap()))
		.unwrap_or_default();
	let body = axum::body::to_bytes(response.into_body(), usize::MAX);
	let body = tokio::time::timeout(Duration::from_secs(5), body)
		.await
		.unwrap_or_else(|_| panic!("GET {uri} never ends: a stream belongs in STREAMS"))
		.unwrap();
	Answer {
		status,
		body: location + &String::from_utf8_lossy(&body),
	}
}

fn file_of(route: &str) -> String {
	let name = route
		.trim_start_matches("/teams/{team_id}")
		.trim_matches('/')
		.replace('/', ".")
		.replace(['{', '}'], "");
	let team = if route.starts_with("/teams/{team_id}") {
		"team."
	} else {
		""
	};
	let name = if name.is_empty() { "index" } else { &name };
	format!("{team}{name}.html")
}

pub(super) fn snapshot_dir() -> PathBuf {
	PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/tests/snapshots")
}

/// The first line where the two differ, with what came before it.
fn first_difference(stored: &str, now: &str) -> String {
	let stored: Vec<&str> = stored.lines().collect();
	let now: Vec<&str> = now.lines().collect();
	let at = (0..stored.len().max(now.len()))
		.find(|&i| stored.get(i) != now.get(i))
		.unwrap_or_default();
	let context = stored[at.saturating_sub(3)..at.min(stored.len())].join("\n    ");
	format!(
		"  line {}:\n    {context}\n  - {}\n  + {}",
		at + 1,
		stored.get(at).unwrap_or(&"<end>"),
		now.get(at).unwrap_or(&"<end>"),
	)
}

pub(super) struct Walk {
	db: PgPool,
	pub(super) app: Router,
	pub(super) owner: String,
	pub(super) viewer: String,
}

impl Walk {
	/// The dashboard's GET routes that are pages.
	async fn pages(&self) -> Vec<String> {
		let mut pages = Vec::new();
		for route in paths(&self.app) {
			let not_a_page = NOT_PAGES_UNDER.iter().any(|p| route.starts_with(p))
				|| STREAMS.iter().any(|s| route.ends_with(s));
			let uri = fill(&route, param);
			if !not_a_page && methods(&self.app, &uri).await.iter().any(|m| m == "GET") {
				pages.push(route);
			}
		}
		pages
	}

	/// The addresses of the whole pages the owner sees, resources in other states included.
	pub(super) async fn addresses(&self) -> Vec<String> {
		let mut found = Vec::new();
		for route in self.pages().await {
			if SIGNED_OUT.contains(&route.as_str()) || ONCE.contains(&route.as_str()) {
				continue;
			}
			let variants = VARIANTS
				.iter()
				.filter(|(name, _)| route.contains(&format!("{{{name}}}")))
				.map(|v| Some(*v));
			for variant in std::iter::once(None).chain(variants) {
				let uri = uri_of(&route, variant);
				let page = get(&self.app, &uri, Some(&self.owner)).await;
				if page.status == StatusCode::OK && page.body.starts_with("<!DOCTYPE html>") {
					found.push(uri);
				}
			}
		}
		found
	}

	/// The file of `route`, or why it cannot be written.
	async fn render(&self, route: &str) -> Result<String, String> {
		// A resource opened again after a minute moves up the sidebar's recents, so a walk slower
		// than that would order them differently. Ahead of the clock they keep their order.
		sqlx::query(
			"UPDATE sidebar_resources SET opened_at = opened_at + INTERVAL '1 day' \
			 WHERE opened_at <= NOW()",
		)
		.execute(&self.db)
		.await
		.unwrap();
		let uri = uri_of(route, None);
		let cookie = (!SIGNED_OUT.contains(&route)).then_some(self.owner.as_str());
		let first = get(&self.app, &uri, cookie).await;
		let want = OTHER_STATUS
			.iter()
			.find(|(r, _)| *r == route)
			.map_or(200, |(_, status)| *status);
		if first.status.as_u16() != want {
			return Err(format!(
				"GET {route} ({uri}) answered {}, not {want}: give its parameters a value in \
				 `PARAMS` or `QUERIES`, seed what it shows in rich.sql, or list it in `STREAMS` \
				 or `OTHER_STATUS`\n{:.400}",
				first.status,
				main_of(&first.body)
			));
		}
		let body = normalise(&first.body);
		let once = ONCE.contains(&route);
		if !once {
			let again = normalise(&get(&self.app, &uri, cookie).await.body);
			if body != again {
				return Err(format!(
					"GET {route} renders differently twice; normalise it in VOLATILE\n{}",
					first_difference(&body, &again)
				));
			}
		}
		if route == SHELL {
			return Ok(body);
		}
		let mut file = main_of(&body).to_owned() + "\n";
		if cookie.is_none() || once {
			return Ok(file);
		}
		let mut seen = BTreeSet::from([main_of(&body).to_owned()]);
		for (who, uri, cookie) in self.others(route) {
			let answer = get(&self.app, &uri, Some(cookie)).await;
			let html = normalise(&answer.body);
			if seen.insert(main_of(&html).to_owned()) {
				let status = answer.status.as_u16();
				let _ = writeln!(file, "<!-- {who}: {status} -->\n{}", main_of(&html));
			}
		}
		Ok(file)
	}

	/// The other people and states `route` is rendered for.
	fn others<'a>(&'a self, route: &str) -> Vec<(String, String, &'a str)> {
		let mut others = vec![(
			"viewer".to_owned(),
			uri_of(route, None),
			self.viewer.as_str(),
		)];
		if route.starts_with("/teams/{team_id}") && route.matches('{').count() == 1 {
			let uri = uri_of(route, Some(("team_id", "4")));
			others.push(("empty team".to_owned(), uri, &self.owner));
		}
		for (name, value) in VARIANTS {
			if route.contains(&format!("{{{name}}}")) {
				let uri = uri_of(route, Some((name, value)));
				others.push((format!("{name} {value}"), uri, &self.owner));
			}
		}
		others
	}
}

pub(super) async fn walk(db: PgPool) -> Walk {
	let mut state = crate::tests::state(db.clone());
	// With mail configured the password reset pages exist.
	let mut config = (*state.config).clone();
	config.public_url = Some("https://podkit.example.com".to_owned());
	config.smtp = Some(Smtp {
		host: "smtp.example.com".to_owned(),
		port: 587,
		security: Security::StartTls,
		username: None,
		password: None,
		from: "podkit@example.com".to_owned(),
	});
	state.config = Arc::new(config);
	let app = crate::routes(state.clone()).await.unwrap();
	rich::seed(&app, &state).await;
	let owner = ui_login(&app, "alice").await;
	let viewer = ui_login(&app, "vera").await;
	Walk {
		db,
		app,
		owner,
		viewer,
	}
}

/// The routes the tables above name must still be pages, or an entry outlives its reason.
fn assert_listed_routes_are_pages(pages: &[String]) {
	let listed = OTHER_STATUS
		.iter()
		.map(|(r, _)| *r)
		.chain(SIGNED_OUT.iter().copied())
		.chain(ONCE.iter().copied())
		.chain(PARAMS.iter().map(|(r, ..)| *r))
		.chain(QUERIES.iter().map(|(r, ..)| *r))
		.chain([SHELL]);
	for route in listed {
		assert!(
			pages.iter().any(|p| p == route),
			"{route} is listed in page_snapshots.rs and is no page"
		);
	}
}

/// Writes or compares one file; `Some` says what is wrong with it.
pub(super) fn check(name: &str, route: &str, now: &str, update: bool) -> Option<String> {
	let path = snapshot_dir().join(name);
	if update {
		std::fs::write(&path, now).unwrap();
		return None;
	}
	let Ok(stored) = std::fs::read_to_string(&path) else {
		return Some(format!(
			"GET {route} has no snapshot ({name}). If the page is meant to be, make it: {UPDATE}"
		));
	};
	(stored != now).then(|| {
		format!(
			"GET {route} changed ({name}):\n{}\n  Meant? {UPDATE}",
			first_difference(&stored, now)
		)
	})
}

/// The files of routes that are gone: removed on update, a failure otherwise.
fn leftovers(files: &BTreeSet<String>, update: bool) -> Vec<String> {
	let mut wrong = Vec::new();
	for entry in std::fs::read_dir(snapshot_dir()).unwrap() {
		let entry = entry.unwrap();
		let name = entry.file_name().into_string().unwrap();
		// `actions/` holds the replies of `action_snapshots`.
		if files.contains(&name) || entry.path().is_dir() {
			continue;
		}
		if update {
			std::fs::remove_file(snapshot_dir().join(&name)).unwrap();
		} else {
			wrong.push(format!("{name} is of no page any more: {UPDATE}"));
		}
	}
	wrong
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_every_page_says_what_it_said(db: PgPool) {
	let walk = walk(db).await;
	let pages = walk.pages().await;
	assert!(pages.len() > 150, "only {} pages found", pages.len());
	assert_listed_routes_are_pages(&pages);
	let update = std::env::var("PODKIT_SNAPSHOTS").is_ok_and(|v| v == "update");
	std::fs::create_dir_all(snapshot_dir()).unwrap();
	let mut files = BTreeSet::new();
	let mut wrong = Vec::new();
	for route in &pages {
		let name = if route == SHELL {
			"_shell.html".to_owned()
		} else {
			file_of(route)
		};
		assert!(files.insert(name.clone()), "two routes write {name}");
		match walk.render(route).await {
			Ok(now) => wrong.extend(check(&name, route, &now, update)),
			Err(e) => wrong.push(e),
		}
	}
	wrong.extend(leftovers(&files, update));
	assert!(
		wrong.is_empty(),
		"{} of {} pages:\n\n{}",
		wrong.len(),
		pages.len(),
		wrong.join("\n\n")
	);
	println!("{} pages", pages.len());
}
