//! The theme cookie and the static files every page asks for.

use axum::http::StatusCode;

use crate::testing::{assert_contains, assert_not_contains, get_html, send};
use crate::tests::{PgPool, app, db_test};

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_theme_cookie_sets_the_class_on_html_and_the_toggle_sets_the_cookie(db: PgPool) {
	let app = app(db).await;

	let (_, _, page) = get_html(&app, "/login", None).await;
	assert_contains(&page, "<html lang=\"en\">");
	assert_contains(&page, "content=\"dark light\"");

	for (theme, class) in [("dark", "dark"), ("light", "light")] {
		let with_theme = format!("theme={theme}");
		let (_, _, page) = get_html(&app, "/login", Some(&with_theme)).await;
		assert_contains(&page, &format!("<html lang=\"en\" class=\"{class}\">"));
		assert_contains(&page, &format!("content=\"{class}\""));
	}
	let (_, _, page) = get_html(&app, "/login", Some("theme=pink")).await;
	assert_contains(&page, "<html lang=\"en\">");

	let origin = format!("http://{}", crate::testing::HOST);
	let (s, h, _) = send(
		&app,
		"POST",
		"/theme",
		None,
		Some("theme=dark"),
		Some(&origin),
	)
	.await;
	assert_eq!(s, StatusCode::SEE_OTHER);
	assert_eq!(h["location"], "/");
	let set_cookie = h["set-cookie"].to_str().unwrap();
	assert!(set_cookie.starts_with("theme=dark"), "{set_cookie}");
	assert!(set_cookie.contains("Max-Age"), "{set_cookie}");

	let (s, _, _) = send(
		&app,
		"POST",
		"/theme",
		None,
		Some("theme=dark"),
		Some("http://evil.example"),
	)
	.await;
	assert_eq!(
		s,
		StatusCode::FORBIDDEN,
		"the origin guard covers the toggle"
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_page_gets_the_class_and_loads_only_same_origin_assets(db: PgPool) {
	let app = app(db).await;
	let (_, _, login) = get_html(&app, "/login", Some("theme=dark")).await;
	assert_contains(&login, "<html lang=\"en\" class=\"dark\">");
	for external in ["https://", "//cdn", "fonts.googleapis", "unpkg"] {
		assert_not_contains(&login, external);
	}
	assert_contains(&login, "rel=\"preload\"");
	assert_contains(&login, "/static/fonts/inter-latin-wght-normal.woff2");
	assert_contains(
		&login,
		"/static/fonts/jetbrains-mono-latin-wght-normal.woff2",
	);
	assert_contains(&login, "/static/fonts/sora-latin-wght-normal.woff2");
	assert_contains(&login, "/static/page.js");
	assert_contains(
		&login,
		"rel=\"icon\" type=\"image/svg+xml\" href=\"/static/favicon.svg?v=",
	);
	assert_contains(&login, "class=\"ui-brand-mark\"");
	assert_contains(&login, "id=\"toasts\"");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_static_assets_are_served_immutable(db: PgPool) {
	let app = app(db).await;
	for (path, kind) in [
		("/static/icons.svg", "image/svg+xml"),
		("/static/logos.svg", "image/svg+xml"),
		("/static/podkit.js", "text/javascript"),
		("/static/page.js", "text/javascript"),
		("/static/charts.js", "text/javascript"),
		("/static/chadcn.js", "text/javascript"),
		("/static/terminal.js", "text/javascript"),
		("/static/xterm.js", "text/javascript"),
		("/static/xterm-fit.js", "text/javascript"),
		("/static/xterm.css", "text/css"),
		("/static/fonts/inter-latin-wght-normal.woff2", "font/woff2"),
		(
			"/static/fonts/jetbrains-mono-latin-wght-normal.woff2",
			"font/woff2",
		),
		("/static/fonts/sora-latin-wght-normal.woff2", "font/woff2"),
		("/static/favicon.svg", "image/svg+xml"),
		("/static/favicon-32.png", "image/png"),
		("/static/apple-touch-icon.png", "image/png"),
	] {
		let resp = tower::ServiceExt::oneshot(
			app.clone(),
			axum::http::Request::get(path)
				.body(axum::body::Body::empty())
				.unwrap(),
		)
		.await
		.unwrap();
		let (s, h) = (resp.status(), resp.headers().clone());
		assert_eq!(s, StatusCode::OK, "{path}");
		assert!(
			h["content-type"].to_str().unwrap().starts_with(kind),
			"{path}"
		);
		assert!(
			h["cache-control"].to_str().unwrap().contains("immutable"),
			"{path}"
		);
	}
}
