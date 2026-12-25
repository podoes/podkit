//! A create under a project or a server that a delete takes at the same moment answers 404, or
//! is counted by the delete, and never answers 500 or leaves a row behind (#371). Where the order
//! matters a transaction stands in for the statement that must come first and holds its row until
//! the other has been seen waiting in `pg_stat_activity`; the free races run twenty rounds.
//! `cargo test -p podkit-core --lib -- projects::race_tests`.

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::teams::delete_tests::{together, until_waiting};
use crate::tests::{call, count, db_test, rows_pointing_at, server_id, state, user_with_team};

#[derive(Clone)]
pub(super) struct World {
	app: Router,
	pub(super) state: crate::state::AppState,
	pub(super) db: PgPool,
	token: String,
	pub(super) team: i64,
	local: i64,
	key: i64,
}

impl World {
	pub(super) async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let local = server_id(&db, team).await;
		let key = crate::ids::SshKeyId::generate().0;
		sqlx::query(
			"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key)
			VALUES ($1, $2, 'k', 'ed25519', ''::bytea)",
		)
		.bind(key)
		.bind(team)
		.execute(&db)
		.await
		.unwrap();
		Self {
			app,
			state,
			db,
			token,
			team,
			local,
			key,
		}
	}

	pub(super) async fn send(
		&self,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let uri = format!("/api/v1/teams/{}{path}", self.team);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	pub(super) async fn project(&self, slug: &str) -> i64 {
		let (s, p) = self
			.send(
				"POST",
				"/projects",
				Some(json!({ "name": slug, "slug": slug })),
			)
			.await;
		assert!(s.is_success(), "create project: {s} {p}");
		p["id"].as_i64().unwrap()
	}

	/// A server of the team that is not the local one, so it can be deleted.
	pub(super) async fn remote(&self, name: &str) -> i64 {
		let id = crate::ids::ServerId::generate().0;
		sqlx::query(
			"INSERT INTO servers
				(id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local, status)
			VALUES ($1, $2, $3, '198.51.100.7', 'root', $4, '/run/podman.sock', FALSE, 'active')",
		)
		.bind(id)
		.bind(self.team)
		.bind(name)
		.bind(self.key)
		.execute(&self.db)
		.await
		.unwrap();
		id
	}

	pub(super) async fn create_environment(&self, project: i64) -> (StatusCode, Value) {
		let body = json!({ "name": "qa", "slug": "qa" });
		self.send(
			"POST",
			&format!("/projects/{project}/environments"),
			Some(body),
		)
		.await
	}

	pub(super) async fn create_app(
		&self,
		project: i64,
		server: i64,
		slug: &str,
	) -> (StatusCode, Value) {
		let body = json!({
			"name": slug, "slug": slug, "server_id": server,
			"image": "traefik/whoami:v1.10", "container_port": 80,
		});
		self.send(
			"POST",
			&format!("/projects/{project}/applications"),
			Some(body),
		)
		.await
	}

	pub(super) async fn delete_project(&self, project: i64) -> (StatusCode, Value) {
		self.send("DELETE", &format!("/projects/{project}"), None)
			.await
	}

	pub(super) async fn delete_server(&self, server: i64) -> (StatusCode, Value) {
		self.send("DELETE", &format!("/servers/{server}"), None)
			.await
	}
}

/// What a delete in flight holds: the parent's row, locked, not yet removed.
pub(super) async fn holding(
	db: &PgPool,
	table: &'static str,
	id: i64,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
	let mut tx = db.begin().await.unwrap();
	sqlx::query(sqlx::AssertSqlSafe(format!(
		"SELECT id FROM {table} WHERE id = $1 FOR UPDATE"
	)))
	.bind(id)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx
}

