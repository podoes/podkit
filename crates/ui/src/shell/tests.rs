//! Tests of the frame every team page sits in: the sidebar, the header's trail, the
//! command palette's search, the settings pages and the flash message.
//!
//! Old tests of pages that now render inside the shell are kept where they were (each
//! page's own module); these cover what the shell itself adds.

use axum::Router;
use axum::http::{StatusCode, header};
use serde_json::json;
use tower::ServiceExt;

use crate::testing::{
	HOST, assert_contains, assert_not_contains, get_html, page_main, post_signals, send, ui_login,
	ui_session,
};
use crate::tests::{PgPool, app, call, db_test, team_name, user_id, user_with_team};

const MEMBER: i64 = 2;

async fn project(app: &Router, token: &str, team: i64, slug: &str, name: &str) -> i64 {
	let (s, body) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(token),
		Some(json!({ "name": name, "slug": slug })),
	)
	.await;
	assert!(s.is_success(), "create project {slug}: {s} {body}");
	body["id"].as_i64().unwrap()
}

async fn register(app: &Router, name: &str) {
	let creds = json!({
		"name": name, "email": format!("{name}@example.com"), "password": "correct horse battery",
	});
	let (s, _) = call(app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
	assert!(s.is_success());
}

/// alice owns a team; bob joins it as a plain member. (alice cookie, bob cookie, team)
async fn team_with_member(app: &Router) -> (String, String, i64) {
	let (alice, team) = ui_session(app, "alice").await;
	register(app, "bob").await;
	let (s, _, _) = post_signals(
		app,
		&format!("/teams/{team}/members"),
		Some(&alice),
		&json!({ "email": "bob@example.com", "newrole": MEMBER.to_string() }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	(alice, ui_login(app, "bob").await, team)
}

/// The trail under the header, if the page has one.
fn trail(html: &str) -> Option<&str> {
	html.contains("aria-label=\"Breadcrumb\"")
		.then(|| section(html, "<nav aria-label=\"Breadcrumb\"", "</nav>"))
}

/// The markup of the first element whose opening tag holds `marker`, up to the next `close`.
fn section<'a>(html: &'a str, marker: &str, close: &str) -> &'a str {
	let rest = &html[html.find(marker).unwrap_or_else(|| panic!("no {marker}"))..];
	&rest[..rest
		.find(close)
		.unwrap_or_else(|| panic!("{marker} never closes"))]
}

fn sidebar(html: &str) -> &str {
	section(html, "<div id=\"side\"", "<div class=\"cn-shell-main\">")
}

fn tab_bar(html: &str) -> &str {
	section(html, "<nav class=\"ui-tabbar\"", "</nav>")
}

fn label(text: &str) -> String {
	format!("<span class=\"cn-nav-text\">{text}</span>")
}

fn tab_label(text: &str) -> String {
	format!("<span class=\"ui-nav-label\">{text}</span>")
}

fn tab_current(href: &str) -> String {
	format!("href=\"{href}\" class=\"ui-nav-link\" aria-current=\"page\"")
}

fn current(href: &str) -> String {
	format!("href=\"{href}\" aria-current=\"page\" class=\"cn-nav-link\"")
}

/// The text of the SSE patch a search answers with.
async fn search(app: &Router, cookie: &str, team: i64, q: &str) -> (StatusCode, String) {
	let (s, _, body) = send(
		app,
		"GET",
		&format!("/teams/{team}/search?q={q}"),
		Some(cookie),
		None,
		None,
	)
	.await;
	(s, body)
}

fn flash_cookie(h: &axum::http::HeaderMap) -> Option<String> {
	h.get_all(header::SET_COOKIE)
		.iter()
		.filter_map(|v| v.to_str().ok())
		.find(|c| c.starts_with("flash=") && !c.starts_with("flash=;"))
		.map(str::to_owned)
}

// --- the frame ------------------------------------------------------------------------

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_team_page_renders_inside_the_shell(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, team) = ui_session(&app, "alice").await;
	for path in [
		format!("/teams/{team}/projects"),
		format!("/teams/{team}/servers"),
		format!("/teams/{team}/infrastructure"),
		format!("/teams/{team}/infrastructure/networks"),
		format!("/teams/{team}/infrastructure/setup"),
		format!("/teams/{team}/models"),
		format!("/teams/{team}/models/catalog"),
		format!("/teams/{team}/models/settings"),
		format!("/teams/{team}/backup-targets"),
		format!("/teams/{team}/members"),
		format!("/teams/{team}/settings"),
		format!("/teams/{team}/settings/registration"),
		format!("/teams/{team}/settings/appearance"),
		format!("/teams/{team}/logs"),
	] {
		let (s, _, body) = get_html(&app, &path, Some(&cookie)).await;
		assert_eq!(s, StatusCode::OK, "{path}");
		for marker in [
			"class=\"cn-shell ui-shell\"",
			"class=\"cn-sidebar ui-sidebar ui-vt-chrome\"",
			"<nav class=\"ui-tabbar\" aria-label=\"Tabs\">",
			"id=\"palette\"",
			"<main id=\"main\"",
			"<link rel=\"expect\" href=\"#main\" blocking=\"render\">",
			"/static/side.js",
			"id=\"side-poll\"",
		] {
			assert!(body.contains(marker), "{path}: missing {marker}");
		}
	}
	// A page without a team (sign-in) stays bare.
	let (_, _, login) = get_html(&app, "/login", None).await;
	assert_not_contains(&login, "ui-sidebar");
	assert_not_contains(&login, "id=\"palette\"");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_sidebar_lists_the_places_and_marks_the_current_one(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, team) = ui_session(&app, "alice").await;

	let (_, _, body) = get_html(&app, &format!("/teams/{team}/servers"), Some(&cookie)).await;
	let side = sidebar(&body);
	for place in [
		"Projects",
		"Servers",
		"Models",
		"Templates",
		"Sandboxes",
		"Monitoring",
		"Logs",
		"Uptime",
		"Scheduled jobs",
	] {
		assert_contains(side, &label(place));
	}
	// The servers' own pages are tabs on those pages, and the settings pages have their own
	// sidebar.
	for page in [
		"Overview",
		"Networks",
		"General",
		"Members",
		"Keys",
		"Registries",
		"Appearance",
	] {
		assert_not_contains(side, &label(page));
	}
	let here = current(&format!("/teams/{team}/servers"));
	assert_eq!(side.matches("aria-current=\"page\"").count(), 1, "{side}");
	assert_contains(side, &here);
	assert_contains(
		tab_bar(&body),
		&tab_current(&format!("/teams/{team}/servers")),
	);
	// The account menu has the teams, the theme choice and sign out.
	let menu = section(side, "id=\"side-user-menu\"", "</form></div></div>");
	assert_contains(menu, &format!("href=\"/teams/{team}/account\""));
	assert_contains(menu, "name=\"theme\" value=\"dark\"");
	assert_contains(side, "action=\"/logout\"");
	assert_contains(side, &format!("href=\"/teams/{team}/sandboxes\""));
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_settings_page_has_the_settings_sidebar_and_marks_itself(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, team) = ui_session(&app, "alice").await;
	let settings = format!("/teams/{team}/settings");
	for (path, group, page) in [
		(settings.clone(), "Team", "General"),
		(format!("/teams/{team}/members"), "Team", "Members"),
		(format!("{settings}/registration"), "Team", "Registration"),
		(
			format!("/teams/{team}/models/settings"),
			"Connections",
			"Hugging Face token",
		),
		(format!("/teams/{team}/keys"), "Connections", "Keys"),
		(format!("/teams/{team}/security"), "This podkit", "Security"),
		(format!("/teams/{team}/account"), "You", "Profile"),
		(
			format!("/teams/{team}/cloudflare"),
			"Connections",
			"Cloudflare",
		),
		(format!("{settings}/appearance"), "You", "Appearance"),
	] {
		let (s, _, body) = get_html(&app, &path, Some(&cookie)).await;
		assert_eq!(s, StatusCode::OK, "{path}");
		let side = sidebar(&body);
		assert_contains(side, "aria-label=\"Settings sections\"");
		assert_contains(side, "Back to podkit");
		// The one current page of the list, in the one open group.
		let list = section(side, "aria-label=\"Settings sections\"", "cn-sidebar-foot");
		assert_eq!(list.matches("aria-current=\"page\"").count(), 1, "{path}");
		let open = section(
			list,
			"open class=\"cn-nav-folder ui-place-group\"",
			"</details>",
		);
		assert_contains(open, &label(group));
		assert_contains(
			open,
			&format!(
				"aria-current=\"page\" class=\"cn-nav-link\">{}",
				label(page)
			),
		);
		assert_eq!(
			list.matches("open class=\"cn-nav-folder ui-place-group\"")
				.count(),
			1
		);
		assert_contains(tab_bar(&body), &tab_current(&settings));
		// On a phone the same list is the strip under the header.
		let strip = section(&body, "<nav class=\"ui-placenav\"", "</nav>");
		assert_contains(strip, &format!("aria-current=\"true\">{group}</a>"));
		assert_contains(strip, &format!("aria-current=\"page\">{page}</a>"));
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_tab_bar_has_five_places_and_the_drawer_reaches_the_rest(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, team) = ui_session(&app, "alice").await;
	let (_, _, body) = get_html(&app, &format!("/teams/{team}/uptime"), Some(&cookie)).await;
	let bar = tab_bar(&body);
	let order: Vec<usize> = ["Projects", "Servers", "Models", "Monitoring", "Settings"]
		.iter()
		.map(|t| {
			bar.find(&tab_label(t))
				.unwrap_or_else(|| panic!("no {t} tab: {bar}"))
		})
		.collect();
	assert!(order.is_sorted(), "{bar}");
	assert_eq!(bar.matches("class=\"ui-nav-link\"").count(), 5, "{bar}");
	assert_eq!(bar.matches("aria-current=\"page\"").count(), 1, "{bar}");
	// Templates and Sandboxes have no tab: the header's menu button opens the sidebar, which
	// has every place, and the account menu with the teams.
	assert_contains(
		&body,
		"aria-label=\"Menu\" class=\"cn-button cn-button-square cn-button-secondary cn-shell-open\" popovertarget=\"side\"",
	);
	assert_contains(&body, "<div id=\"side\" popover");
	for place in ["Templates", "Sandboxes"] {
		assert_contains(sidebar(&body), &label(place));
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_link_the_role_may_not_use_is_not_rendered(db: PgPool) {
	let app = app(db.clone()).await;
	let (_, team) = ui_session(&app, "alice").await;
	register(&app, "carol").await;
	let carol = user_id(&db, "carol").await;
	// A role that reads projects and nothing else.
	crate::tests::join_as_project_reader(&db, team, carol, 9001).await;
	let cookie = ui_login(&app, "carol").await;

	let (s, _, body) = get_html(&app, &format!("/teams/{team}/projects"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(sidebar(&body), &label("Projects"));
	assert_contains(sidebar(&body), &label("Templates"));
	for hidden in [
		"Servers", "Overview", "Networks", "Models", "Uptime", "Logs",
	] {
		assert_not_contains(&body, &label(hidden));
	}
	// The palette offers no action the role may not take either.
	for hidden in ["Create project", "Add server", "Add S3 destination"] {
		assert_not_contains(&body, hidden);
	}
	assert_not_contains(&body, "aria-label=\"New project\"");

	let (_, _, body) = get_html(&app, &format!("/teams/{team}/settings"), Some(&cookie)).await;
	for hidden in [
		"Members",
		"Keys",
		"Registries",
		"Git providers",
		"DNS providers",
		"S3 destinations",
		"Security",
		"Hugging Face token",
		"Import",
	] {
		assert_not_contains(&body, &label(hidden));
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_server_card_counts_the_servers_and_their_memory_for_server_readers_only(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, team) = ui_session(&app, "alice").await;
	// The local server answered with Podman 5.4.0, rootless; a second one does not answer.
	sqlx::query(
		"UPDATE servers SET status = 'active', podman_version = '5.4.0', podman_rootless = TRUE \
		 WHERE team_id = $1",
	)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status) \
		 VALUES ($1, $2, 'gone', 'localhost', '/run/podman.sock', TRUE, 'unreachable')",
	)
	.bind(podkit_core::ids::ServerId::generate().0)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();

	// Only the connected server's sample counts, and only a fresh one.
	sqlx::query(
		"INSERT INTO server_metrics (server_id, at, rollup, mem_used, mem_total, disk_used, disk_total, net_rx, net_tx)
		 SELECT id, now(), FALSE, 3221225472, 8589934592, 0, 0, 0, 0 FROM servers WHERE team_id = $1",
	)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();

	let (s, _, body) = get_html(&app, &format!("/teams/{team}/projects"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(
		&body,
		&format!("<a class=\"ui-agent-card\" href=\"/teams/{team}/servers\""),
	);
	assert_contains(&body, "<span class=\"ui-agent-mem\">3 GB of 8 GB</span>");
	assert_contains(&body, "max=\"8589934592\" value=\"3221225472\"");
	assert_contains(&body, "Podman 5.4.0 · rootless");
	assert_contains(&body, "1 of 2 servers connected");
	assert_contains(&body, "class=\"ui-dot ui-dot-warning\"");
	// The card sits in the foot, above the account menu.
	let foot = &body[body.find("ui-chrome-foot").unwrap()..];
	assert!(foot.find("ui-agent-card").unwrap() < foot.find("side-user-menu").unwrap());

	// Someone who may not read servers gets no card.
	register(&app, "carol").await;
	let carol = user_id(&db, "carol").await;
	crate::tests::join_as_project_reader(&db, team, carol, 9001).await;
	let carol = ui_login(&app, "carol").await;
	let (_, _, body) = get_html(&app, &format!("/teams/{team}/projects"), Some(&carol)).await;
	assert_not_contains(&body, "ui-agent-card");
	assert_not_contains(&body, "servers connected");
}

// --- breadcrumbs and switchers --------------------------------------------------------

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_trail_shows_only_below_what_the_sidebar_already_says(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let cookie = ui_login(&app, "alice").await;
	let api = project(&app, &token, team, "api", "api").await;
	project(&app, &token, team, "web", "web").await;
	let (s, staging) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{api}/environments"),
		Some(&token),
		Some(json!({ "name": "staging", "slug": "staging" })),
	)
	.await;
	assert!(s.is_success(), "{staging}");
	let server = crate::tests::server_id(&db, team).await;
	let t = format!("/teams/{team}");
	let base = format!("{t}/projects/{api}");

	// Top-level pages, the project's own page and settings name themselves.
	for path in [
		format!("{t}/projects"),
		format!("{t}/servers"),
		base.clone(),
		format!("{base}/staging"),
		format!("{t}/settings"),
		format!("{t}/members"),
	] {
		let (s, _, body) = get_html(&app, &path, Some(&cookie)).await;
		assert_eq!(s, StatusCode::OK, "{path}");
		assert!(trail(&body).is_none(), "{path}");
	}
	// Every project is still one click away, and the environment too, from the project page.
	let (_, _, body) = get_html(&app, &base, Some(&cookie)).await;
	assert_contains(
		sidebar(&body),
		&format!("class=\"ui-side-letter\" href=\"{base}\""),
	);
	assert_contains(&body, &format!("href=\"{base}/staging\""));

	// A page inside the project says where it is, each step a link.
	let (s, _, body) = get_html(&app, &format!("{base}/apps/new"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	let steps = trail(&body).expect("a trail");
	for (href, name) in [
		(format!("{t}/projects"), "Projects"),
		(base.clone(), "api"),
		(format!("{base}/production"), "production"),
	] {
		assert_contains(
			steps,
			&format!("href=\"{href}\" class=\"ui-crumb-link\">{name}</a>"),
		);
	}
	// A server's page leads back to the list.
	let (s, _, body) = get_html(&app, &format!("{t}/servers/{server}"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	let steps = trail(&body).expect("a way back");
	assert_contains(steps, &format!("href=\"{t}/servers\""));
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn an_unknown_path_is_the_404_page_for_a_browser_and_bare_for_the_api(db: PgPool) {
	let app = app(db.clone()).await;
	let (s, _, body) = get_html(&app, "/no-such-page", None).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	assert_contains(&body, "<h1");
	assert_contains(&body, "Not found");
	let (s, _, body) = get_html(&app, "/api/v1/no-such", None).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	assert!(body.is_empty(), "{body}");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn another_teams_project_gets_the_404_page_and_is_listed_nowhere(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice_token, alice_team) = user_with_team(&app, "alice").await;
	let (bob_token, bob_team) = user_with_team(&app, "bob").await;
	let theirs = project(&app, &bob_token, bob_team, "secret-plan", "secret-plan").await;
	let mine = project(&app, &alice_token, alice_team, "mine", "mine").await;
	let alice = ui_login(&app, "alice").await;

	// Through her own team's path and through his.
	for team in [alice_team, bob_team] {
		let (s, _, body) = get_html(
			&app,
			&format!("/teams/{team}/projects/{theirs}"),
			Some(&alice),
		)
		.await;
		assert_eq!(s, StatusCode::NOT_FOUND, "team {team}");
		assert_not_contains(&body, "secret-plan");
		assert!(trail(&body).is_none());
	}
	// Her own project page does not list his projects anywhere.
	let (_, _, body) = get_html(
		&app,
		&format!("/teams/{alice_team}/projects/{mine}"),
		Some(&alice),
	)
	.await;
	assert_not_contains(&body, "secret-plan");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_team_switcher_lists_the_users_teams_only(db: PgPool) {
	let app = app(db.clone()).await;
	let (_, alice_team) = user_with_team(&app, "alice").await;
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let alice = ui_login(&app, "alice").await;

	let (_, _, body) = get_html(&app, &format!("/teams/{alice_team}/projects"), Some(&alice)).await;
	assert_contains(
		&body,
		&format!("href=\"/teams/{alice_team}/projects\" class=\"cn-menu-item\""),
	);
	assert_not_contains(&body, &format!("/teams/{bob_team}/"));
	assert_contains(&body, "href=\"/teams/new\"");
}

// --- command palette ------------------------------------------------------------------

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn search_finds_the_callers_resources_and_never_another_teams(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice_token, alice_team) = user_with_team(&app, "alice").await;
	let (bob_token, bob_team) = user_with_team(&app, "bob").await;
	let mine = project(&app, &alice_token, alice_team, "orbit-web", "orbit-web").await;
	project(&app, &bob_token, bob_team, "orbit-bobs", "orbit-bobs").await;
	crate::tests::seed_app_and_database(&db, alice_team, mine).await;
	let alice = ui_login(&app, "alice").await;

	let (s, body) = search(&app, &alice, alice_team, "orbit").await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "<b>orbit</b>-web");
	assert_contains(&body, "Project");
	assert_contains(&body, "id=\"palette-list\"");
	assert_not_contains(&body, "orbit-bobs");

	let (_, body) = search(&app, &alice, alice_team, "STORE").await;
	assert_contains(&body, "<b>Store</b>front");
	assert_contains(&body, "Deploy <b>Store</b>front");
	assert_contains(&body, "Application · orbit-web · production");
	assert_contains(
		&body,
		&format!("/teams/{alice_team}/projects/{mine}/apps/5001"),
	);

	// Asking through Bob's team is the 404 page, whatever the query.
	let (s, body) = search(&app, &alice, bob_team, "orbit").await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	assert_not_contains(&body, "orbit-bobs");
	// And without a session there is nothing at all.
	let (s, h, _) = send(
		&app,
		"GET",
		&format!("/teams/{alice_team}/search?q=orbit"),
		None,
		None,
		None,
	)
	.await;
	assert_eq!(s, StatusCode::SEE_OTHER);
	assert!(h[header::LOCATION].to_str().unwrap().starts_with("/login"));
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn search_results_escape_markup_in_names(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let id = project(&app, &token, team, "xss", "<script>alert(1)</script>").await;
	let cookie = ui_login(&app, "alice").await;

	let (s, body) = search(&app, &cookie, team, "script").await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "&lt;<b>script</b>&gt;alert(1)&lt;/script&gt;");
	assert_not_contains(&body, "<script>alert");

	// The query is echoed in the empty state, and escaped there too.
	let (_, body) = search(
		&app,
		&cookie,
		team,
		"%3Cimg%20src%3Dx%20onerror%3Dalert(1)%3E",
	)
	.await;
	assert_contains(&body, "No results for");
	assert_not_contains(&body, "<img");
	assert_contains(&body, "&lt;img");

	// And the project page's header, which also names it.
	let (_, _, page) = get_html(&app, &format!("/teams/{team}/projects/{id}"), Some(&cookie)).await;
	assert_not_contains(&page, "<script>alert(1)</script>");
	assert_contains(&page, "&lt;script&gt;alert(1)&lt;/script&gt;");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn search_offers_pages_and_actions_the_role_may_use(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, bob, team) = team_with_member(&app).await;

	let (_, body) = search(&app, &alice, team, "").await;
	for text in [
		"Create project",
		"Add server",
		"Add S3 destination",
		"Members",
		"S3 destinations",
	] {
		assert_contains(&body, text);
	}
	let (_, body) = search(&app, &alice, team, "serv").await;
	assert_contains(&body, "<b>Serv</b>ers");
	assert_contains(&body, "Add <b>serv</b>er");
	assert_not_contains(&body, "Members");
	let (_, body) = search(&app, &alice, team, "zzzz-nothing").await;
	assert_contains(&body, "No results for");

	// A plain member reads everything but creates nothing.
	let (s, body) = search(&app, &bob, team, "").await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Projects");
	for hidden in ["Create project", "Add server", "Add S3 destination"] {
		assert_not_contains(&body, hidden);
	}
	assert_contains(&body, "Create team");
}

// --- settings -------------------------------------------------------------------------

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_owner_renames_the_team_and_sees_a_message_once(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let page = format!("/teams/{team}/settings");

	let (s, _, body) = get_html(&app, &page, Some(&alice)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(page_main(&body), "Team name");
	assert_contains(page_main(&body), "data-bind:name");
	assert_contains(sidebar(&body), "Settings sections");
	assert_contains(&body, "name: 'alice'");

	let (s, h, reply) = post_signals(
		&app,
		&page,
		Some(&alice),
		&json!({ "name": "  Orbit Labs  " }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&reply, &format!("window.location.assign('{page}')"));
	let flash = flash_cookie(&h).expect("a flash cookie");
	assert!(flash.contains("HttpOnly"), "{flash}");
	let flash_pair = flash.split(';').next().unwrap();

	// The next page shows it as a toast, with the new name, and drops the cookie.
	let with_flash = format!("{alice}; {flash_pair}");
	let (s, h, body) = get_html(&app, &page, Some(&with_flash)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "data-ui=\"toast\"");
	assert_contains(&body, "Team renamed to Orbit Labs.");
	// (`js_string` writes the space as an escape.)
	assert_contains(&body, "name: 'Orbit\\u0020Labs'");
	assert!(
		h.get_all(header::SET_COOKIE).iter().any(|v| {
			let v = v.to_str().unwrap();
			v.starts_with("flash=;") && v.contains("Max-Age=0")
		}),
		"{h:?}"
	);
	// Without the cookie there is no message.
	let (_, h, body) = get_html(&app, &page, Some(&alice)).await;
	assert_not_contains(&body, "data-ui=\"toast\"");
	assert!(h.get_all(header::SET_COOKIE).iter().next().is_none());

	assert_eq!(team_name(&db, team).await, "Orbit Labs");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_bad_name_is_reported_inline_and_nothing_changes(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let page = format!("/teams/{team}/settings");

	for bad in ["", "   ", &"x".repeat(61)] {
		let (s, h, body) = post_signals(&app, &page, Some(&alice), &json!({ "name": bad })).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "Name must be 1 to 60 characters.");
		assert!(flash_cookie(&h).is_none(), "no flash on failure");
	}
	assert_eq!(team_name(&db, team).await, "alice");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_member_sees_no_rename_form_and_a_forged_post_is_refused(db: PgPool) {
	let app = app(db.clone()).await;
	let (_, bob, team) = team_with_member(&app).await;
	let page = format!("/teams/{team}/settings");

	let (s, _, body) = get_html(&app, &page, Some(&bob)).await;
	assert_eq!(s, StatusCode::OK);
	assert_not_contains(page_main(&body), "data-bind:name");
	assert_contains(
		page_main(&body),
		"Only people who can update the team may rename it.",
	);

	let (s, h, body) = post_signals(&app, &page, Some(&bob), &json!({ "name": "Mine now" })).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "You don't have permission to do that.");
	assert!(flash_cookie(&h).is_none());
	assert_eq!(team_name(&db, team).await, "alice");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn another_teams_settings_are_the_404_page_and_cannot_be_changed(db: PgPool) {
	let app = app(db.clone()).await;
	let (_, alice_team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	let theirs = format!("/teams/{alice_team}/settings");

	for path in [
		theirs.clone(),
		format!("{theirs}/registration"),
		format!("{theirs}/appearance"),
	] {
		let (s, _, body) = get_html(&app, &path, Some(&bob)).await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
		assert_not_contains(&body, "alice");
	}
	let (_, _, body) =
		post_signals(&app, &theirs, Some(&bob), &json!({ "name": "Hijacked" })).await;
	assert_not_contains(&body, "window.location");
	assert_eq!(team_name(&db, alice_team).await, "alice");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_cross_origin_rename_is_refused(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let body = json!({ "name": "Evil" }).to_string();
	let (s, _, _) = send(
		&app,
		"POST",
		&format!("/teams/{team}/settings"),
		Some(&alice),
		Some(&body),
		Some("http://evil.example"),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(team_name(&db, team).await, "alice");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_wrong_upload_limit_is_reported_in_its_own_form(db: PgPool) {
	let app = crate::tests::app_with_registration(db, podkit_core::state::Registration::Open).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let path = format!("/teams/{team}/settings/registration/uploads");
	for (mb, error) in [("a lot", "whole number of MB"), ("500", "")] {
		let (s, _, body) =
			post_signals(&app, &path, Some(&alice), &json!({ "uploadmb": mb })).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "_uploads_error");
		assert_contains(&body, error);
		assert_not_contains(&body, "\"_error\"");
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_registration_page_shows_the_instance_policy_read_only(db: PgPool) {
	let app =
		crate::tests::app_with_registration(db.clone(), podkit_core::state::Registration::Open)
			.await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{team}/settings/registration"),
		Some(&alice),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	// The sign-ups card has no controls; the one control on the page is the administrator's
	// switch for private networks, below it.
	let (signups, outbound) = main.split_once("Requests to private networks").unwrap();
	assert_contains(signups, "Open");
	assert_contains(signups, "The sign-up page is open right now.");
	assert_contains(signups, "REGISTRATION=open");
	assert_not_contains(signups, "<form");
	assert_not_contains(signups, "<input");
	// Alice is the first account, so the instance's administrator: she can switch it. An open
	// instance does not allow private networks by default.
	assert_contains(outbound, "Blocked");
	assert_contains(outbound, "id=\"outbound-private\"");
	assert_contains(outbound, "Allow requests to private network addresses");
	assert_contains(outbound, "169.254.169.254");

	// Somebody else sees the state and no switch.
	let (bob, bob_team) = ui_session(&app, "bob").await;
	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{bob_team}/settings/registration"),
		Some(&bob),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	assert_contains(
		main,
		"Only the administrator of this podkit instance can change it.",
	);
	assert_not_contains(main, "<form");
	assert_not_contains(main, "<input");
}

fn backup_form(target: i64) -> serde_json::Value {
	json!({
		"cp_target": target.to_string(), "cp_container": "podkit-database-1", "cp_user": "postgres",
		"cp_database": "podkit", "cp_schedule": "0 3 * * *", "cp_keep": "3",
	})
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_instance_backup_is_offered_to_the_administrator_only(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{team}/settings/registration"),
		Some(&alice),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	assert_contains(main, "Backup of podkit itself");
	assert_contains(main, "id=\"cp-backup-settings\"");
	assert_contains(main, "AGE_SECRET_KEY");
	// The card for the history waits for a first save, but its place on the page is there for
	// the save to patch.
	assert_contains(main, "id=\"cp-backup-history\"");
	assert_not_contains(main, "Backups of podkit");

	let (bob, bob_team) = ui_session(&app, "bob").await;
	let (_, _, body) = get_html(
		&app,
		&format!("/teams/{bob_team}/settings/registration"),
		Some(&bob),
	)
	.await;
	assert_not_contains(page_main(&body), "Backup of podkit itself");
	let target = crate::tests::dbs::add_backup_target(&db, 900, bob_team, "offsite").await;
	let (_, _, body) = post_signals(
		&app,
		&format!("/teams/{bob_team}/settings/registration/backup"),
		Some(&bob),
		&backup_form(target),
	)
	.await;
	assert_contains(&body, "_error");
	assert_eq!(
		crate::tests::count(&db, "control_plane_backup_settings").await,
		0,
		"the second account is not the instance administrator"
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_administrator_saves_the_instance_backup_and_starts_one(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let target = crate::tests::dbs::add_backup_target(&db, 900, team, "offsite").await;
	let path = format!("/teams/{team}/settings/registration/backup");

	let mut bad = backup_form(target);
	bad["cp_schedule"] = json!("every night");
	let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
	assert_contains(&body, "invalid schedule");
	let mut bad = backup_form(target);
	bad["cp_container"] = json!("db; reboot");
	let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
	assert_contains(&body, "That container isn't valid.");
	assert_eq!(
		crate::tests::count(&db, "control_plane_backup_settings").await,
		0
	);

	let (s, _, body) = post_signals(&app, &path, Some(&alice), &backup_form(target)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "id=\"cp-backup-history\"");
	assert_contains(&body, "Back up now");
	assert_eq!(
		crate::tests::count(&db, "control_plane_backup_settings").await,
		1
	);

	let (s, _, body) = post_signals(&app, &format!("{path}/run"), Some(&alice), &json!({})).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Queued");
	assert_eq!(crate::tests::count(&db, "control_plane_backups").await, 1);

	let (_, _, body) = get_html(
		&app,
		&format!("/teams/{team}/settings/registration"),
		Some(&alice),
	)
	.await;
	let main = page_main(&body);
	assert_contains(main, "podkit-database-1");
	assert_contains(main, "Next run:");
	assert_contains(main, "id=\"cp-backup-table\"");
	assert_not_contains(main, "access_key");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_appearance_page_marks_the_chosen_theme(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let page = format!("/teams/{team}/settings/appearance");

	let (_, _, body) = get_html(&app, &page, Some(&format!("{alice}; theme=light"))).await;
	let main = page_main(&body);
	assert_contains(main, "name=\"theme\" value=\"light\" aria-pressed=\"true\"");
	assert_contains(main, "name=\"theme\" value=\"dark\" aria-pressed=\"false\"");
	assert_contains(&body, "<html lang=\"en\" class=\"light\">");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn creating_a_team_leaves_a_message_for_its_first_page(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, _) = ui_session(&app, "alice").await;
	let (s, h, body) = post_signals(
		&app,
		"/teams/new",
		Some(&cookie),
		&json!({ "name": "Second", "slug": "second" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "window.location.assign('/teams/");
	let flash = flash_cookie(&h).expect("a flash cookie");
	assert_contains(&flash, "Second");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_sidebar_cookie_renders_the_rail_and_a_toggle(db: PgPool) {
	let app = app(db.clone()).await;
	let (cookie, team) = ui_session(&app, "alice").await;
	let path = format!("/teams/{team}/projects");
	let (_, _, open) = get_html(&app, &path, Some(&cookie)).await;
	assert_contains(&open, "class=\"cn-shell ui-shell\"");
	assert_not_contains(&open, "cn-shell-rail\" data-signals");
	assert_contains(&open, "{_side: false}");
	assert_contains(&open, "data-side-toggle");
	assert_contains(&open, "aria-keyshortcuts=\"[\"");
	let (_, _, rail) = get_html(&app, &path, Some(&format!("{cookie}; sidebar=collapsed"))).await;
	assert_contains(&rail, "class=\"cn-shell ui-shell cn-shell-rail\"");
	assert_contains(&rail, "{_side: true}");
	assert_contains(&rail, "aria-label=\"Expand sidebar\"");
	// Every place has a tooltip for the rail, and the discard question is on the page.
	assert_contains(&rail, "id=\"nav-tip-0\"");
	// Any other value of the cookie is the open sidebar.
	let (_, _, junk) = get_html(&app, &path, Some(&format!("{cookie}; sidebar=nonsense"))).await;
	assert_contains(&junk, "class=\"cn-shell ui-shell\"");
}

// --- one sidebar per place ------------------------------------------------------------

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_project_and_an_application_list_what_is_in_them(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let cookie = ui_login(&app, "alice").await;
	let api = project(&app, &token, team, "api", "api").await;
	crate::tests::seed_app_and_database(&db, team, api).await;
	sqlx::query("UPDATE databases SET status = 'failed'")
		.execute(&db)
		.await
		.unwrap();
	let base = format!("/teams/{team}/projects/{api}");

	// The project's resources sit under its name, trouble marked in words.
	let (s, _, body) = get_html(&app, &base, Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	let side = sidebar(&body);
	assert_contains(
		side,
		&format!(
			"href=\"{base}\" aria-current=\"page\" class=\"cn-nav-link ui-side-project-name\""
		),
	);
	// The project is the one place marked: Projects is not marked beside it.
	assert_eq!(side.matches("aria-current=\"page\"").count(), 1, "{side}");
	let list = section(side, "aria-label=\"Resources in production\"", "</ul>");
	assert_contains(list, &label("Storefront"));
	assert_contains(list, "<span class=\"ui-side-word\">Failed</span>");
	assert_contains(side, "aria-label=\"api, something failed\"");

	// Inside the application the sidebar is the application's, with no tabs beside it.
	let app_url = format!("{base}/apps/5001");
	let (s, _, body) = get_html(&app, &format!("{app_url}/settings"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	let side = sidebar(&body);
	assert_contains(side, "aria-label=\"Application sections\"");
	assert_not_contains(side, "aria-label=\"Primary\"");
	assert_not_contains(page_main(&body), "class=\"cn-tabs\"");
	assert_contains(side, &format!("href=\"{app_url}\" class=\"cn-nav-link\""));
	assert_eq!(side.matches("aria-current=\"page\"").count(), 1, "{side}");
	let open = section(
		side,
		"open class=\"cn-nav-folder ui-place-group\"",
		"</details>",
	);
	assert_contains(
		open,
		&format!("href=\"{app_url}/settings\" aria-current=\"page\" class=\"cn-nav-link\""),
	);
	// What Network and Scale list are pages of their own.
	for page in [
		"domains",
		"networks",
		"edge",
		"access",
		"replicas",
		"canary",
		"availability",
		"models",
	] {
		assert_contains(side, &format!("href=\"{app_url}/{page}\""));
		let (s, _, body) = get_html(&app, &format!("{app_url}/{page}"), Some(&cookie)).await;
		assert_eq!(s, StatusCode::OK, "{page}");
		assert_contains(sidebar(&body), &current(&format!("{app_url}/{page}")));
	}
	// The landing page is Overview, not Deployments.
	let (_, _, landing) = get_html(&app, &app_url, Some(&cookie)).await;
	assert_contains(sidebar(&landing), &current(&app_url));
}

// --- the sidebar's own actions ------------------------------------------------------------

/// A form post, as the sidebar's name fields send it.
async fn post_form(app: &Router, uri: &str, cookie: &str, form: &str) -> (StatusCode, String) {
	let req = axum::http::Request::post(uri)
		.header(header::HOST, HOST)
		.header(header::ORIGIN, format!("http://{HOST}"))
		.header(header::COOKIE, cookie)
		.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
		.header("datastar-request", "true")
		.body(axum::body::Body::from(form.to_owned()))
		.unwrap();
	let resp = app.clone().oneshot(req).await.unwrap();
	let status = resp.status();
	let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
		.await
		.unwrap();
	(status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn favourites_and_folders_are_kept_and_another_teams_ids_are_refused(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let cookie = ui_login(&app, "alice").await;
	let api = project(&app, &token, team, "api", "api").await;
	crate::tests::seed_app_and_database(&db, team, api).await;
	let (bob_token, bob_team) = user_with_team(&app, "bob").await;
	let bob = ui_login(&app, "bob").await;
	let theirs = project(&app, &bob_token, bob_team, "theirs", "theirs").await;
	let side = format!("/teams/{team}/side");
	let query = format!("at=%2Fteams%2F{team}%2Fprojects");
	let fav = format!("{side}/favourite?ref=application:5001&on=true&{query}");
	let project_page = format!("/teams/{team}/projects/{api}");

	// A favourite is kept and drawn on the next page.
	let (s, _, body) = post_signals(&app, &fav, Some(&cookie), &json!({})).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "id=\"side-fav-application-5001\"");
	let (_, _, page) = get_html(&app, &project_page, Some(&cookie)).await;
	assert_contains(sidebar(&page), "id=\"side-fav-application-5001\"");

	// A new folder, then the application moved into it.
	let (s, body) = post_form(
		&app,
		&format!("{side}/folder?project={api}&{query}&p={api}"),
		&cookie,
		"name=Frontend",
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Frontend");
	let folder: i64 = sqlx::query_scalar("SELECT id FROM sidebar_folders WHERE name = 'Frontend'")
		.fetch_one(&db)
		.await
		.unwrap();
	let (_, _, body) = post_signals(
		&app,
		&format!("{side}/move?ref=application:5001&folder={folder}&{query}&p={api}"),
		Some(&cookie),
		&json!({}),
	)
	.await;
	assert_contains(&body, "Take out of Frontend");

	// Somebody else cannot reach her sidebar, and his ids are not hers.
	let count = "sidebar_resources";
	let before = crate::tests::count(&db, count).await;
	let (_, _, body) = post_signals(&app, &fav, Some(&bob), &json!({})).await;
	assert_not_contains(&body, "Storefront");
	let foreign = format!("/teams/{bob_team}/side/favourite?ref=application:5001&on=true");
	let (s, _, body) = post_signals(&app, &foreign, Some(&bob), &json!({})).await;
	assert_eq!(s, StatusCode::OK);
	assert_not_contains(&body, "Storefront");
	let (_, body) = post_form(
		&app,
		&format!("/teams/{bob_team}/side/folder?project={api}"),
		&bob,
		"name=Mine",
	)
	.await;
	assert_not_contains(&body, "Storefront");
	let (_, _, body) = post_signals(
		&app,
		&format!("/teams/{bob_team}/side/folder/{folder}?project={theirs}&op=delete"),
		Some(&bob),
		&json!({}),
	)
	.await;
	assert_not_contains(&body, "Storefront");
	assert_eq!(crate::tests::count(&db, count).await, before);
	assert_eq!(crate::tests::count(&db, "sidebar_folders").await, 1);

	// A form posted from another site is refused like every other change.
	let (s, _, _) = send(
		&app,
		"POST",
		&fav,
		Some(&cookie),
		Some("{}"),
		Some("http://evil.example"),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
}

// --- ids and scripts ------------------------------------------------------------------------

/// Every `id="…"` of a page.
fn page_ids(html: &str) -> Vec<&str> {
	html.match_indices(" id=\"")
		.filter_map(|(at, m)| {
			let rest = &html[at + m.len()..];
			rest.find('"').map(|end| &rest[..end])
		})
		.collect()
}

/// An id names one thing: `for`, `aria-labelledby`, `commandfor`, `popovertarget` and the anchors
/// of a skip link all find the first match, so a second one makes them point at the wrong element.
/// A team, project, environment, application and server, then the pages of each, one after
/// another (every page repeats the header, the sidebar and the dialogs of the shell).
#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn no_page_repeats_an_id(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let cookie = ui_login(&app, "alice").await;
	let api = project(&app, &token, team, "api", "api").await;
	let (s, staging) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{api}/environments"),
		Some(&token),
		Some(json!({ "name": "staging", "slug": "staging" })),
	)
	.await;
	assert!(s.is_success(), "{staging}");
	let server = crate::tests::server_id(&db, team).await;
	let (s, application) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{api}/applications"),
		Some(&token),
		Some(json!({
			"name": "web", "slug": "web", "server_id": server,
			"image": "docker.io/library/busybox", "container_port": 80,
		})),
	)
	.await;
	assert!(s.is_success(), "{application}");
	let application = application["id"].as_i64().unwrap();
	let (_, apps) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{team}/projects/{api}/applications"),
		Some(&token),
		None,
	)
	.await;
	let env = apps[0]["environment_id"].as_i64().unwrap();

	let t = format!("/teams/{team}");
	let p = format!("{t}/projects/{api}");
	let a = format!("{p}/apps/{application}");
	let mut pages = vec![
		format!("{t}/projects"),
		p.clone(),
		format!("{p}/staging"),
		format!("{p}/canvas"),
		format!("{p}/cron"),
		format!("{p}/cron/new?environment={env}&kind=exec&application={application}"),
		format!("{p}/cron/new?environment={env}&kind=container"),
		format!("{p}/mcp/new"),
		format!("{p}/shared-variables"),
		format!("{p}/apps/new?environment={env}"),
		format!("{p}/databases/new?environment={env}&engine=postgres"),
		format!("{p}/templates?environment={env}"),
		format!("{t}/templates"),
		format!("{t}/uptime"),
		format!("{t}/cron"),
		format!("{t}/servers"),
		format!("{t}/servers/{server}"),
		format!("{t}/servers/{server}/firewall"),
		format!("{t}/logs"),
		format!("{t}/security"),
		format!("{t}/models"),
		format!("{t}/members"),
		format!("{t}/registries"),
		format!("{t}/git-providers"),
		format!("{t}/backup-targets"),
		format!("{t}/keys"),
		format!("{t}/account"),
		format!("{t}/account/security"),
		format!("{t}/infrastructure"),
		format!("{t}/notifications"),
	];
	for tab in [
		"",
		"/settings",
		"/env",
		"/domains",
		"/deployments",
		"/logs",
		"/volumes",
		"/cron",
		"/models",
		"/availability",
		"/webhooks",
		"/advanced",
		"/build",
		"/security",
		"/monitoring",
		"/networks",
	] {
		pages.push(format!("{a}{tab}"));
	}
	for tab in [
		"",
		"/authentication",
		"/builds",
		"/usage",
		"/audit",
		"/notifications",
		"/tailscale",
		"/import",
		"/api-tokens",
		"/shared-variables",
		"/appearance",
		"/registration",
	] {
		pages.push(format!("{t}/settings{tab}"));
	}

	let mut missing = Vec::new();
	for path in &pages {
		let (s, _, body) = get_html(&app, path, Some(&cookie)).await;
		if s != StatusCode::OK {
			missing.push(format!("{s} {path}"));
			continue;
		}
		let mut ids = page_ids(&body);
		ids.sort_unstable();
		let repeated: Vec<&str> = ids
			.windows(2)
			.filter(|w| w[0] == w[1])
			.map(|w| w[0])
			.collect();
		assert!(repeated.is_empty(), "{path} repeats {repeated:?}");
		// The terminal and the passkey script belong to their own pages, not to every page.
		if !path.ends_with("/terminal") && !path.ends_with("/account/security") {
			assert_not_contains(&body, "terminal.js");
			assert_not_contains(&body, "passkey.js");
		}
	}
	assert!(
		missing.is_empty(),
		"pages that did not render: {missing:#?}"
	);
}

#[test]
fn the_id_scan_sees_each_id_and_only_ids() {
	let html = r##"<a id="one" data-id="x" href="#one"></a><div id="two" aria-labelledby="one"></div><svg><symbol id="one"/></svg>"##;
	assert_eq!(page_ids(html), ["one", "two", "one"]);
}
