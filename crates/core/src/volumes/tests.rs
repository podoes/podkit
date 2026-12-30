//! `cargo test -p podkit-core --lib -- volumes::tests`.

use crate::agents::Launch;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::delete;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::ids::{ApplicationId, VolumeId};
use crate::jobs::LockKey;
use crate::state::AppState;
use crate::tests::{call, db_test, join_by_invite, server_id, state, user_with_team};

const VIEWER: i64 = 5;
const SECRET: &str = "listen 80; # S3CR3T-file-volume-71c2";

/// A team with project `shop` and a local server whose agent records what it is asked to
/// delete.
struct Fx {
	db: PgPool,
	state: AppState,
	app: Router,
	token: String,
	team: i64,
	project: i64,
	server: i64,
	deleted: Arc<Mutex<Vec<String>>>,
	/// What the agent says it can do, and the deploys it was sent.
	features: Arc<Mutex<Vec<String>>>,
	sent: Arc<Mutex<usize>>,
}

impl Fx {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let deleted = Arc::new(Mutex::new(Vec::new()));
		let seen = deleted.clone();
		let features = Arc::new(Mutex::new(vec![proto::FEATURE_VOLUME_SOURCES.to_owned()]));
		let can = features.clone();
		let sent = Arc::new(Mutex::new(0));
		let count = sent.clone();
		let agent = Router::new()
			.route(
				"/v1/health",
				axum::routing::get(move || {
					let features = can.lock().unwrap().clone();
					async move {
						axum::Json(json!({ "version": "0.1.9", "podman_version": "5",
							"features": features }))
					}
				}),
			)
			.route(
				"/v1/deploy",
				axum::routing::post(move || {
					*count.lock().unwrap() += 1;
					async { "" }
				}),
			)
			.route(
				"/v1/volumes/{name}",
				delete(move |Path(name): Path<String>| {
					let seen = seen.clone();
					async move {
						seen.lock().unwrap().push(name);
						StatusCode::NO_CONTENT
					}
				}),
			)
			.route(
				"/v1/services/{name}",
				delete(|| async { StatusCode::NO_CONTENT }),
			);
		let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
		let (token, team) = user_with_team(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let server = server_id(&db, team).await;
		Self {
			project: project["id"].as_i64().unwrap(),
			db,
			state,
			app,
			token,
			team,
			server,
			deleted,
			features,
			sent,
		}
	}

	async fn admin(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!("/api/v1/instance/volume-sources{rest}");
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	/// A registered source on the local server, granted to the team when `grant`.
	async fn source(&self, name: &str, isolation: &str, grant: bool) -> i64 {
		let (s, made) = self
			.admin(
				"POST",
				"",
				Some(json!({ "name": name, "server_id": self.server,
					"root": format!("/srv/{name}/"), "isolation": isolation })),
			)
			.await;
		assert_eq!(s, StatusCode::OK, "{made}");
		let id = made["id"].as_i64().unwrap();
		if grant {
			let (s, body) = self
				.admin("PUT", &format!("/{id}/grants/{}", self.team), None)
				.await;
			assert!(s.is_success(), "{body}");
		}
		id
	}

	async fn spec_of(&self, app: i64) -> proto::DeploySpec {
		let app = crate::applications::find_by_id(&self.db, crate::ids::ApplicationId(app))
			.await
			.unwrap()
			.unwrap();
		let server = crate::servers::find(&self.db, app.server_id)
			.await
			.unwrap()
			.unwrap();
		let deployment = crate::deployments::queue(&self.state, &app, None, None)
			.await
			.unwrap();
		crate::deployments::run::build_spec(&self.state, &app, &deployment, &server)
			.await
			.unwrap_or_else(|_| panic!("spec"))
			.0
	}

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!(
			"/api/v1/teams/{}/projects/{}{rest}",
			self.team, self.project
		);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	async fn server(&self, name: &str) -> i64 {
		let id = crate::ids::ServerId::generate();
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
			VALUES ($1, $2, $3, $3, '/x', TRUE, 'active')",
		)
		.bind(id)
		.bind(self.team)
		.bind(name)
		.execute(&self.db)
		.await
		.unwrap();
		id.0
	}

