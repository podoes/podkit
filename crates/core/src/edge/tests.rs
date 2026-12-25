//! Edge-served applications: who may be one, what the edge is told, what the application's own
//! server is told, and what moves are refused.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::ids::{ApplicationId, ServerId, TeamId};
use crate::state::AppState;
use crate::tests::{call, seed_key, state, user_with_team};

struct World {
	state: AppState,
	app: Router,
	token: String,
	team: i64,
	project: i64,
	environment: i64,
	backend: i64,
	edge: i64,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let mut state = state(db);
		let mut config = (*state.config).clone();
		config.acme_email = Some("ops@example.com".to_owned());
		state.config = Arc::new(config);
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let project = project["id"].as_i64().unwrap();
		let (_, envs) = call(
			&app,
			"GET",
			&format!("/api/v1/teams/{team}/projects/{project}/environments"),
			Some(&token),
			None,
		)
		.await;
		let mut w = Self {
			environment: envs[0]["id"].as_i64().unwrap(),
			state,
			app,
			token,
			team,
			project,
			backend: 0,
			edge: 0,
		};
		w.backend = w.server("backend").await;
		w.edge = w.server("edge").await;
		w
	}

	async fn server(&self, name: &str) -> i64 {
		let id = crypto::generate_id();
		let key = seed_key(&self.state.db, self.team, &format!("{name} key")).await;
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
				is_local, status, agent_version, health, health_since, last_seen_at)
			VALUES ($1, $2, $3, CASE WHEN $3::TEXT = 'backend' THEN '203.0.113.7' ELSE $3 || '.test' END, 'root', $4, '/run/podman.sock', FALSE, 'active',
				'0.0.9', 'healthy', NOW(), NOW())",
		)
		.bind(id)
		.bind(self.team)
		.bind(name)
		.bind(key)
		.execute(&self.state.db)
		.await
		.unwrap();
		id
	}

	async fn give_address(&self, server: i64, address: &str) {
		crate::servers::health::save_settings(
			&self.state.db,
			ServerId(server),
			Some(address.parse().unwrap()),
			180,
		)
		.await
		.unwrap();
	}

	fn base(&self) -> String {
		format!("/api/v1/teams/{}/projects/{}", self.team, self.project)
	}

	async fn create_app(&self, slug: &str, server: i64) -> i64 {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("{}/applications", self.base()),
			Some(&self.token),
			Some(json!({
				"name": slug, "slug": slug, "server_id": server, "environment_id": self.environment,
				"image": "traefik/whoami:v1.10", "container_port": 80,
			})),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn add_domain(&self, app: i64, host: &str) {
		sqlx::query(
			"INSERT INTO custom_domains (id, application_id, hostname) VALUES ($1, $2, $3)",
		)
		.bind(crypto::generate_id())
		.bind(app)
		.bind(host)
		.execute(&self.state.db)
		.await
		.unwrap();
	}

	async fn set_edge(&self, app: i64, edge: Option<i64>) -> (StatusCode, Value) {
		call(
			&self.app,
			"PUT",
			&format!("{}/applications/{app}/edge", self.base()),
			Some(&self.token),
			Some(json!({ "server_id": edge })),
		)
		.await
	}

	/// A stub agent for `server` that keeps every table it is sent.
	fn agent_that_keeps_tables(&self, server: i64) -> Arc<Mutex<Vec<Value>>> {
		let kept = Arc::new(Mutex::new(Vec::new()));
		let socket = tempfile::tempdir().unwrap().keep().join("agent.sock");
		let sink = Arc::clone(&kept);
		let router = Router::new().route(
			"/v1/ingress/remote-routes",
			axum::routing::put(move |axum::Json(body): axum::Json<Value>| {
				let sink = Arc::clone(&sink);
				async move {
					sink.lock().unwrap().push(body);
					StatusCode::NO_CONTENT
				}
			}),
		);
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		self.state.agents.route_to(ServerId(server), socket);
		kept
	}

	async fn application(&self, id: i64) -> crate::applications::Application {
		crate::applications::find_by_id(&self.state.db, ApplicationId(id))
			.await
			.unwrap()
			.unwrap()
	}
}

