//! Pools, Auto and lent servers through the pages: the create forms, the environment's pool,
//! the grants on a server's page and what the resource pages say about how they were placed.

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_login,
};
use crate::tests::dbs::{database_id, local_server};
use crate::tests::{PgPool, app, call, db_test, user_with_team};

struct Team {
	token: String,
	cookie: String,
	id: i64,
	project: i64,
	environment: i64,
	server: i64,
}

struct World {
	db: PgPool,
	app: Router,
	alice: Team,
	bob: Team,
}

/// The team's local server as a healthy 8 GB machine named `<name>-box`, so Auto can pick it.
async fn ready(db: &PgPool, server: i64, name: &str) {
	let hardware = proto::Hardware {
		cpu: proto::Cpu {
			model: "test".to_owned(),
			threads: 8,
		},
		memory: proto::Memory {
			total_mb: 8192,
			available_mb: 8192,
		},
		disks: vec![],
		gpus: vec![],
		cdi: proto::Cdi::default(),
	};
	sqlx::query(
		"UPDATE servers SET name = $2, health = 'healthy', health_since = NOW(), last_seen_at = NOW(),
			hardware = $3 WHERE id = $1",
	)
	.bind(server)
	.bind(format!("{name}-box"))
	.bind(sqlx::types::Json(hardware))
	.execute(db)
	.await
	.unwrap();
}

async fn team(app: &Router, db: &PgPool, name: &str) -> Team {
	let (token, id) = user_with_team(app, name).await;
	let cookie = ui_login(app, name).await;
	let (s, project) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{id}/projects"),
		Some(&token),
		Some(json!({ "name": "Shop", "slug": "shop" })),
	)
	.await;
	assert!(s.is_success(), "create project: {s}");
	let project = project["id"].as_i64().unwrap();
	let (_, envs) = call(
		app,
		"GET",
		&format!("/api/v1/teams/{id}/projects/{project}/environments"),
		Some(&token),
		None,
	)
	.await;
	let server = local_server(db, id).await;
	ready(db, server, name).await;
	Team {
		token,
		cookie,
		id,
		project,
		environment: envs[0]["id"].as_i64().unwrap(),
		server,
	}
}

impl World {
	async fn new(db: &PgPool) -> Self {
		let app = app(db.clone()).await;
		let alice = team(&app, db, "alice").await;
		let bob = team(&app, db, "bob").await;
		Self {
			db: db.clone(),
			app,
			alice,
			bob,
		}
	}

	async fn get(&self, team: &Team, uri: &str) -> String {
		let (s, _, body) = get_html(&self.app, uri, Some(&team.cookie)).await;
		assert_eq!(s, StatusCode::OK, "{uri}");
		body
	}

	/// A Datastar action: answers 200, the outcome is in the stream.
	async fn post(&self, team: &Team, uri: &str, signals: &Value) -> String {
		let (s, _, body) = post_signals(&self.app, uri, Some(&team.cookie), signals).await;
		assert_eq!(s, StatusCode::OK, "{uri}");
		body
	}

	fn project(team: &Team) -> String {
		format!("/teams/{}/projects/{}", team.id, team.project)
	}

	async fn set_pool(&self, team: &Team, servers: &[i64]) -> String {
		let mut signals = json!({ "_pool_error": "", "_pool_busy": false });
		for server in servers {
			signals[format!("pool_{server}")] = json!(true);
		}
		self.post(
			team,
			&format!(
				"{}/environments/{}/servers",
				Self::project(team),
				team.environment
			),
			&signals,
		)
		.await
	}