	async fn application(&self, name: &str, server: i64) -> i64 {
		let (s, body) = self
			.send(
				"POST",
				"/applications",
				Some(json!({ "name": name, "slug": name, "server_id": server,
					"container_port": 80, "image": "docker.io/traefik/whoami" })),
			)
			.await;
		assert!(s.is_success(), "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn volume(&self, body: Value) -> i64 {
		let (s, body) = self.send("POST", "/volumes", Some(body)).await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn attach(&self, app: i64, volume: i64, path: &str, ro: bool) -> (StatusCode, Value) {
		self.send(
			"PUT",
			&format!("/applications/{app}/volumes/{volume}"),
			Some(json!({ "mount_path": path, "read_only": ro })),
		)
		.await
	}

	async fn audit(&self) -> Vec<(String, String)> {
		sqlx::query_as("SELECT action, row_to_json(a)::TEXT FROM audit_events a ORDER BY id")
			.fetch_all(&self.db)
			.await
			.unwrap()
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_file_volume_is_shared_across_servers_and_its_content_stays_private(db: PgPool) {
	let fx = Fx::new(db).await;
	let far = fx.server("node-02").await;
	let web = fx.application("web", fx.server).await;
	let worker = fx.application("worker", far).await;
	let file = fx
		.volume(json!({ "name": "nginx.conf", "kind": "file", "content": SECRET }))
		.await;

	for app in [web, worker] {
		let (s, body) = fx.attach(app, file, "/etc/nginx/nginx.conf", true).await;
		assert_eq!(s, StatusCode::OK, "{body}");
	}
	let (s, list) = fx.send("GET", "/volumes", None).await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(list[0]["size"], SECRET.len());
	assert_eq!(list[0]["mounted_by"].as_array().unwrap().len(), 2);
	assert!(!list.to_string().contains("S3CR3T"), "{list}");

	let (_, full) = fx.send("GET", &format!("/volumes/{file}"), None).await;
	assert_eq!(full["content"], SECRET);
	let (viewer, _) = user_with_team(&fx.app, "vera").await;
	join_by_invite(
		&fx.app,
		&fx.token,
		fx.team,
		&viewer,
		"vera@example.com",
		VIEWER,
	)
	.await;
	let uri = format!(
		"/api/v1/teams/{}/projects/{}/volumes/{file}",
		fx.team, fx.project
	);
	let (s, seen) = call(&fx.app, "GET", &uri, Some(&viewer), None).await;
	assert_eq!(s, StatusCode::OK, "{seen}");
	assert!(!seen.to_string().contains("S3CR3T"), "{seen}");
	for (scopes, shown) in [
		(json!(["read", "write"]), false),
		(json!(["read:sensitive"]), true),
	] {
		let (s, made) = call(
			&fx.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", fx.team),
			Some(&fx.token),
			Some(json!({ "name": format!("ci {shown}"), "scopes": scopes })),
		)
		.await;
		assert!(s.is_success(), "{made}");
		let (s, seen) = call(&fx.app, "GET", &uri, made["secret"].as_str(), None).await;
		assert_eq!(s, StatusCode::OK, "{seen}");
		assert_eq!(seen.to_string().contains("S3CR3T"), shown, "{seen}");
	}

	let (s, body) = fx.send("DELETE", &format!("/volumes/{file}"), None).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert!(body.to_string().contains("web, worker"), "{body}");
	for app in [web, worker] {
		let (s, _) = fx
			.send(
				"DELETE",
				&format!("/applications/{app}/volumes/{file}"),
				None,
			)
			.await;
		assert_eq!(s, StatusCode::OK);
	}
	let (s, _) = fx.send("DELETE", &format!("/volumes/{file}"), None).await;
	assert_eq!(s, StatusCode::OK);

	let audit = fx.audit().await;
	for action in [
		"volume.create",
		"volume.attach",
		"volume.detach",
		"volume.delete",
	] {
		assert!(
			audit.iter().any(|(a, _)| a == action),
			"{action}: {audit:?}"
		);
	}
	assert!(audit.iter().all(|(_, row)| !row.contains("S3CR3T")));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_mount_that_cannot_work_is_refused_with_its_reason(db: PgPool) {
	let fx = Fx::new(db).await;
	let far = fx.server("node-02").await;
	let web = fx.application("web", fx.server).await;
	let data = fx
		.volume(json!({ "name": "uploads", "kind": "data", "server_id": far }))
		.await;
	let (s, body) = fx.attach(web, data, "/data", false).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert!(
		body.to_string()
			.contains("uploads lives on node-02 and web runs on local"),
		"{body}"
	);

	let (s, env) = fx
		.send(
			"POST",
			"/environments",
			Some(json!({ "name": "staging", "slug": "staging" })),
		)
		.await;
	assert!(s.is_success(), "{env}");
	let elsewhere = fx
		.volume(json!({ "name": "conf", "kind": "file", "environment_id": env["id"] }))
		.await;
	let (s, body) = fx.attach(web, elsewhere, "/conf", true).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert!(body.to_string().contains("another environment"), "{body}");

	let here = fx.volume(json!({ "name": "a", "kind": "file" })).await;
	let other = fx.volume(json!({ "name": "b", "kind": "file" })).await;
	assert_eq!(fx.attach(web, here, "/x", true).await.0, StatusCode::OK);
	let (s, body) = fx.attach(web, other, "/x", true).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert!(
		body.to_string().contains("already mounted at that path"),
		"{body}"
	);
	let (s, body) = fx.attach(web, here, "/y", true).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert!(
		body.to_string().contains("already mounts that volume"),
		"{body}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_an_app_keeps_what_another_mounts_and_removes_what_was_its_own(db: PgPool) {
	let fx = Fx::new(db).await;
	let web = fx.application("web", fx.server).await;
	let worker = fx.application("worker", fx.server).await;
	let mut made = Vec::new();
	for path in ["/shared", "/own"] {
		let (s, body) = fx
			.send(
				"POST",
				&format!("/applications/{web}/volumes"),
				Some(json!({ "mount_path": path })),
			)
			.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		assert_eq!(body["volume_id"], body["id"]);
		made.push((
			body["id"].as_i64().unwrap(),
			body["name"].as_str().unwrap().to_owned(),
		));
	}
	assert_eq!(
		fx.attach(worker, made[0].0, "/shared", true).await.0,
		StatusCode::OK
	);
	crate::tests::insert_deployment(&fx.db, web, 9001, "running", Some("img"), Some("c")).await;

	let (s, body) = fx
		.send("DELETE", &format!("/applications/{web}"), None)
		.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["kept_volumes"], json!(["web-shared"]));
	assert_eq!(*fx.deleted.lock().unwrap(), [made[1].1.clone()]);
	let (_, list) = fx.send("GET", "/volumes", None).await;
	assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
	assert_eq!(list[0]["standalone"], true);
	assert_eq!(list[0]["mounted_by"][0]["application"], "worker");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_deploy_writes_file_volumes_and_mounts_data_read_only(db: PgPool) {
	let fx = Fx::new(db).await;
	let web = fx.application("web", fx.server).await;
	let file = fx
		.volume(json!({ "name": "conf", "kind": "file", "content": SECRET }))
		.await;
	let data = fx
		.volume(json!({ "name": "cache", "kind": "data", "server_id": fx.server }))
		.await;
	assert_eq!(
		fx.attach(web, file, "/etc/app.conf", true).await.0,
		StatusCode::OK
	);
	assert_eq!(fx.attach(web, data, "/cache", true).await.0, StatusCode::OK);

	let app = crate::applications::find_by_id(&fx.db, crate::ids::ApplicationId(web))
		.await
		.unwrap()
		.unwrap();
	let server = crate::servers::find(&fx.db, app.server_id)
		.await
		.unwrap()
		.unwrap();
	let deployment = crate::deployments::queue(&fx.state, &app, None, None)
		.await
		.unwrap();
	let (spec, _) = crate::deployments::run::build_spec(&fx.state, &app, &deployment, &server)
		.await
		.unwrap_or_else(|_| panic!("spec"));
	assert_eq!(
		spec.options.files,
		[proto::FileMount {
			path: "/etc/app.conf".to_owned(),
			content: SECRET.to_owned()
		}]
	);
	assert_eq!(spec.volumes.len(), 1);
	assert_eq!(spec.volumes[0].path, "/cache");
	assert!(spec.volumes[0].read_only);
	assert_eq!(spec.strategy, proto::Strategy::Recreate);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_job_on_a_volume_and_a_deploy_of_any_mounter_never_run_together(db: PgPool) {
	let fx = Fx::new(db).await;
	let web = fx.application("web", fx.server).await;
	let worker = fx.application("worker", fx.server).await;
	let data = fx
		.volume(json!({ "name": "d", "kind": "data", "server_id": fx.server }))
		.await;
	for app in [web, worker] {
		assert_eq!(fx.attach(app, data, "/d", false).await.0, StatusCode::OK);
	}
	let server = crate::ids::ServerId(fx.server);
	for (kind, lock) in [
		(
			crate::jobs::JobKind::VolumeBackup,
			LockKey::Volume(VolumeId(data)),
		),
		(
			crate::jobs::JobKind::Deploy,
			LockKey::App(ApplicationId(worker)),
		),
	] {
		crate::jobs::insert(&fx.db, kind, server, 1, lock)
			.await
			.unwrap();
	}
	let first = crate::jobs::worker::claim(&fx.db, 10, 1).await.unwrap();
	assert_eq!(first.map(|j| j.lock_key), Some(format!("volume:{data}")));
	let second = crate::jobs::worker::claim(&fx.db, 10, 1).await.unwrap();
	assert!(
		second.is_none(),
		"the mounter's deploy ran next to the copy"
	);
}

#[sqlx::test(migrations = false)]
async fn the_migration_keeps_every_volume_under_its_name_and_path(db: PgPool) {
	let upto = |version: i64| sqlx::migrate::Migrator {
		migrations: crate::db::MIGRATOR
			.migrations
			.iter()
			.filter(|m| m.version <= version)
			.cloned()
			.collect(),
		..sqlx::migrate::Migrator::DEFAULT
	};
	crate::tests::empty(&db).await;
	upto(119).run(&db).await.unwrap();
	for sql in [
		"INSERT INTO teams (id, name, slug, logo) VALUES (1, 'T', 't', '')",
		"INSERT INTO projects (id, team_id, name, slug) VALUES (2, 1, 'P', 'p')",
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local)
			VALUES (3, 1, 'local', 'l', '/x', TRUE)",
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
			VALUES (4, 2, 3, 'web', 'web', 'git@h:r.git', 80)",
		"INSERT INTO volumes (id, application_id, name, mount_path) VALUES
			(10, 4, 'podkit-vol-10', '/var/uploads'),
			(11, 4, 'podkit-vol-11', '/a/data'),
			(12, 4, 'podkit-vol-12', '/b/data')",
	] {
		sqlx::query(sql).execute(&db).await.unwrap();
	}

	upto(120).run(&db).await.unwrap();

	let rows: Vec<(String, String, String, i64, bool, bool)> = sqlx::query_as(
		"SELECT v.name, v.label, m.mount_path, v.server_id, v.standalone, m.read_only
		FROM volumes v JOIN volume_mounts m ON m.volume_id = v.id AND m.application_id = 4
		JOIN applications a ON a.id = m.application_id AND a.environment_id = v.environment_id
		ORDER BY v.id",
	)
	.fetch_all(&db)
	.await
	.unwrap();
	let row = |n: &str, label: &str, path: &str| {
		(
			n.to_owned(),
			label.to_owned(),
			path.to_owned(),
			3,
			false,
			false,
		)
	};
	assert_eq!(
		rows,
		[
			row("podkit-vol-10", "web-uploads", "/var/uploads"),
			row("podkit-vol-11", "web-data-11", "/a/data"),
			row("podkit-vol-12", "web-data-12", "/b/data"),
		]
	);

	// Down again: the old shape, unless something cannot be written in it.
	sqlx::query("UPDATE volume_mounts SET read_only = TRUE WHERE volume_id = 10")
		.execute(&db)
		.await
		.unwrap();
	let refused = upto(120).undo(&db, 119).await.unwrap_err().to_string();
	assert!(refused.contains("web-uploads"), "{refused}");
	sqlx::query("UPDATE volume_mounts SET read_only = FALSE")
		.execute(&db)
		.await
		.unwrap();
	upto(120).undo(&db, 119).await.unwrap();
	let old: Vec<(i64, String, String)> =
		sqlx::query_as("SELECT application_id, name, mount_path FROM volumes ORDER BY id LIMIT 1")
			.fetch_all(&db)
			.await
			.unwrap();
	assert_eq!(
		old,
		[(4, "podkit-vol-10".to_owned(), "/var/uploads".to_owned())]
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_move_is_refused_for_a_shared_data_volume_and_not_for_a_file(db: PgPool) {
	let fx = Fx::new(db).await;
	let web = fx.application("web", fx.server).await;
	let worker = fx.application("worker", fx.server).await;
	let file = fx.volume(json!({ "name": "conf", "kind": "file" })).await;
	assert_eq!(fx.attach(web, file, "/conf", true).await.0, StatusCode::OK);
	let facts = async || {
		let app = crate::applications::find_by_id(&fx.db, crate::ids::ApplicationId(web))
			.await
			.unwrap()
			.unwrap();
		crate::moves::service::facts(&fx.db, &app, None, None, false, &[])
			.await
			.unwrap()
	};
	assert_eq!(facts().await.volumes, 0);

	let data = fx
		.volume(json!({ "name": "uploads", "kind": "data", "server_id": fx.server }))
		.await;
	for app in [web, worker] {
		assert_eq!(fx.attach(app, data, "/up", false).await.0, StatusCode::OK);
	}
	let refusals = crate::moves::decide::decide(&facts().await).refusals;
	assert!(
		refusals
			.iter()
			.any(|r| r.contains("uploads (also mounted by worker)")),
		"{refusals:?}"
	);

	let source = fx.source("tank", "per_team", true).await;
	let folder = fx
		.volume(json!({ "name": "library", "kind": "data", "source_id": source, "subpath": "l" }))
		.await;
	assert_eq!(
		fx.attach(web, folder, "/lib", false).await.0,
		StatusCode::OK
	);
	let refusals = crate::moves::decide::decide(&facts().await).refusals;
	assert!(
		refusals
			.iter()
			.any(|r| r.contains("library from a volume source")),
		"{refusals:?}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_mounts_only_a_granted_source_and_only_inside_it(db: PgPool) {
	let fx = Fx::new(db).await;
	let source = fx.source("tank", "per_team", false).await;
	let volume = |subpath: &str| json!({ "name": "files", "kind": "data", "source_id": source, "subpath": subpath });
	let (s, body) = fx.send("POST", "/volumes", Some(volume("web"))).await;
	assert_eq!(s, StatusCode::NOT_FOUND, "ungranted: {body}");
	let (s, body) = fx
		.admin("PUT", &format!("/{source}/grants/{}", fx.team), None)
		.await;
	assert!(s.is_success(), "{body}");
	for bad in ["..", "a/../../b", "/etc", "a:b", ""] {
		let (s, body) = fx.send("POST", "/volumes", Some(volume(bad))).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{bad:?}: {body}");
	}
	let (s, offers) = call(
		&fx.app,
		"GET",
		&format!("/api/v1/teams/{}/volume-sources", fx.team),
		Some(&fx.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{offers}");
	assert_eq!(offers[0]["name"], "tank");
	assert!(!offers.to_string().contains("/srv"), "{offers}");

	let web = fx.application("web", fx.server).await;
	let id = fx.volume(volume("./web//data")).await;
	assert_eq!(fx.attach(web, id, "/data", false).await.0, StatusCode::OK);
	let spec = fx.spec_of(web).await;
	assert_eq!(spec.volumes[0].name, format!("source:{id}"));
	assert_eq!(
		spec.volumes[0].source,
		proto::VolumeSource::HostPath {
			root: "/srv/tank".to_owned(),
			subpath: format!("team-{}/web/data", fx.team),
			relabel: false,
		}
	);
	assert!(!spec.volumes[0].read_only);
	assert_eq!(spec.strategy, proto::Strategy::Recreate);

	// A clone gets a folder beside the original, so it starts empty.
	let environment: i64 = sqlx::query_scalar("SELECT environment_id FROM volumes WHERE id = $1")
		.bind(id)
		.fetch_one(&fx.db)
		.await
		.unwrap();
	let (s, staging) = fx
		.send(
			"POST",
			"/environments",
			Some(json!({ "name": "staging", "slug": "staging" })),
		)
		.await;
	assert!(s.is_success(), "{staging} from {environment}");
	let copy = super::copy(
		&fx.db,
		crate::ids::VolumeId(id),
		crate::ids::EnvironmentId(staging["id"].as_i64().unwrap()),
		true,
	)
	.await
	.unwrap();
	let copied = super::find(&fx.db, copy).await.unwrap().unwrap();
	assert_eq!(copied.subpath, format!("web/data-{copy}"));
	super::delete(&fx.db, copy).await.unwrap();

	for (method, rest) in [
		("DELETE", format!("/{source}")),
		("DELETE", format!("/{source}/grants/{}", fx.team)),
	] {
		let (s, body) = fx.admin(method, &rest, None).await;
		assert_eq!(s, StatusCode::CONFLICT, "{rest}: {body}");
		assert!(body.to_string().contains("files ("), "{body}");
	}
	let (s, _) = fx
		.send("DELETE", &format!("/applications/{web}/volumes/{id}"), None)
		.await;
	assert_eq!(s, StatusCode::OK);
	let (s, body) = fx.send("DELETE", &format!("/volumes/{id}"), None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert!(
		fx.deleted.lock().unwrap().is_empty(),
		"the folder is never removed"
	);
	let (s, body) = fx.admin("DELETE", &format!("/{source}"), None).await;
	assert_eq!(s, StatusCode::OK, "{body}");

	let audit = fx.audit().await;
	for action in [
		"volume_source.create",
		"volume_source.grant",
		"volume_source.delete",
	] {
		assert!(
			audit.iter().any(|(a, _)| a == action),
			"{action}: {audit:?}"
		);
	}
	assert!(
		audit
			.iter()
			.any(|(a, row)| a == "volume.create" && row.contains("tank")),
		"{audit:?}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_sandbox_keeps_its_source_and_its_data_volume_until_its_container_is_gone(db: PgPool) {
	let fx = Fx::new(db).await;
	let source = fx.source("tank", "per_team", true).await;
	let data = fx
		.volume(json!({ "name": "state", "kind": "data", "server_id": fx.server }))
		.await;
	for (id, workspace) in [
		(
			1_i64,
			json!({ "kind": "source", "source_id": source, "path": "/w" }),
		),
		(
			2,
			json!({ "kind": "volume", "volume_id": data, "path": "/w" }),
		),
	] {
		sqlx::query(
			"INSERT INTO sandboxes (id, team_id, server_id, name, image, runtime, network,
				memory_mb, cpu_millis, pids_limit, idle_s, lifetime_s, workspace, expires_at, status, via_token)
			VALUES ($1, $2, $3, 'box', 'alpine', 'crun', 'none', 64, 500, 64, 300, 3600, $4,
				NOW() + INTERVAL '1 hour', 'killed', FALSE)",
		)
		.bind(id)
		.bind(fx.team)
		.bind(fx.server)
		.bind(workspace)
		.execute(&fx.db)
		.await
		.unwrap();
	}
	let grant = format!("/{source}/grants/{}", fx.team);
	let volume = format!("/volumes/{data}");

	let (s, body) = fx.admin("DELETE", &grant, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(body.to_string().contains("sandbox box"), "{body}");
	let (s, body) = fx.send("DELETE", &volume, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");

	sqlx::query("UPDATE sandboxes SET removed = TRUE")
		.execute(&fx.db)
		.await
		.unwrap();
	let (s, body) = fx.admin("DELETE", &grant, None).await;
	assert!(s.is_success(), "{body}");
	let (s, body) = fx.send("DELETE", &volume, None).await;
	assert!(s.is_success(), "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_whole_source_is_read_only_and_a_tmpfs_holds_nothing_back(db: PgPool) {
	let fx = Fx::new(db).await;
	let library = fx.source("media", "whole", true).await;
	let web = fx.application("web", fx.server).await;
	let media = fx
		.volume(json!({ "name": "media", "kind": "data", "source_id": library }))
		.await;
	let scratch = fx
		.volume(json!({ "name": "scratch", "kind": "tmpfs", "size_mb": 64 }))
		.await;
	assert_eq!(
		fx.attach(web, scratch, "/scratch", false).await.0,
		StatusCode::OK
	);
	let alone = fx.spec_of(web).await;
	assert_eq!(
		alone.volumes[0].source,
		proto::VolumeSource::Tmpfs { size_mb: 64 }
	);
	assert_eq!(alone.strategy, proto::Strategy::Rolling);

	assert_eq!(
		fx.attach(web, media, "/media", false).await.0,
		StatusCode::OK
	);
	let spec = fx.spec_of(web).await;
	assert_eq!(spec.volumes[0].path, "/media");
	assert!(spec.volumes[0].read_only);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_cannot_mount_a_volume(db: PgPool) {
	let fx = Fx::new(db).await;
	let source = fx.source("tank", "per_team", true).await;
	let id = fx
		.volume(json!({ "name": "files", "kind": "data", "source_id": source, "subpath": "d" }))
		.await;
	let (s, database) = fx
		.send(
			"POST",
			"/databases",
			Some(json!({ "name": "pg", "engine": "postgres", "server_id": fx.server })),
		)
		.await;
	assert!(s.is_success(), "{database}");
	let database = database["id"].as_i64().unwrap();
	let (s, body) = fx.attach(database, id, "/data", false).await;
	assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_agent_without_the_capability_is_sent_no_sourced_mount(db: PgPool) {
	let fx = Fx::new(db).await;
	let web = fx.application("web", fx.server).await;
	let scratch = fx
		.volume(json!({ "name": "scratch", "kind": "tmpfs", "size_mb": 8 }))
		.await;
	assert_eq!(
		fx.attach(web, scratch, "/scratch", false).await.0,
		StatusCode::OK
	);
	let spec = fx.spec_of(web).await;
	fx.features.lock().unwrap().clear();
	let server = crate::servers::find(&fx.db, crate::ids::ServerId(fx.server))
		.await
		.unwrap()
		.unwrap();
	let client = fx.state.agents.client(&fx.state, &server).await.unwrap();
	let admitted = crate::quotas::guard::deploy(&fx.db, crate::ids::TeamId(fx.team), &spec)
		.await
		.unwrap();
	let Err(refused) = client.deploy(admitted).await else {
		panic!("the deploy went out");
	};
	assert!(refused.to_string().contains("version 0.1.9"), "{refused}");
	assert_eq!(*fx.sent.lock().unwrap(), 0);
}