/// What a create in flight holds: an application inserted and not committed, so a share lock
/// on its project and its server.
pub(super) async fn inserting(
	db: &PgPool,
	id: i64,
	project: i64,
	server: i64,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
	let mut tx = db.begin().await.unwrap();
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
		VALUES ($1, $2, $3, 'Late', $4, 'https://example.com/r.git', 3000)",
	)
	.bind(id)
	.bind(project)
	.bind(server)
	.bind(format!("late-{id}"))
	.execute(&mut *tx)
	.await
	.unwrap();
	tx
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_environment_that_loses_its_project_to_a_delete_is_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	for round in 0..12 {
		let project = w.project(&format!("p{round}")).await;
		let mut delete = holding(&db, "projects", project).await;
		let created = tokio::spawn({
			let w = w.clone();
			async move { w.create_environment(project).await }
		});
		until_waiting(&db, 1).await;
		sqlx::query("DELETE FROM projects WHERE id = $1")
			.bind(project)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();

		let (s, body) = created.await.unwrap();
		assert_eq!(
			(s, body["error"].as_str()),
			(StatusCode::NOT_FOUND, Some("project not found")),
			"round {round}"
		);
		assert_eq!(
			rows_pointing_at(&db, "projects", project).await,
			Vec::<String>::new()
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_that_loses_its_project_to_a_delete_is_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	for round in 0..12 {
		let project = w.project(&format!("p{round}")).await;
		let mut delete = holding(&db, "projects", project).await;
		let created = tokio::spawn({
			let w = w.clone();
			async move { w.create_app(project, w.local, "web").await }
		});
		until_waiting(&db, 1).await;
		sqlx::query("DELETE FROM projects WHERE id = $1")
			.bind(project)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();

		let (s, body) = created.await.unwrap();
		assert_eq!(
			(s, body["error"].as_str()),
			(StatusCode::NOT_FOUND, Some("project not found")),
			"round {round}"
		);
	}
	assert_eq!(count(&db, "applications").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_that_loses_its_environment_to_a_delete_is_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	for round in 0..8 {
		// A project's first environment has the project's id.
		let project = w.project(&format!("p{round}")).await;
		let mut delete = holding(&db, "environments", project).await;
		let created = tokio::spawn({
			let w = w.clone();
			async move { w.create_app(project, w.local, "web").await }
		});
		until_waiting(&db, 1).await;
		sqlx::query("DELETE FROM environments WHERE id = $1")
			.bind(project)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();

		let (s, body) = created.await.unwrap();
		assert_eq!(
			(s, body["error"].as_str()),
			(StatusCode::NOT_FOUND, Some("environment not found")),
			"round {round}"
		);
	}
	assert_eq!(count(&db, "applications").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_environment_created_while_its_project_is_deleted_is_made_or_not_found(db: PgPool) {
	let w = World::new(db).await;
	let (mut made, mut refused) = (0, 0);
	for round in 0..20 {
		let project = w.project(&format!("p{round}")).await;
		let (created, deleted) = together(
			{
				let w = w.clone();
				async move { w.create_environment(project).await }
			},
			{
				let w = w.clone();
				async move { w.delete_project(project).await }
			},
		)
		.await;
		assert_eq!(deleted.0, StatusCode::OK, "round {round}: {deleted:?}");
		match created.0 {
			StatusCode::OK => made += 1,
			StatusCode::NOT_FOUND => {
				refused += 1;
				assert_eq!(created.1["error"], "project not found", "round {round}");
			}
			other => panic!("round {round}: the create answered {other}: {}", created.1),
		}
		assert_eq!(
			rows_pointing_at(&w.db, "projects", project).await,
			Vec::<String>::new()
		);
	}
	eprintln!("{made} creates won the race, {refused} lost it");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_delete_counts_the_application_a_create_is_still_committing(db: PgPool) {
	let w = World::new(db.clone()).await;
	for round in 0..8_i64 {
		let project = w.project(&format!("p{round}")).await;
		let create = inserting(&db, 7000 + round, project, w.local).await;
		let deleted = tokio::spawn({
			let w = w.clone();
			async move { w.delete_project(project).await }
		});
		until_waiting(&db, 1).await;
		create.commit().await.unwrap();

		let (s, body) = deleted.await.unwrap();
		assert_eq!(s, StatusCode::CONFLICT, "round {round}: {body}");
		assert_eq!(
			body["error"],
			format!(
				"The p{round} project still has resources; delete them first: application Late."
			)
		);
		let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM applications WHERE id = $1")
			.bind(7000 + round)
			.fetch_one(&db)
			.await
			.unwrap();
		assert_eq!(
			kept, 1,
			"round {round}: the delete took the new application with it"
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_and_the_delete_of_its_project_are_never_both_done(db: PgPool) {
	let w = World::new(db).await;
	let (mut kept, mut gone) = (0, 0);
	for round in 0..20 {
		let project = w.project(&format!("p{round}")).await;
		let (created, deleted) = together(
			{
				let w = w.clone();
				async move {
					w.create_app(project, w.local, &format!("web-{round}"))
						.await
				}
			},
			{
				let w = w.clone();
				async move { w.delete_project(project).await }
			},
		)
		.await;
		match (created.0, deleted.0) {
			(StatusCode::OK, StatusCode::CONFLICT) => {
				kept += 1;
				let apps: i64 =
					sqlx::query_scalar("SELECT COUNT(*) FROM applications WHERE project_id = $1")
						.bind(project)
						.fetch_one(&w.db)
						.await
						.unwrap();
				assert_eq!(apps, 1, "round {round}");
			}
			(StatusCode::NOT_FOUND, StatusCode::OK) => {
				gone += 1;
				// The create reads the project's environment too, which goes with it.
				let error = created.1["error"].as_str().unwrap();
				assert!(
					["project not found", "environment not found"].contains(&error),
					"round {round}: {error}"
				);
			}
			other => panic!("round {round}: {other:?} {} {}", created.1, deleted.1),
		}
	}
	eprintln!("{kept} projects kept their application, {gone} were deleted first");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_that_loses_its_server_to_a_delete_is_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	let project = w.project("web").await;
	for round in 0..12 {
		let server = w.remote(&format!("r{round}")).await;
		let mut delete = holding(&db, "servers", server).await;
		let created = tokio::spawn({
			let w = w.clone();
			async move { w.create_app(project, server, "web").await }
		});
		until_waiting(&db, 1).await;
		sqlx::query("DELETE FROM servers WHERE id = $1")
			.bind(server)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();

		let (s, body) = created.await.unwrap();
		assert_eq!(
			(s, body["error"].as_str()),
			(StatusCode::NOT_FOUND, Some("server not found")),
			"round {round}"
		);
	}
	assert_eq!(count(&db, "applications").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_delete_that_meets_a_create_is_refused_and_the_create_stands(db: PgPool) {
	let w = World::new(db.clone()).await;
	let project = w.project("web").await;
	for round in 0..8_i64 {
		let server = w.remote(&format!("r{round}")).await;
		let create = inserting(&db, 8000 + round, project, server).await;
		let deleted = tokio::spawn({
			let w = w.clone();
			async move { w.delete_server(server).await }
		});
		until_waiting(&db, 1).await;
		create.commit().await.unwrap();

		let (s, body) = deleted.await.unwrap();
		assert_eq!(s, StatusCode::CONFLICT, "round {round}: {body}");
		assert_eq!(
			body["error"],
			"This server still runs applications, databases or storage buckets. Remove them first."
		);
		assert_eq!(
			rows_pointing_at(&db, "servers", server).await,
			["applications.server_id: 1"]
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_created_while_its_server_is_deleted_is_made_or_refused_never_both(
	db: PgPool,
) {
	let w = World::new(db).await;
	let project = w.project("web").await;
	let (mut made, mut refused) = (0, 0);
	for round in 0..20 {
		let server = w.remote(&format!("r{round}")).await;
		let (created, deleted) = together(
			{
				let w = w.clone();
				async move { w.create_app(project, server, &format!("web-{round}")).await }
			},
			{
				let w = w.clone();
				async move { w.delete_server(server).await }
			},
		)
		.await;
		match (created.0, deleted.0) {
			(StatusCode::OK, StatusCode::CONFLICT) => made += 1,
			(StatusCode::NOT_FOUND, StatusCode::OK) => {
				refused += 1;
				assert_eq!(created.1["error"], "server not found", "round {round}");
			}
			other => panic!("round {round}: {other:?} {} {}", created.1, deleted.1),
		}
	}
	eprintln!("{made} creates won the race, {refused} lost it");
	assert_eq!(count(&w.db, "applications").await, made);
}

/// A delete holds its transaction's connection while it reads what the project leaves behind:
/// that read must use the same connection. Asked of the pool instead, every delete in flight
/// holds one connection and waits for a second, and with as many deletes as the production pool
/// has connections nobody is ever served (`PoolTimedOut`, a 500 each).
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn as_many_project_deletes_as_the_pool_has_connections_all_finish(db: PgPool) {
	let w = World::new(db.clone()).await;
	let n = crate::db::MAX_CONNECTIONS as usize;
	let mut projects = Vec::new();
	for i in 0..n {
		projects.push(w.project(&format!("p{i}")).await);
	}
	let small = sqlx::postgres::PgPoolOptions::new()
		.max_connections(crate::db::MAX_CONNECTIONS)
		.acquire_timeout(std::time::Duration::from_secs(5))
		.connect_with((*db.connect_options()).clone())
		.await
		.unwrap();
	let tight = World {
		app: crate::routes::routes(state(small.clone())).await.unwrap(),
		db: small,
		..w.clone()
	};
	let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(n));
	let deletes: Vec<_> = projects
		.iter()
		.map(|&project| {
			let (w, barrier) = (tight.clone(), barrier.clone());
			tokio::spawn(async move {
				barrier.wait().await;
				w.delete_project(project).await.0
			})
		})
		.collect();
	let mut answers = Vec::new();
	for d in deletes {
		answers.push(d.await.unwrap());
	}
	assert_eq!(answers, vec![StatusCode::OK; n]);
	assert_eq!(count(&db, "projects").await, 0);
}

/// Postgres checks the foreign keys of one insert in the order of the names of their internal
/// triggers (`RI_ConstraintTrigger_c_<oid>`, compared as text), which no code of ours chooses. A
/// project delete locks the project and then its environments, so a create has to share-lock the
/// project before the environment or the two can wait on each other. A key added later whose oid
/// gains a digit would move ahead of the older ones: this test reads the order from the catalog
/// and fails when a table's team is not checked before its project, or its project before its
/// environment.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_foreign_keys_of_one_insert_check_the_project_before_its_environment(db: PgPool) {
	let fired: Vec<(String, String)> = sqlx::query_as(
		"SELECT c.conrelid::regclass::text, p.relname::text
		FROM pg_trigger t
		JOIN pg_constraint c ON c.oid = t.tgconstraint
		JOIN pg_class p ON p.oid = c.confrelid
		JOIN pg_proc f ON f.oid = t.tgfoid AND f.proname = 'RI_FKey_check_ins'
		WHERE c.contype = 'f'
			AND p.relname IN ('teams', 'projects', 'environments')
		ORDER BY 1, t.tgname COLLATE \"C\"",
	)
	.fetch_all(&db)
	.await
	.unwrap();
	let mut tables = std::collections::BTreeMap::<&str, Vec<&str>>::new();
	for (table, parent) in &fired {
		tables.entry(table).or_default().push(parent);
	}
	let at = |parents: &[&str], name: &str| parents.iter().position(|p| *p == name);
	let mut out_of_order = Vec::new();
	let mut both = 0;
	for (table, parents) in &tables {
		for (first, then) in [("teams", "projects"), ("projects", "environments")] {
			if let (Some(a), Some(b)) = (at(parents, first), at(parents, then)) {
				both += 1;
				if a > b {
					out_of_order.push(format!("{table}: {then} is checked before {first}"));
				}
			}
		}
	}
	assert!(
		both >= 3,
		"the catalog query found {both} ordered pairs in {tables:?}"
	);
	assert_eq!(out_of_order, Vec::<String>::new());
}

/// A create that waits on its project's row while a delete holds it answers 404 whatever the
/// create is (#384). `create` is given the world and the project and answers as the request does.
async fn loses_its_project<Fut>(
	db: &PgPool,
	w: &World,
	what: &str,
	create: impl Fn(World, i64) -> Fut,
) where
	Fut: std::future::Future<Output = (StatusCode, String)> + Send + 'static,
{
	for round in 0..6 {
		let project = w.project(&format!("{what}-{round}")).await;
		let mut delete = holding(db, "projects", project).await;
		let created = tokio::spawn(create(w.clone(), project));
		until_waiting(db, 1).await;
		sqlx::query("DELETE FROM projects WHERE id = $1")
			.bind(project)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();

		assert_eq!(
			created.await.unwrap(),
			(StatusCode::NOT_FOUND, "project not found".to_owned()),
			"{what}, round {round}"
		);
		assert_eq!(
			rows_pointing_at(db, "projects", project).await,
			Vec::<String>::new(),
			"{what}, round {round}"
		);
	}
}

fn answered(sent: &(StatusCode, Value)) -> (StatusCode, String) {
	(
		sent.0,
		sent.1["error"].as_str().unwrap_or_default().to_owned(),
	)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_a_model_a_stack_and_a_task_that_lose_their_project_are_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;

	loses_its_project(&db, &w, "database", |w, project| async move {
		let body = json!({ "name": "main", "engine": "postgres", "server_id": w.local });
		answered(
			&w.send(
				"POST",
				&format!("/projects/{project}/databases"),
				Some(body),
			)
			.await,
		)
	})
	.await;

	loses_its_project(&db, &w, "stack", |w, project| async move {
		let body = json!({
			"name": "blog", "server_id": w.local, "env": {},
			"compose_yaml": "services:\n  web:\n    image: ghcr.io/acme/web:1\n",
		});
		answered(
			&w.send("POST", &format!("/projects/{project}/stacks"), Some(body))
				.await,
		)
	})
	.await;

	loses_its_project(&db, &w, "cron", |w, project| async move {
		// A project's first environment has the project's id.
		let body = json!({
			"environment_id": project, "name": "nightly", "kind": "container",
			"server_id": w.local, "image": "docker.io/library/busybox",
			"command": "date", "schedule": "* * * * *",
		});
		answered(
			&w.send("POST", &format!("/projects/{project}/cron"), Some(body))
				.await,
		)
	})
	.await;

	let file = crypto::generate_id();
	sqlx::query(
		"INSERT INTO model_files
			(id, team_id, server_id, repo, revision, selection, total_bytes, downloaded_bytes,
			 status, volume_name)
		VALUES ($1, $2, $3, 'acme/open', 'main', $4, 2497280256, 2497280256, 'ready', $5)",
	)
	.bind(file)
	.bind(w.team)
	.bind(w.local)
	.bind(json!({ "include": [], "files": ["q.gguf"] }))
	.bind(format!("model-files-{file}"))
	.execute(&db)
	.await
	.unwrap();
	let mut hardware = proto::Hardware::default();
	hardware.memory.total_mb = 30_000;
	hardware.memory.available_mb = 29_000;
	hardware.cpu.threads = 8;
	sqlx::query("UPDATE servers SET hardware = $2 WHERE id = $1")
		.bind(w.local)
		.bind(sqlx::types::Json(hardware))
		.execute(&db)
		.await
		.unwrap();
	let live = w.project("live").await;
	let made = w
		.send(
			"POST",
			&format!("/projects/{live}/models"),
			Some(json!({ "name": "Qwen", "model_files_id": file, "engine": "llama_cpu" })),
		)
		.await;
	assert!(made.0.is_success(), "{made:?}");
	loses_its_project(&db, &w, "model", move |w, project| async move {
		let body = json!({ "name": "Qwen", "model_files_id": file, "engine": "llama_cpu" });
		answered(
			&w.send("POST", &format!("/projects/{project}/models"), Some(body))
				.await,
		)
	})
	.await;
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_shared_variable_and_a_notification_rule_that_lose_their_project_are_not_found(
	db: PgPool,
) {
	use crate::ids::{ProjectId, TeamId, UserId};
	use crate::notifications::channel::{ChannelFields, ChannelKind};
	use crate::notifications::event::Severity;
	use crate::notifications::service::{self as notify, RuleInput};
	use crate::shared_env::{self, Scope};

	let w = World::new(db.clone()).await;
	let st = state(db.clone());
	let (team, user) = (
		TeamId(w.team),
		UserId(crate::tests::user_id(&db, "alice").await),
	);
	let channel = notify::create_channel(
		&st,
		user,
		team,
		"ops",
		ChannelKind::Webhook,
		&ChannelFields {
			url: "https://hooks.example.com/in".to_owned(),
			signing_secret: "signing-secret-1".to_owned(),
			..ChannelFields::default()
		},
	)
	.await
	.unwrap()
	.id;
	let outcome = |sent: Result<(), crate::error::ServerError>| match sent {
		Ok(()) => (StatusCode::OK, String::new()),
		Err(e) => (e.status(), e.to_string()),
	};

	loses_its_project(&db, &w, "shared", |_, project| {
		let st = st.clone();
		async move {
			outcome(
				shared_env::service::set(
					&st,
					user,
					Scope::Project(team, ProjectId(project)),
					"KEY",
					"value",
					false,
				)
				.await
				.map(drop),
			)
		}
	})
	.await;

	loses_its_project(&db, &w, "rule", |_, project| {
		let st = st.clone();
		async move {
			outcome(
				notify::create_rule(
					&st.db,
					user,
					team,
					RuleInput {
						name: format!("rule-{project}"),
						kinds: vec!["deploy_failed".to_owned()],
						channel_ids: vec![channel.0],
						project_id: Some(project),
						environment_id: None,
						min_severity: Severity::Info,
						enabled: true,
					},
				)
				.await
				.map(drop),
			)
		}
	})
	.await;
}
