//! Pools, placement and grants through the API: who may use which server, what Auto picks, and
//! what a revoked grant leaves behind.

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::ids::{ServerId, TeamId};
use crate::state::AppState;
use crate::tests::{call, seed_key, server_id, state, user_with_team};

struct Team {
	token: String,
	id: i64,
	project: i64,
	environment: i64,
}

struct World {
	state: AppState,
	app: Router,
	alice: Team,
	bob: Team,
}

async fn team(app: &Router, name: &str) -> Team {
	let (token, id) = user_with_team(app, name).await;
	let (s, project) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{id}/projects"),
		Some(&token),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	let project = project["id"].as_i64().unwrap();
	let (_, envs) = call(
		app,
		"GET",
		&format!("/api/v1/teams/{id}/projects/{project}/environments"),
		Some(&token),
		None,
	)
	.await;
	Team {
		environment: envs[0]["id"].as_i64().unwrap(),
		token,
		id,
		project,
	}
}

impl World {
	async fn new(db: PgPool) -> Self {
		let state = state(db);
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let alice = team(&app, "alice").await;
		let bob = team(&app, "bob").await;
		Self {
			state,
			app,
			alice,
			bob,
		}
	}

	/// A healthy remote server of `team` that has reported `memory_mb` of RAM and 8 threads.
	async fn server(&self, team: &Team, name: &str, memory_mb: u64) -> i64 {
		let id = crypto::generate_id();
		let key = seed_key(&self.state.db, team.id, &format!("{name} key")).await;
		let hardware = serde_json::to_value(proto::Hardware {
			cpu: proto::Cpu {
				model: "test".to_owned(),
				threads: 8,
			},
			memory: proto::Memory {
				total_mb: memory_mb,
				available_mb: memory_mb,
			},
			disks: vec![],
			gpus: vec![],
			cdi: proto::Cdi::default(),
		})
		.unwrap();
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
				is_local, status, agent_version, health, health_since, last_seen_at, hardware)
			VALUES ($1, $2, $3, '203.0.113.7', 'root', $4, '/run/podman.sock', FALSE, 'active',
				'0.0.9', 'healthy', NOW(), NOW(), $5)",
		)
		.bind(id)
		.bind(team.id)
		.bind(name)
		.bind(key)
		.bind(hardware)
		.execute(&self.state.db)
		.await
		.unwrap();
		id
	}

	fn base(team: &Team) -> String {
		format!("/api/v1/teams/{}", team.id)
	}

	async fn set_pool(
		&self,
		team: &Team,
		environment: i64,
		servers: &[i64],
	) -> (StatusCode, Value) {
		call(
			&self.app,
			"PUT",
			&format!(
				"{}/projects/{}/environments/{environment}/servers",
				Self::base(team),
				team.project
			),
			Some(&team.token),
			Some(json!({ "server_ids": servers })),
		)
		.await
	}

	async fn create_app(&self, team: &Team, slug: &str, place: Value) -> (StatusCode, Value) {
		let mut body = json!({
			"name": slug, "slug": slug, "environment_id": team.environment,
			"repo_url": "https://github.com/traefik/whoami", "git_ref": "master",
			"container_port": 80,
		});
		body.as_object_mut()
			.unwrap()
			.extend(place.as_object().unwrap().clone());
		call(
			&self.app,
			"POST",
			&format!(
				"{}/projects/{}/applications",
				Self::base(team),
				team.project
			),
			Some(&team.token),
			Some(body),
		)
		.await
	}

	async fn grant(&self, owner: &Team, server: i64, slug: &str) -> (StatusCode, Value) {
		call(
			&self.app,
			"POST",
			&format!("{}/servers/{server}/grants", Self::base(owner)),
			Some(&owner.token),
			Some(json!({ "team_slug": slug })),
		)
		.await
	}

	async fn create_database(&self, team: &Team, name: &str, place: Value) -> (StatusCode, Value) {
		let mut body = json!({
			"name": name, "engine": "postgres", "environment_id": team.environment,
		});
		body.as_object_mut()
			.unwrap()
			.extend(place.as_object().unwrap().clone());
		call(
			&self.app,
			"POST",
			&format!("{}/projects/{}/databases", Self::base(team), team.project),
			Some(&team.token),
			Some(body),
		)
		.await
	}

	async fn create_stack(&self, team: &Team, name: &str, place: Value) -> (StatusCode, Value) {
		let mut body = json!({
			"name": name, "environment_id": team.environment,
			"compose_yaml": "services:\n  web:\n    image: traefik/whoami:v1.10\n",
		});
		body.as_object_mut()
			.unwrap()
			.extend(place.as_object().unwrap().clone());
		call(
			&self.app,
			"POST",
			&format!("{}/projects/{}/stacks", Self::base(team), team.project),
			Some(&team.token),
			Some(body),
		)
		.await
	}

	async fn placement_of(&self, slug: &str) -> (String, Option<String>) {
		sqlx::query_as("SELECT placement, placement_why FROM applications WHERE slug = $1")
			.bind(slug)
			.fetch_one(&self.state.db)
			.await
			.unwrap()
	}

	async fn set_server(&self, id: i64, sql_set: &'static str) {
		sqlx::query(sqlx::AssertSqlSafe(format!(
			"UPDATE servers SET {sql_set} WHERE id = $1"
		)))
		.bind(id)
		.execute(&self.state.db)
		.await
		.unwrap();
	}
}