fn error(body: &Value) -> &str {
	body["error"].as_str().unwrap_or_default()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_the_servers_of_the_application_and_of_the_domains_must_be_ones_that_can_do_it(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;

	let (s, refused) = w.set_edge(app, Some(w.edge)).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{refused}");
	assert_eq!(
		error(&refused),
		"backend has no private address, so edge cannot reach it. Give it one on its page, or serve the application from its own server."
	);

	w.give_address(w.backend, "10.0.0.7").await;
	let tables = w.agent_that_keeps_tables(w.edge);
	let (s, set) = w.set_edge(app, Some(w.edge)).await;
	assert_eq!(s, StatusCode::OK, "{set}");
	assert_eq!(
		set,
		json!({ "server_id": w.backend, "edge_server_id": w.edge })
	);
	assert_eq!(tables.lock().unwrap().len(), 1, "the edge is told at once");

	let (s, own) = w.set_edge(app, Some(w.backend)).await;
	assert_eq!(s, StatusCode::OK, "{own}");
	assert_eq!(
		own["edge_server_id"],
		Value::Null,
		"its own server is no edge"
	);

	sqlx::query("UPDATE servers SET status = 'unreachable' WHERE id = $1")
		.bind(w.edge)
		.execute(&w.state.db)
		.await
		.unwrap();
	let (s, down) = w.set_edge(app, Some(w.edge)).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{down}");
	assert_eq!(
		error(&down),
		"edge is not active, so it cannot answer for the application."
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_the_table_names_the_custom_domains_and_the_private_backend_and_clearing_empties_it(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.add_domain(app, "shop.example.com").await;
	w.give_address(w.backend, "10.0.0.7").await;
	let tables = w.agent_that_keeps_tables(w.edge);

	let (s, set) = w.set_edge(app, Some(w.edge)).await;
	assert_eq!(s, StatusCode::OK, "{set}");
	let sent = tables.lock().unwrap().last().cloned().unwrap();
	let route = &sent["routes"][0];
	assert_eq!(route["service"], format!("app-{app}"));
	assert_eq!(route["backend"], "10.0.0.7:8480");
	assert_eq!(route["health_path"], "/");
	assert_eq!(route["routing"]["https_hosts"], json!(["shop.example.com"]));
	assert_eq!(route["routing"].get("http_hosts"), Some(&json!([])));
	assert_eq!(sent["routes"].as_array().unwrap().len(), 1);

	let before = tables.lock().unwrap().len();
	crate::edge::sweep(&w.state).await;
	assert_eq!(
		tables.lock().unwrap().len(),
		before + 1,
		"the sweep repeats the push so a lost one heals"
	);
	assert_eq!(
		tables.lock().unwrap().last().unwrap()["routes"][0]["backend"],
		"10.0.0.7:8480"
	);

	let (s, cleared) = w.set_edge(app, None).await;
	assert_eq!(s, StatusCode::OK, "{cleared}");
	let sent = tables.lock().unwrap().last().cloned().unwrap();
	assert_eq!(sent["routes"], json!([]), "the old edge drops the route");
	let (s, shown) = call(
		&w.app,
		"GET",
		&format!("{}/applications/{app}/edge", w.base()),
		Some(&w.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(shown["edge_server_id"], Value::Null);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_the_applications_own_server_answers_only_the_edge_on_its_private_entrypoint(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.add_domain(app, "shop.example.com").await;
	w.give_address(w.backend, "10.0.0.7").await;
	let server = crate::servers::find(&w.state.db, ServerId(w.backend))
		.await
		.unwrap()
		.unwrap();

	let local = crate::deployments::run::current_spec(&w.state, &w.application(app).await)
		.await
		.unwrap();
	let routing = local.routing.unwrap();
	assert_eq!(routing.https_hosts, ["shop.example.com"]);
	assert!(routing.edge_hosts.is_empty());
	assert_eq!(local.ingress.private, None);
	assert_eq!(
		crate::edge::private_entry(&w.state.db, &server)
			.await
			.unwrap(),
		None
	);

	w.agent_that_keeps_tables(w.edge);
	let (s, _) = w.set_edge(app, Some(w.edge)).await;
	assert_eq!(s, StatusCode::OK);
	let spec = crate::deployments::run::current_spec(&w.state, &w.application(app).await)
		.await
		.unwrap();
	let routing = spec.routing.unwrap();
	assert_eq!(routing.http_hosts, ["shop.203-0-113-7.sslip.io"]);
	assert!(
		routing.https_hosts.is_empty() && routing.dns_hosts.is_empty() && routing.paths.is_empty()
	);
	assert_eq!(routing.edge_hosts, ["shop.example.com"]);
	assert_eq!(
		spec.ingress.private,
		Some(proto::PrivateEntry {
			host_ip: "10.0.0.7".to_owned(),
			port: proto::PRIVATE_ENTRY_PORT,
		})
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_a_server_without_a_private_address_cannot_take_an_edge_served_application(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.give_address(w.backend, "10.0.0.7").await;
	w.agent_that_keeps_tables(w.edge);
	assert_eq!(w.set_edge(app, Some(w.edge)).await.0, StatusCode::OK);

	let elsewhere = ServerId(w.server("elsewhere").await);
	let to = crate::servers::find(&w.state.db, elsewhere)
		.await
		.unwrap()
		.unwrap();
	let application = w.application(app).await;
	let refused = crate::edge::check_move(&w.state, &application, &to)
		.await
		.unwrap_err();
	assert_eq!(
		refused.to_string(),
		"elsewhere has no private address, so edge cannot reach it. Give it one on its page, or serve the application from its own server."
	);
	w.give_address(elsewhere.0, "10.0.0.9").await;
	crate::edge::check_move(&w.state, &application, &to)
		.await
		.unwrap();
	let edge = crate::servers::find(&w.state.db, ServerId(w.edge))
		.await
		.unwrap()
		.unwrap();
	crate::edge::check_move(&w.state, &application, &edge)
		.await
		.expect("moving to the edge itself needs nothing");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_a_server_that_holds_routes_is_told_to_drop_them_even_when_no_application_names_it(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.add_domain(app, "shop.example.com").await;
	w.give_address(w.backend, "10.0.0.7").await;
	let tables = w.agent_that_keeps_tables(w.edge);
	assert_eq!(w.set_edge(app, Some(w.edge)).await.0, StatusCode::OK);
	let held = |w: &World| {
		let id = w.edge;
		let db = w.state.db.clone();
		async move {
			sqlx::query_scalar::<_, bool>("SELECT remote_routes_pushed FROM servers WHERE id = $1")
				.bind(id)
				.fetch_one(&db)
				.await
				.unwrap()
		}
	};
	assert!(held(&w).await, "the edge holds a route");

	sqlx::query("UPDATE applications SET edge_server_id = NULL WHERE id = $1")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();
	crate::edge::sweep(&w.state).await;
	assert_eq!(
		tables.lock().unwrap().last().unwrap()["routes"],
		json!([]),
		"nothing names the edge any more, and it is still told"
	);
	assert!(
		!held(&w).await,
		"once the empty table landed it is left alone"
	);
	let sent = tables.lock().unwrap().len();
	crate::edge::sweep(&w.state).await;
	assert_eq!(tables.lock().unwrap().len(), sent);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_deleting_an_edge_served_application_drops_its_route_at_once(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.add_domain(app, "shop.example.com").await;
	w.give_address(w.backend, "10.0.0.7").await;
	let tables = w.agent_that_keeps_tables(w.edge);
	assert_eq!(w.set_edge(app, Some(w.edge)).await.0, StatusCode::OK);
	assert_eq!(
		tables.lock().unwrap().last().unwrap()["routes"]
			.as_array()
			.unwrap()
			.len(),
		1
	);

	let (s, _) = call(
		&w.app,
		"DELETE",
		&format!("{}/applications/{app}", w.base()),
		Some(&w.token),
		None,
	)
	.await;
	assert!(s.is_success(), "{s}");
	assert_eq!(tables.lock().unwrap().last().unwrap()["routes"], json!([]));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_the_domains_help_points_dns_at_the_edge(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.give_address(w.backend, "10.0.0.7").await;
	sqlx::query("UPDATE servers SET hostname = '203.0.113.50' WHERE id = $1")
		.bind(w.edge)
		.execute(&w.state.db)
		.await
		.unwrap();
	let user = crate::ids::UserId(crate::tests::user_id(&w.state.db, "alice").await);
	let host = || async {
		crate::domains::service::list(
			&w.state.db,
			user,
			TeamId(w.team),
			crate::ids::ProjectId(w.project),
			ApplicationId(app),
		)
		.await
		.unwrap()
		.server_host
	};
	assert_eq!(host().await, "203.0.113.7");
	w.agent_that_keeps_tables(w.edge);
	assert_eq!(w.set_edge(app, Some(w.edge)).await.0, StatusCode::OK);
	assert_eq!(host().await, "203.0.113.50");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_after_a_failover_the_edge_routes_to_the_new_server(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.add_domain(app, "shop.example.com").await;
	w.give_address(w.backend, "10.0.0.7").await;
	let new = w.server("new").await;
	w.give_address(new, "10.0.0.8").await;
	let tables = w.agent_that_keeps_tables(w.edge);
	let (s, set) = w.set_edge(app, Some(w.edge)).await;
	assert_eq!(s, StatusCode::OK, "{set}");
	assert_eq!(
		tables.lock().unwrap().last().unwrap()["routes"][0]["backend"],
		"10.0.0.7:8480"
	);

	// What a failover's move does to the application, then the next sweep.
	let switched = crate::moves::switch(
		&w.state.db,
		crate::ids::MoveId(0),
		ApplicationId(app),
		ServerId(w.backend),
		ServerId(new),
	)
	.await
	.unwrap();
	assert!(switched);
	crate::edge::sweep(&w.state).await;
	let sent = tables.lock().unwrap().last().cloned().unwrap();
	assert_eq!(sent["routes"][0]["backend"], "10.0.0.8:8480");
	assert_eq!(sent["routes"].as_array().unwrap().len(), 1);
}

/// The proxy of a host replaces its whole table, so the table is the same whichever of the
/// host's rows is asked for.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn an_edge_host_with_two_rows_routes_the_applications_of_both(db: PgPool) {
	let w = World::new(db).await;
	w.give_address(w.backend, "10.0.0.5").await;
	let twin = w.server("edge-twin").await;
	sqlx::query(
		"UPDATE servers SET hostname = (SELECT hostname FROM servers WHERE id = $1) WHERE id = $2",
	)
	.bind(w.edge)
	.bind(twin)
	.execute(&w.state.db)
	.await
	.unwrap();
	let app = w.create_app("shop", w.backend).await;
	w.add_domain(app, "shop.example.com").await;
	sqlx::query("UPDATE applications SET edge_server_id = $2 WHERE id = $1")
		.bind(app)
		.bind(twin)
		.execute(&w.state.db)
		.await
		.unwrap();
	let edge = crate::servers::find(&w.state.db, ServerId(w.edge))
		.await
		.unwrap()
		.unwrap();
	let table = super::table(&w.state, &edge).await.unwrap();
	let routed: Vec<String> = table.routes.iter().map(|r| r.service.clone()).collect();
	assert_eq!(routed, [format!("app-{app}")]);
}

/// Two teams' rows of one host share its proxy: a push from either sets up the same private
/// listener, or each team's would take the other's away.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn edge_two_teams_on_one_host_keep_its_private_entrypoint(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.backend).await;
	w.give_address(w.backend, "10.0.0.7").await;
	w.agent_that_keeps_tables(w.edge);
	assert_eq!(w.set_edge(app, Some(w.edge)).await.0, StatusCode::OK);
	let (_, bobs) = user_with_team(&w.app, "bob").await;
	let key = seed_key(&w.state.db, bobs, "bob key").await;
	let other = crypto::generate_id();
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id,
			podman_socket_path, is_local, status)
		VALUES ($1, $2, 'shared', '203.0.113.7', 'root', $3, '/run/podman.sock', FALSE, 'active')",
	)
	.bind(other)
	.bind(bobs)
	.bind(key)
	.execute(&w.state.db)
	.await
	.unwrap();

	let entry = async |id| {
		let server = crate::servers::find(&w.state.db, ServerId(id))
			.await
			.unwrap()
			.unwrap();
		crate::edge::private_entry(&w.state.db, &server)
			.await
			.unwrap()
	};
	let hers = entry(w.backend).await;
	assert!(hers.is_some());
	assert_eq!(entry(other).await, hers);
}