	async fn pool(&self, team: &Team) -> Vec<i64> {
		let (s, pool) = call(
			&self.app,
			"GET",
			&format!(
				"/api/v1/teams/{}/projects/{}/environments/{}/servers",
				team.id, team.project, team.environment
			),
			Some(&team.token),
			None,
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{pool}");
		pool.as_array()
			.unwrap()
			.iter()
			.map(|s| s["id"].as_i64().unwrap())
			.collect()
	}

	async fn create_database(&self, team: &Team, name: &str, server: &str) -> String {
		self.post(
			team,
			&format!("{}/databases", Self::project(team)),
			&json!({
				"name": name, "engine": "postgres", "version": "", "server_id": server,
				"public_port": "", "memory_limit_mb": "", "cpu_limit": "",
				"environment": team.environment.to_string(),
			}),
		)
		.await
	}

	async fn create_app(&self, team: &Team, slug: &str, server: &str) -> String {
		self.post(
			team,
			&format!("{}/apps", Self::project(team)),
			&json!({
				"name": slug, "slug": slug, "server_id": server, "source": "image",
				"environment": team.environment.to_string(), "image": "traefik/whoami:v1.10",
				"registry_username": "", "registry_password": "", "container_port": "80",
				"memory_limit_mb": "", "cpu_limit": "",
			}),
		)
		.await
	}

	async fn server_of(&self, table: &'static str, name: &str) -> i64 {
		sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT server_id FROM {table} WHERE name = $1"
		)))
		.bind(name)
		.fetch_one(&self.db)
		.await
		.unwrap()
	}

	async fn settings(&self, team: &Team, slug: &str) -> String {
		let id: i64 = sqlx::query_scalar("SELECT id FROM applications WHERE slug = $1")
			.bind(slug)
			.fetch_one(&self.db)
			.await
			.unwrap();
		format!("{}/apps/{id}/settings", Self::project(team))
	}

	fn grants_url(owner: &Team, server: i64) -> String {
		format!("/teams/{}/servers/{server}/grants", owner.id)
	}

	async fn lend(&self, server: i64, slug: &str) -> String {
		self.post(
			&self.alice,
			&Self::grants_url(&self.alice, server),
			&json!({ "grant_slug": slug }),
		)
		.await
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_database_form_places_with_auto_on_a_pool_server(db: PgPool) {
	let w = World::new(&db).await;
	let (a, new_page) = (
		&w.alice,
		format!("{}/databases/new", World::project(&w.alice)),
	);

	let without = w.get(a, &new_page).await;
	assert_contains(&without, &format!("value=\"{}\"", a.server));
	assert_not_contains(&without, "value=\"spread\"");

	let body = w.set_pool(a, &[a.server]).await;
	assert_contains(&body, "Servers saved.");
	let with = w.get(a, &new_page).await;
	assert_contains(&with, "value=\"spread\"");
	assert_contains(&with, "value=\"binpack\"");
	assert_contains(&with, "Auto: spread across");
	assert_contains(&with, "Auto: fill servers one by one");

	let body = w.create_database(a, "orders", "spread").await;
	assert_contains(&body, "window.location.assign");
	assert_eq!(w.server_of("databases", "orders").await, a.server);

	let id = database_id(&db, "orders").await;
	let page = w
		.get(a, &format!("{}/databases/{id}/settings", World::project(a)))
		.await;
	assert_contains(
		&page,
		"Placed by spread: alice-box: the least reserved of 1 fitting",
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_forms_refuse_auto_without_a_pool_with_the_core_sentence(db: PgPool) {
	let w = World::new(&db).await;
	let a = &w.alice;
	let body = w.create_database(a, "orders", "spread").await;
	assert_contains(&body, "The environment's pool has no servers.");
	assert_not_contains(&body, "window.location.assign");
	let body = w.create_app(a, "web", "binpack").await;
	assert_contains(&body, "The environment's pool has no servers.");
	assert_not_contains(&body, "Application created");
	let body = w.create_database(a, "orders", "fastest").await;
	assert_contains(&body, "Pick a server.");
	assert_eq!(crate::tests::count(&db, "databases").await, 0);
	assert_eq!(crate::tests::count(&db, "applications").await, 0);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn an_auto_placed_application_says_how_on_its_page_and_a_pinned_one_does_not(db: PgPool) {
	let w = World::new(&db).await;
	let a = &w.alice;
	w.set_pool(a, &[a.server]).await;

	let body = w.create_app(a, "auto", "binpack").await;
	assert_contains(&body, "Application created");
	w.create_app(a, "pinned", &a.server.to_string()).await;
	assert_eq!(w.server_of("applications", "auto").await, a.server);

	let auto = w.get(a, &w.settings(a, "auto").await).await;
	assert_contains(
		&auto,
		"Placed by binpack: alice-box: the fullest that still fits of 1 fitting",
	);
	let pinned = w.get(a, &w.settings(a, "pinned").await).await;
	assert_not_contains(&pinned, "Placed by");

	// The read-only page (a member who may not update) says it as well.
	user_with_team(&w.app, "carol").await;
	let (s, _) = call(
		&w.app,
		"POST",
		&format!("/api/v1/teams/{}/members", a.id),
		Some(&a.token),
		Some(json!({ "email": "carol@example.com", "role_id": 2 })),
	)
	.await;
	assert!(s.is_success(), "add member: {s}");
	let carol = ui_login(&w.app, "carol").await;
	let (s, _, body) = get_html(&w.app, &w.settings(a, "auto").await, Some(&carol)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Placed by binpack: alice-box");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_environment_page_saves_its_pool_and_says_what_a_pool_does(db: PgPool) {
	let w = World::new(&db).await;
	let (a, b) = (&w.alice, &w.bob);
	let environment = format!("{}?environment={}", World::project(a), a.environment);

	let page = w.get(a, &environment).await;
	assert_contains(&page, "Auto placement picks among these servers");
	assert_contains(&page, "256 MB and 0.25 core");
	assert_contains(&page, &format!("pool_{}", a.server));
	assert_not_contains(&page, &format!("pool_{}", b.server));

	let body = w.set_pool(a, &[a.server]).await;
	assert_contains(&body, "Servers saved.");
	assert_eq!(w.pool(a).await, vec![a.server]);

	let body = w.set_pool(a, &[b.server]).await;
	assert_contains(&body, "_pool_error");
	assert_contains(&body, "That no longer exists.");
	assert_eq!(
		w.pool(a).await,
		vec![a.server],
		"a refused save changes nothing"
	);

	let body = w.set_pool(a, &[]).await;
	assert_contains(&body, "Servers saved.");
	assert!(w.pool(a).await.is_empty());
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn lending_a_server_shows_it_to_the_other_team_without_actions_and_revoking_says_what_keeps_running(
	db: PgPool,
) {
	let w = World::new(&db).await;
	let (a, b) = (&w.alice, &w.bob);
	let detail = format!("/teams/{}/servers/{}", a.id, a.server);

	let page = w.get(a, &format!("{detail}/settings")).await;
	assert_contains(page_main(&page), "Lent to other teams");
	assert_contains(page_main(&page), "Not lent to any team.");

	let body = w.lend(a.server, "nobody-has-this-slug").await;
	assert_contains(&body, "_grant_error");
	assert_contains(&body, "No team has the slug");
	let body = w.lend(a.server, "alice").await;
	assert_contains(&body, "The server already belongs to this team.");

	let body = w.lend(a.server, "bob").await;
	assert_contains(&body, "Server lent.");
	assert_contains(&body, "bob");
	assert_contains(&body, "0 resources there");

	let list = w.get(b, &format!("/teams/{}/servers", b.id)).await;
	assert_contains(page_main(&list), "alice-box");
	assert_contains(page_main(&list), "Lent by alice");
	assert_not_contains(
		page_main(&list),
		&format!("/teams/{}/servers/{}", b.id, a.server),
	);
	let form = w
		.get(b, &format!("{}/databases/new", World::project(b)))
		.await;
	assert_contains(&form, "alice-box (lent by alice)");

	let body = w.create_database(b, "tenant", &a.server.to_string()).await;
	assert_contains(&body, "window.location.assign");
	assert_eq!(w.server_of("databases", "tenant").await, a.server);
	let page = w.get(a, &format!("{detail}/settings")).await;
	assert_contains(page_main(&page), "1 resource there");

	let revoke = format!("{}/{}/revoke", World::grants_url(a, a.server), b.id);
	let body = w.post(a, &revoke, &json!({})).await;
	assert_contains(
		&body,
		"1 applications, databases, models and stacks of bob keep running there; they can",
	);
	assert_contains(&body, "place anything new");
	assert_eq!(w.server_of("databases", "tenant").await, a.server);

	let list = w.get(b, &format!("/teams/{}/servers", b.id)).await;
	assert_not_contains(page_main(&list), "Lent by alice");
	let body = w.create_database(b, "second", &a.server.to_string()).await;
	assert_contains(&body, "That no longer exists.");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_stack_form_offers_auto_with_a_pool_and_places_with_it(db: PgPool) {
	let w = World::new(&db).await;
	let a = &w.alice;
	let new_page = format!(
		"{}/stacks/new?environment={}",
		World::project(a),
		a.environment
	);
	assert_not_contains(&w.get(a, &new_page).await, "value=\"binpack\"");
	w.set_pool(a, &[a.server]).await;
	assert_contains(&w.get(a, &new_page).await, "value=\"binpack\"");

	let body = w
		.post(
			a,
			&format!("{}/stacks", World::project(a)),
			&json!({
				"name": "web", "server": "binpack",
				"compose": "services:\n  web:\n    image: nginx:1.27\n",
				"envText": "", "deploy": false, "registry_id": "",
				"environment": a.environment.to_string(),
			}),
		)
		.await;
	assert_contains(&body, "window.location.assign");
	assert_eq!(w.server_of("stacks", "web").await, a.server);
}
