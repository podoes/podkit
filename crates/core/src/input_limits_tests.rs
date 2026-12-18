//! A name, a ref or a path that no column can hold (a NUL byte, 300 000 characters) is refused at
//! the request with `422` and the reason, and never reaches the database to fail there as `500`.

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::{call, db_test, server_id, state, user_with_team};

struct World {
	app: Router,
	token: String,
	team: i64,
	server: i64,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let app = crate::routes::routes(state(db.clone())).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let server = server_id(&db, team).await;
		Self {
			app,
			token,
			team,
			server,
		}
	}

	async fn send(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
		let uri = format!("/api/v1/teams/{}{path}", self.team);
		call(&self.app, method, &uri, Some(&self.token), Some(body)).await
	}

	fn app_body(&self, name: &str, git_ref: &str, dockerfile: &str) -> Value {
		json!({
			"name": name, "slug": "shop", "server_id": self.server,
			"repo_url": "https://github.com/acme/shop", "git_ref": git_ref,
			"dockerfile_path": dockerfile, "container_port": 8080,
		})
	}

	fn stack_body(&self, name: &str) -> Value {
		json!({
			"name": name, "server_id": self.server, "env": {},
			"compose_yaml": "services:\n  web:\n    image: ghcr.io/acme/web:1\n",
		})
	}
}

