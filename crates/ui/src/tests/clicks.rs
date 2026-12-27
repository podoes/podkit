//! Every menu item, everything that opens a dialog and every button in those dialogs, clicked
//! in a real browser on every page: the net under a control that is drawn right and does
//! nothing. What it renders says nothing about that, so no test of the HTML can see it.
//!
//! `clicks.js` does the clicking. It needs a Chromium; `CHADCN_BROWSER` names another one.

use std::net::SocketAddr;

use chadcn_look::{Page, find};
use serde::Deserialize;
use sqlx::PgPool;

use crate::tests::page_snapshots::walk;

#[derive(Deserialize)]
struct Slice {
	left: usize,
	dead: Vec<String>,
	clicked: Vec<String>,
}

/// Clicks through `pages` and returns how many controls were clicked and what is wrong.
fn click_through(origin: &str, cookie: &str, pages: &[String]) -> (usize, Vec<String>) {
	let mut browser = Page::open(&find(None).unwrap()).unwrap();
	browser.viewport(1440, 900, None).unwrap();
	browser
		.set_cookie(origin, &cookie.parse().unwrap())
		.unwrap();
	let mut clicked = 0;
	let mut wrong = Vec::new();
	for page in pages {
		browser.goto(&format!("{origin}{page}")).unwrap();
		browser.eval(include_str!("clicks.js")).unwrap();
		loop {
			let slice = match browser.eval("clicks.run()") {
				Ok(slice) => serde_json::from_value::<Slice>(slice).unwrap(),
				Err(e) => {
					wrong.push(format!("{page}: {e}"));
					break;
				}
			};
			clicked += slice.clicked.len();
			wrong.extend(slice.dead.iter().map(|d| format!("{page}: {d}")));
			if slice.left == 0 {
				break;
			}
		}
	}
	(clicked, wrong)
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_menu_item_and_dialog_button_does_something(db: PgPool) {
	let walk = walk(db.clone()).await;
	let mut pages = walk.addresses().await;
	// The one seeded application that runs: only it can be promoted.
	pages.push("/teams/1/projects/1/apps/4".to_owned());
	assert!(pages.len() > 100, "only {} pages found", pages.len());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("http://{}", listener.local_addr().unwrap());
	let service = walk
		.app
		.clone()
		.into_make_service_with_connect_info::<SocketAddr>();
	let server = tokio::spawn(async move { axum::serve(listener, service).await });

	let (at, owner) = (origin.clone(), walk.owner.clone());
	let (clicked, mut wrong) =
		tokio::task::spawn_blocking(move || click_through(&at, &owner, &pages))
			.await
			.unwrap();
	server.abort();
	wrong.sort();
	wrong.dedup();
	assert!(
		wrong.is_empty(),
		"{} of {clicked} clicks:\n{}",
		wrong.len(),
		wrong.join("\n")
	);
	assert!(clicked > 300, "only {clicked} controls clicked");
	println!("{clicked} controls clicked");
}