fn error(body: &Value) -> &str {
	body["error"].as_str().unwrap_or_default()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn placement_auto_picks_from_the_pool_and_keeps_the_reasons_on_the_resource(db: PgPool) {
	let w = World::new(db).await;
	let big = w.server(&w.alice, "big", 16384).await;
	let small = w.server(&w.alice, "small", 8192).await;
	let (s, pool) = w
		.set_pool(&w.alice, w.alice.environment, &[big, small])
		.await;
	assert_eq!(s, StatusCode::OK, "{pool}");
	assert_eq!(pool.as_array().unwrap().len(), 2);

	let (s, first) = w
		.create_app(&w.alice, "one", json!({ "placement": "spread" }))
		.await;
	assert_eq!(s, StatusCode::OK, "{first}");
	assert_eq!(first["server_id"], big);
	let (s, second) = w
		.create_app(&w.alice, "two", json!({ "placement": "spread" }))
		.await;
	assert_eq!(s, StatusCode::OK, "{second}");
	assert_eq!(
		second["server_id"], small,
		"spread moves to the emptier server"
	);
	let (policy, why) = w.placement_of("two").await;
	assert_eq!(policy, "spread");
	assert_eq!(
		why.as_deref(),
		Some("small: the least reserved of 2 fitting (0 of 8192 MB reserved, needs 256 MB).")
	);

	let (s, third) = w
		.create_app(
			&w.alice,
			"three",
			json!({ "placement": "binpack", "memory_limit_mb": 1024 }),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{third}");
	assert_eq!(
		third["server_id"], small,
		"binpack takes the fullest that fits: 256 of 8192 against 256 of 16384"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn placement_a_pinned_resource_keeps_its_server_and_says_nothing_about_why(db: PgPool) {
	let w = World::new(db).await;
	let local = server_id(&w.state.db, w.alice.id).await;
	let (s, app) = w
		.create_app(&w.alice, "web", json!({ "server_id": local }))
		.await;
	assert_eq!(s, StatusCode::OK, "{app}");
	assert_eq!(w.placement_of("web").await, ("pinned".to_owned(), None));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn placement_refuses_a_server_and_a_policy_together_and_neither(db: PgPool) {
	let w = World::new(db).await;
	let local = server_id(&w.state.db, w.alice.id).await;
	let (s, both) = w
		.create_app(
			&w.alice,
			"a",
			json!({ "server_id": local, "placement": "spread" }),
		)
		.await;
	assert!(!s.is_success());
	assert_eq!(
		error(&both),
		"Pick a server or let the pool choose, not both."
	);
	let (s, neither) = w.create_app(&w.alice, "b", json!({})).await;
	assert!(!s.is_success());
	assert_eq!(
		error(&neither),
		"Pick a server, or set placement to spread or binpack."
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn placement_with_no_pool_or_no_room_says_which_constraint(db: PgPool) {
	let w = World::new(db).await;
	let (s, none) = w
		.create_app(&w.alice, "a", json!({ "placement": "spread" }))
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{none}");
	assert_eq!(error(&none), "The environment's pool has no servers.");

	let one = w.server(&w.alice, "one", 8192).await;
	w.set_pool(&w.alice, w.alice.environment, &[one]).await;
	let (s, huge) = w
		.create_app(
			&w.alice,
			"b",
			json!({ "placement": "spread", "memory_limit_mb": 9000 }),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{huge}");
	assert_eq!(
		error(&huge),
		"No server in the pool has 9000 MB and 0.25 CPU unreserved."
	);

	w.set_server(one, "health = 'suspect'").await;
	let (_, down) = w
		.create_app(&w.alice, "c", json!({ "placement": "spread" }))
		.await;
	assert_eq!(error(&down), "No server in the pool is healthy.");

	w.set_server(one, "health = 'healthy', draining_since = NOW()")
		.await;
	let (_, drained) = w
		.create_app(&w.alice, "d", json!({ "placement": "spread" }))
		.await;
	assert_eq!(
		error(&drained),
		"Every healthy server in the pool is being drained."
	);
	let (s, pinned) = w
		.create_app(&w.alice, "e", json!({ "server_id": one }))
		.await;
	assert_eq!(
		s,
		StatusCode::CONFLICT,
		"a draining server refuses a pinned resource too: {pinned}"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn grants_let_another_team_place_resources_on_a_server_and_nothing_else(db: PgPool) {
	let w = World::new(db).await;
	let lent = w.server(&w.alice, "lent", 16384).await;

	let (s, refused) = w
		.create_app(&w.bob, "early", json!({ "server_id": lent }))
		.await;
	assert_eq!(
		s,
		StatusCode::NOT_FOUND,
		"an ungranted server is a 404, as before: {refused}"
	);
	let (s, _) = w.set_pool(&w.bob, w.bob.environment, &[lent]).await;
	assert_eq!(s, StatusCode::NOT_FOUND);

	let (s, grants) = w.grant(&w.alice, lent, "bob").await;
	assert_eq!(s, StatusCode::CREATED, "{grants}");
	assert_eq!(grants[0]["team_slug"], "bob");
	let (s, made) = w
		.create_app(&w.bob, "tenant", json!({ "server_id": lent }))
		.await;
	assert_eq!(s, StatusCode::OK, "{made}");
	assert_eq!(made["server_id"], lent);
	let (s, pool) = w.set_pool(&w.bob, w.bob.environment, &[lent]).await;
	assert_eq!(s, StatusCode::OK, "{pool}");
	assert_eq!(pool[0]["owned"], false);
	let (s, auto) = w
		.create_app(&w.bob, "auto", json!({ "placement": "binpack" }))
		.await;
	assert_eq!(s, StatusCode::OK, "{auto}");
	assert_eq!(auto["server_id"], lent);

	let theirs = format!("{}/servers/{lent}", World::base(&w.bob));
	let (s, _) = call(&w.app, "DELETE", &theirs, Some(&w.bob.token), None).await;
	assert_eq!(s, StatusCode::NOT_FOUND, "the grantee cannot remove it");
	let (s, _) = call(
		&w.app,
		"POST",
		&format!("{theirs}/bootstrap"),
		Some(&w.bob.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::NOT_FOUND, "the grantee cannot bootstrap it");
	let (s, _) = call(
		&w.app,
		"GET",
		&format!("{theirs}/grants"),
		Some(&w.bob.token),
		None,
	)
	.await;
	assert_eq!(
		s,
		StatusCode::NOT_FOUND,
		"the grantee cannot see who else it is lent to"
	);
	let (s, _) = w.grant(&w.bob, lent, "alice").await;
	assert_eq!(s, StatusCode::NOT_FOUND, "the grantee cannot lend it on");

	let (s, lent_list) = call(
		&w.app,
		"GET",
		&format!("{}/servers/lent", World::base(&w.bob)),
		Some(&w.bob.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(lent_list[0]["server_name"], "lent");
	assert_eq!(lent_list[0]["owner_name"], "alice");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn grants_revoking_leaves_what_runs_there_running_and_manageable_but_places_nothing_new(
	db: PgPool,
) {
	let w = World::new(db).await;
	let lent = w.server(&w.alice, "lent", 16384).await;
	w.grant(&w.alice, lent, "bob").await;
	let (s, _) = w
		.create_app(&w.bob, "tenant", json!({ "server_id": lent }))
		.await;
	assert_eq!(s, StatusCode::OK);

	let (s, grants) = call(
		&w.app,
		"GET",
		&format!("{}/servers/{lent}/grants", World::base(&w.alice)),
		Some(&w.alice.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(grants[0]["resources"], 1);

	let (s, revoked) = call(
		&w.app,
		"DELETE",
		&format!(
			"{}/servers/{lent}/grants/{}",
			World::base(&w.alice),
			w.bob.id
		),
		Some(&w.alice.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{revoked}");
	assert_eq!(revoked, json!({ "team_name": "bob", "still_running": 1 }));

	let (s, _) = w
		.create_app(&w.bob, "more", json!({ "server_id": lent }))
		.await;
	assert_eq!(s, StatusCode::NOT_FOUND, "nothing new goes there");

	let db = &w.state.db;
	let bob = TeamId(w.bob.id);
	let id = ServerId(lent);
	crate::scope::resource_server(db, bob, id)
		.await
		.expect("bob can still run, stop and delete what is there");
	assert!(crate::scope::placeable_server(db, bob, id).await.is_err());
	assert!(crate::scope::server(db, bob, id).await.is_err());

	sqlx::query("DELETE FROM applications WHERE slug = 'tenant'")
		.execute(db)
		.await
		.unwrap();
	assert!(
		crate::scope::resource_server(db, bob, id).await.is_err(),
		"with nothing left there the server is not bob's to see"
	);

	let actions: Vec<String> = sqlx::query_scalar(
		"SELECT action FROM audit_events WHERE action LIKE 'server.grant%' ORDER BY id",
	)
	.fetch_all(db)
	.await
	.unwrap();
	assert_eq!(actions, ["server.grant", "server.grant_revoked"]);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn grants_cannot_lend_to_oneself_or_to_a_team_that_does_not_exist(db: PgPool) {
	let w = World::new(db).await;
	let own = server_id(&w.state.db, w.alice.id).await;
	let (s, own_team) = w.grant(&w.alice, own, "alice").await;
	assert!(!s.is_success());
	assert_eq!(error(&own_team), "The server already belongs to this team.");
	let (s, nobody) = w.grant(&w.alice, own, "nobody").await;
	assert!(!s.is_success());
	assert_eq!(error(&nobody), "No team has the slug \"nobody\".");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn grants_a_deploy_of_the_tenants_app_plans_with_the_tenants_build_settings(db: PgPool) {
	let w = World::new(db).await;
	let lent = w.server(&w.alice, "lent", 16384).await;
	let alices_builder = w.server(&w.alice, "alice-builder", 8192).await;
	let bobs_builder = w.server(&w.bob, "bob-builder", 8192).await;
	w.grant(&w.alice, lent, "bob").await;
	let db = &w.state.db;
	for (team, builder) in [(&w.alice, alices_builder), (&w.bob, bobs_builder)] {
		crate::builds::save_team_settings(
			db,
			TeamId(team.id),
			&crate::builds::TeamSettings {
				build_server_id: Some(ServerId(builder)),
				..Default::default()
			},
		)
		.await
		.unwrap();
	}
	let (s, made) = w
		.create_app(&w.bob, "tenant", json!({ "server_id": lent }))
		.await;
	assert_eq!(s, StatusCode::OK, "{made}");
	let app = crate::applications::find_by_id(
		db,
		crate::ids::ApplicationId(made["id"].as_i64().unwrap()),
	)
	.await
	.unwrap()
	.unwrap();

	let Ok((team, server)) = crate::deployments::run::load_server(&w.state, &app).await else {
		panic!("the lent server is found for the tenant's application");
	};
	assert_eq!((team, server.id), (TeamId(w.bob.id), ServerId(lent)));
	let plan = crate::builds::plan_for(db, team, app.id, server.id)
		.await
		.unwrap();
	assert_eq!(
		plan.server,
		ServerId(bobs_builder),
		"not the lender's build server"
	);
	assert!(plan.remote);
	crate::scope::server(db, team, plan.server)
		.await
		.expect("the tenant's own build server resolves for the tenant");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn placement_auto_places_databases_and_stacks_and_pinned_ones_stay_pinned(db: PgPool) {
	let w = World::new(db).await;
	let big = w.server(&w.alice, "big", 16384).await;
	let small = w.server(&w.alice, "small", 4096).await;
	let (s, _) = w
		.set_pool(&w.alice, w.alice.environment, &[big, small])
		.await;
	assert_eq!(s, StatusCode::OK);

	let (s, database) = w
		.create_database(&w.alice, "pg", json!({ "placement": "spread" }))
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{database}");
	assert_eq!(database["server_id"], big);
	let (s, stack) = w
		.create_stack(&w.alice, "site", json!({ "placement": "binpack" }))
		.await;
	assert_eq!(s, StatusCode::CREATED, "{stack}");
	assert_eq!(
		stack["server_id"], big,
		"binpack takes the fullest share, which is big after the database went there"
	);

	let rows: Vec<(String, Option<String>)> = sqlx::query_as(
		"SELECT placement, placement_why FROM databases UNION ALL SELECT placement, placement_why FROM stacks ORDER BY 1",
	)
	.fetch_all(&w.state.db)
	.await
	.unwrap();
	assert_eq!(rows[0].0, "binpack");
	assert_eq!(rows[1].0, "spread");
	assert!(rows.iter().all(|(_, why)| why.is_some()));

	let local = server_id(&w.state.db, w.alice.id).await;
	let (s, pinned) = w
		.create_database(&w.alice, "pinned", json!({ "server_id": local }))
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{pinned}");
	let (policy, why): (String, Option<String>) =
		sqlx::query_as("SELECT placement, placement_why FROM databases WHERE name = 'pinned'")
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!((policy.as_str(), why), ("pinned", None));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn placement_the_migration_leaves_existing_resources_pinned_on_their_server(db: PgPool) {
	let w = World::new(db).await;
	let local = server_id(&w.state.db, w.alice.id).await;
	let (s, app) = w
		.create_app(&w.alice, "old-app", json!({ "server_id": local }))
		.await;
	assert_eq!(s, StatusCode::OK, "{app}");
	let (s, database) = w
		.create_database(&w.alice, "old-db", json!({ "server_id": local }))
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{database}");
	let (s, stack) = w
		.create_stack(&w.alice, "old-stack", json!({ "server_id": local }))
		.await;
	assert_eq!(s, StatusCode::CREATED, "{stack}");

	let db = &w.state.db;
	sqlx::raw_sql(include_str!("../../migrations/0097_server_pools.down.sql"))
		.execute(db)
		.await
		.unwrap();
	sqlx::raw_sql(include_str!("../../migrations/0097_server_pools.up.sql"))
		.execute(db)
		.await
		.unwrap();

	for table in ["applications", "databases", "stacks"] {
		let (server, policy, why): (i64, String, Option<String>) =
			sqlx::query_as(sqlx::AssertSqlSafe(format!(
				"SELECT server_id, placement, placement_why FROM {table} WHERE name LIKE 'old-%'"
			)))
			.fetch_one(db)
			.await
			.unwrap();
		assert_eq!(
			(server, policy.as_str(), why),
			(local, "pinned", None),
			"{table}"
		);
	}
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn grants_a_revoked_server_is_no_longer_a_candidate_and_a_draining_lent_one_refuses_the_tenant(
	db: PgPool,
) {
	let w = World::new(db).await;
	let lent = w.server(&w.alice, "lent", 16384).await;
	w.grant(&w.alice, lent, "bob").await;
	let (s, _) = w.set_pool(&w.bob, w.bob.environment, &[lent]).await;
	assert_eq!(s, StatusCode::OK);
	let (s, placed) = w
		.create_app(&w.bob, "first", json!({ "placement": "spread" }))
		.await;
	assert_eq!(s, StatusCode::OK, "{placed}");

	w.set_server(lent, "draining_since = NOW()").await;
	let (s, pinned) = w
		.create_app(&w.bob, "pinned", json!({ "server_id": lent }))
		.await;
	assert_eq!(
		s,
		StatusCode::CONFLICT,
		"the owner's drain holds for the tenant: {pinned}"
	);
	let (_, auto) = w
		.create_app(&w.bob, "auto", json!({ "placement": "spread" }))
		.await;
	assert_eq!(
		error(&auto),
		"Every healthy server in the pool is being drained."
	);
	w.set_server(lent, "draining_since = NULL").await;

	let revoke = format!(
		"{}/servers/{lent}/grants/{}",
		World::base(&w.alice),
		w.bob.id
	);
	let (s, _) = call(&w.app, "DELETE", &revoke, Some(&w.alice.token), None).await;
	assert_eq!(s, StatusCode::OK);
	let (_, left) = call(
		&w.app,
		"GET",
		&format!(
			"{}/projects/{}/environments/{}/servers",
			World::base(&w.bob),
			w.bob.project,
			w.bob.environment
		),
		Some(&w.bob.token),
		None,
	)
	.await;
	assert_eq!(
		left,
		json!([]),
		"the pool row stays in the table but is not listed"
	);
	let (s, after) = w
		.create_app(&w.bob, "late", json!({ "placement": "spread" }))
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{after}");
	assert_eq!(error(&after), "The environment's pool has no servers.");
}