#[track_caller]
fn refused(sent: &(StatusCode, Value), reason: &str, what: &str) {
	assert_eq!(
		(sent.0, sent.1["error"].as_str()),
		(StatusCode::UNPROCESSABLE_ENTITY, Some(reason)),
		"{what}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_nul_byte_or_an_over_long_value_is_422_on_every_create_and_update(db: PgPool) {
	let w = World::new(db.clone()).await;
	let nul = "a\u{0}b";
	let long = "x".repeat(300_000);
	let name_nul = "Name must not contain control characters.";
	let name_long = "Name must be 1 to 60 characters.";

	refused(
		&w.send("POST", "/projects", json!({ "name": nul, "slug": "nul" }))
			.await,
		name_nul,
		"project name",
	);
	let (s, project) = w
		.send("POST", "/projects", json!({ "name": "web", "slug": "web" }))
		.await;
	assert!(s.is_success(), "{project}");
	let project = project["id"].as_i64().unwrap();
	let at = |rest: &str| format!("/projects/{project}{rest}");

	refused(
		&w.send(
			"POST",
			&at("/environments"),
			json!({ "name": nul, "slug": "qa" }),
		)
		.await,
		name_nul,
		"environment name on create",
	);
	let (s, env) = w
		.send(
			"POST",
			&at("/environments"),
			json!({ "name": "qa", "slug": "qa" }),
		)
		.await;
	assert!(s.is_success(), "{env}");
	let env = env["id"].as_i64().unwrap();
	for (name, reason) in [(nul, name_nul), (long.as_str(), name_long)] {
		refused(
			&w.send(
				"PATCH",
				&at(&format!("/environments/{env}")),
				json!({ "name": name, "slug": "qa" }),
			)
			.await,
			reason,
			"environment name on update",
		);
	}

	for (what, name, git_ref, dockerfile, reason) in [
		("application name", nul, "main", "Dockerfile", name_nul),
		(
			"application git_ref NUL",
			"shop",
			nul,
			"Dockerfile",
			"git_ref must not contain control characters.",
		),
		(
			"application git_ref long",
			"shop",
			long.as_str(),
			"Dockerfile",
			"git_ref must be 1 to 255 characters.",
		),
		(
			"application dockerfile_path NUL",
			"shop",
			"main",
			nul,
			"dockerfile_path must not contain control characters.",
		),
		(
			"application dockerfile_path long",
			"shop",
			"main",
			long.as_str(),
			"dockerfile_path must be 1 to 255 characters.",
		),
	] {
		refused(
			&w.send(
				"POST",
				&at("/applications"),
				w.app_body(name, git_ref, dockerfile),
			)
			.await,
			reason,
			what,
		);
	}
	let (s, created) = w
		.send(
			"POST",
			&at("/applications"),
			w.app_body("shop", "main", "Dockerfile"),
		)
		.await;
	assert!(s.is_success(), "{created}");
	let application = created["id"].as_i64().unwrap();
	for (what, git_ref, dockerfile, reason) in [
		(
			"application update git_ref",
			nul,
			"Dockerfile",
			"git_ref must not contain control characters.",
		),
		(
			"application update dockerfile_path",
			"main",
			long.as_str(),
			"dockerfile_path must be 1 to 255 characters.",
		),
	] {
		refused(
			&w.send(
				"PATCH",
				&at(&format!("/applications/{application}")),
				w.app_body("shop", git_ref, dockerfile),
			)
			.await,
			reason,
			what,
		);
	}
	refused(
		&w.send(
			"PATCH",
			&at(&format!("/applications/{application}")),
			w.app_body(nul, "main", "Dockerfile"),
		)
		.await,
		name_nul,
		"application update name",
	);

	refused(
		&w.send("POST", &at("/stacks"), w.stack_body(nul)).await,
		"name must not contain control characters.",
		"stack name",
	);
	let (s, stack) = w.send("POST", &at("/stacks"), w.stack_body("blog")).await;
	assert_eq!(s, StatusCode::CREATED, "{stack}");
	refused(
		&w.send(
			"PATCH",
			&at(&format!("/stacks/{}", stack["id"])),
			json!({ "name": nul }),
		)
		.await,
		"name must not contain control characters.",
		"stack rename",
	);
}

/// The names of teams, servers, networks and databases refuse a NUL byte and a control
/// character like every other name, instead of failing in the insert as a 500 (#401).
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_nul_byte_in_a_team_server_network_or_database_name_is_422(db: PgPool) {
	let w = World::new(db.clone()).await;
	let nul = "a\u{0}b";
	let name_nul = "Name must not contain control characters.";

	let sent = call(
		&w.app,
		"POST",
		"/api/v1/teams",
		Some(&w.token),
		Some(json!({ "name": nul, "slug": "nul-team" })),
	)
	.await;
	refused(&sent, name_nul, "team name");

	refused(
		&w.send(
			"POST",
			"/servers",
			json!({
				"name": nul, "hostname": "198.51.100.9", "ssh_user": "root", "generate_key": true,
			}),
		)
		.await,
		name_nul,
		"server name",
	);
	refused(
		&w.send(
			"POST",
			&format!("/servers/{}/networks", w.server),
			json!({ "name": nul }),
		)
		.await,
		name_nul,
		"network name",
	);
	let (s, project) = w
		.send("POST", "/projects", json!({ "name": "web", "slug": "web" }))
		.await;
	assert!(s.is_success(), "{project}");
	refused(
		&w.send(
			"POST",
			&format!("/projects/{}/databases", project["id"]),
			json!({ "name": nul, "engine": "postgres", "server_id": w.server }),
		)
		.await,
		"name must not contain control characters.",
		"database name",
	);
}

#[test]
fn text_accepts_what_a_column_holds_and_names_what_it_refuses() {
	use crate::validate::text;
	assert!(text("Name", "a", 60).is_ok());
	assert!(text("Name", &"é".repeat(60), 60).is_ok());
	for (value, reason) in [
		("", "Name must be 1 to 60 characters."),
		("tab\there", "Name must not contain control characters."),
		("a\nb", "Name must not contain control characters."),
		("a\u{0}b", "Name must not contain control characters."),
	] {
		let e = text("Name", value, 60).unwrap_err();
		assert_eq!(e.to_string(), reason, "{value:?}");
	}
	assert_eq!(
		text("Name", &"é".repeat(61), 60).unwrap_err().to_string(),
		"Name must be 1 to 60 characters."
	);
}
