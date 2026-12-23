//! Moves and drains through the API: what the plan says, what a move and a drain queue, the
//! refusals, the draining mark keeping new resources off a server, and a move cut off after
//! its switch being put back. Nothing here reaches an agent: the jobs are only queued, and
//! the parts that copy images and volumes need two live servers (see `docs/api.md`).
//!
//! `cargo test -p podkit-core -- moves`

use std::time::Duration;

use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::ids::MoveId;
use crate::jobs::JobFailure;
use crate::state::AppState;
use crate::tests::volume_backups::{BUCKET, fake_s3, ndjson};
use crate::tests::{call, count, db_test, state, user_with_team};

struct Setup {
	app: Router,
	state: AppState,
	db: PgPool,
	token: String,
	team: i64,
	project: i64,
	/// The team's own server, where applications are made.
	from: i64,
	/// A second server, active.
	to: i64,
}

impl Setup {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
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
		assert!(s.is_success(), "create project: {s}");
		let (_, servers) = call(
			&app,
			"GET",
			&format!("/api/v1/teams/{team}/servers"),
			Some(&token),
			None,
		)
		.await;
		let from = servers[0]["id"].as_i64().unwrap();
		sqlx::query("UPDATE servers SET status = 'active' WHERE id = $1")
			.bind(from)
			.execute(&db)
			.await
			.unwrap();
		let to = crypto::generate_id();
		let key = crate::tests::seed_key(&db, team, "node-02 key").await;
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id,
				podman_socket_path, is_local, status)
			VALUES ($1, $2, 'node-02', '203.0.113.2', 'root', $3, '/run/podman.sock', FALSE, 'active')",
		)
		.bind(to)
		.bind(team)
		.bind(key)
		.execute(&db)
		.await
		.unwrap();
		Self {
			app,
			state,
			db,
			token,
			team,
			project: project["id"].as_i64().unwrap(),
			from,
			to,
		}
	}

	fn apps(&self) -> String {
		format!(
			"/api/v1/teams/{}/projects/{}/applications",
			self.team, self.project
		)
	}

	async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
		call(&self.app, method, path, Some(&self.token), body).await
	}

	/// An image application on the team's own server.
	async fn application(&self, slug: &str) -> i64 {
		let (s, body) = self
			.call(
				"POST",
				&self.apps(),
				Some(json!({
					"name": slug, "slug": slug, "server_id": self.from,
					"image": "traefik/whoami:v1", "container_port": 80,
				})),
			)
			.await;
		assert!(s.is_success(), "create {slug}: {s} {body}");
		body["id"].as_i64().unwrap()
	}

	/// A deployment of `app` that is live now.
	async fn running(&self, app: i64) {
		sqlx::query(
			"INSERT INTO deployments (id, application_id, status, image_tag, container_id)
			VALUES ($1, $2, 'running', 'docker.io/traefik/whoami@sha256:abc', 'c0')",
		)
		.bind(crypto::generate_id())
		.bind(app)
		.execute(&self.db)
		.await
		.unwrap();
	}

	async fn move_to(&self, app: i64, body: Value) -> (StatusCode, Value) {
		self.call("POST", &format!("{}/{app}/move", self.apps()), Some(body))
			.await
	}

	fn drain(&self, server: i64) -> String {
		format!("/api/v1/teams/{}/servers/{server}/drain", self.team)
	}
}

async fn scalar_i64(db: &PgPool, sql: &'static str, id: i64) -> i64 {
	sqlx::query_scalar(sql)
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_plan_judges_every_other_server(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.application("web").await;
	s.running(app).await;
	let (st, plan) = s
		.call("GET", &format!("{}/{app}/move", s.apps()), None)
		.await;
	assert_eq!(st, StatusCode::OK, "{plan}");
	assert_eq!(plan["server"]["id"], json!(s.from));
	let candidates = plan["candidates"].as_array().unwrap();
	assert_eq!(candidates.len(), 1, "{plan}");
	let c = &candidates[0];
	assert_eq!(c["server"]["id"], json!(s.to));
	assert_eq!(c["movable"], json!(true), "{c}");
	assert_eq!(c["method"], json!("redeploy"));
	assert!(c["downtime"].as_str().unwrap().starts_with("Next to none"));
	assert!(
		c["warnings"]
			.as_array()
			.unwrap()
			.iter()
			.any(|w| w.as_str().unwrap().contains("web.203-0-113-2.sslip.io")),
		"{c}"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_move_is_queued_once_and_audited(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.application("web").await;
	s.running(app).await;
	let (st, mv) = s.move_to(app, json!({ "server_id": s.to })).await;
	assert_eq!(st, StatusCode::ACCEPTED, "{mv}");
	assert_eq!(mv["status"], json!("queued"));
	assert_eq!(mv["method"], json!("redeploy"));
	assert_eq!(mv["to_server"], json!("node-02"));
	let id = mv["id"].as_i64().unwrap();
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT COUNT(*) FROM jobs WHERE kind = 'application_move' AND target_id = $1",
			id
		)
		.await,
		1
	);
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT COUNT(*) FROM audit_events WHERE action = 'app.move' AND target_id = $1",
			app
		)
		.await,
		1
	);
	// The application has not moved yet: the job does that.
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT server_id FROM applications WHERE id = $1",
			app
		)
		.await,
		s.from
	);

	// A second move, and any deploy, wait for this one.
	let (st, _) = s.move_to(app, json!({ "server_id": s.to })).await;
	assert_eq!(st, StatusCode::CONFLICT);
	let (st, body) = s
		.call("POST", &format!("{}/{app}/deployments", s.apps()), None)
		.await;
	assert_eq!(st, StatusCode::CONFLICT, "{body}");

	let (st, history) = s
		.call("GET", &format!("{}/{app}/moves", s.apps()), None)
		.await;
	assert_eq!(st, StatusCode::OK);
	assert_eq!(history[0]["id"], json!(id));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn refusals_say_why(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.application("web").await;

	// Its own server.
	let (st, body) = s.move_to(app, json!({ "server_id": s.from })).await;
	assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

	// A target that is not ready.
	sqlx::query("UPDATE servers SET status = 'unreachable' WHERE id = $1")
		.bind(s.to)
		.execute(&s.db)
		.await
		.unwrap();
	let (st, body) = s.move_to(app, json!({ "server_id": s.to })).await;
	assert_eq!(st, StatusCode::BAD_REQUEST);
	assert!(body.to_string().contains("not ready"), "{body}");
	sqlx::query("UPDATE servers SET status = 'active' WHERE id = $1")
		.bind(s.to)
		.execute(&s.db)
		.await
		.unwrap();

	// Volumes without a destination.
	sqlx::query(
		"INSERT INTO volumes (id, application_id, name, mount_path) VALUES ($1, $2, 'podkit-vol-1', '/data')",
	)
	.bind(crypto::generate_id())
	.bind(app)
	.execute(&s.db)
	.await
	.unwrap();
	let (st, body) = s.move_to(app, json!({ "server_id": s.to })).await;
	assert_eq!(st, StatusCode::BAD_REQUEST);
	assert!(body.to_string().contains("backup destination"), "{body}");

	// A server that is not the team's is not found.
	let (st, _) = s.move_to(app, json!({ "server_id": 424_242 })).await;
	assert_eq!(st, StatusCode::NOT_FOUND);
	assert_eq!(count(&s.db, "application_moves").await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_read_token_cannot_move(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.application("web").await;
	let (_, made) = s
		.call(
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", s.team),
			Some(json!({ "name": "ro", "scopes": ["read"] })),
		)
		.await;
	let token = made["secret"].as_str().unwrap();
	let path = format!("{}/{app}/move", s.apps());
	let (st, _) = call(&s.app, "GET", &path, Some(token), None).await;
	assert_eq!(st, StatusCode::OK);
	let (st, _) = call(
		&s.app,
		"POST",
		&path,
		Some(token),
		Some(json!({ "server_id": s.to })),
	)
	.await;
	assert_eq!(st, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn draining_keeps_new_resources_off_and_queues_one_drain(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.application("web").await;
	s.running(app).await;

	let (st, plan) = s
		.call(
			"GET",
			&format!("{}?target_server_id={}", s.drain(s.from), s.to),
			None,
		)
		.await;
	assert_eq!(st, StatusCode::OK, "{plan}");
	assert_eq!(plan["items"][0]["kind"], json!("application"));
	assert_eq!(plan["items"][0]["outcome"], json!("pending"));
	assert_eq!(plan["items"][0]["verdict"]["method"], json!("redeploy"));

	let (st, drain) = s
		.call(
			"POST",
			&s.drain(s.from),
			Some(json!({ "target_server_id": s.to })),
		)
		.await;
	assert_eq!(st, StatusCode::ACCEPTED, "{drain}");
	assert_eq!(drain["status"], json!("queued"));
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT COUNT(*) FROM jobs WHERE kind = 'server_drain' AND target_id = $1",
			drain["id"].as_i64().unwrap()
		)
		.await,
		1
	);
	let (st, _) = s
		.call(
			"POST",
			&s.drain(s.from),
			Some(json!({ "target_server_id": s.to })),
		)
		.await;
	assert_eq!(st, StatusCode::CONFLICT);

	// Nothing new goes to a draining server, and nothing moves to one either.
	let (st, body) = s
		.call(
			"POST",
			&s.apps(),
			Some(json!({
				"name": "api", "slug": "api", "server_id": s.from,
				"image": "traefik/whoami:v1", "container_port": 80,
			})),
		)
		.await;
	assert_eq!(st, StatusCode::CONFLICT, "{body}");
	let (st, _) = s
		.call(
			"POST",
			&s.drain(s.to),
			Some(json!({ "target_server_id": s.from })),
		)
		.await;
	assert_eq!(st, StatusCode::BAD_REQUEST);

	let (st, _) = s
		.call(
			"POST",
			&format!("/api/v1/teams/{}/servers/{}/undrain", s.team, s.from),
			None,
		)
		.await;
	assert_eq!(st, StatusCode::OK);
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT COUNT(*) FROM servers WHERE id = $1 AND draining_since IS NOT NULL",
			s.from
		)
		.await,
		0
	);
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT COUNT(*) FROM audit_events
			WHERE action IN ('server.drain', 'server.undrain') AND target_id = $1",
			s.from
		)
		.await,
		2
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_move_cut_off_after_its_switch_is_put_back(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.application("web").await;
	let (_, mv) = s.move_to(app, json!({ "server_id": s.to })).await;
	let id = mv["id"].as_i64().unwrap();
	let switched = crate::moves::switch(
		&s.db,
		MoveId(id),
		crate::ids::ApplicationId(app),
		crate::ids::ServerId(s.from),
		crate::ids::ServerId(s.to),
	)
	.await
	.unwrap();
	assert!(switched);
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT server_id FROM applications WHERE id = $1",
			app
		)
		.await,
		s.to
	);

	crate::moves::fail_move(
		&s.state,
		id,
		&JobFailure::Failed("interrupted: podkit restarted".to_owned()),
	)
	.await
	.unwrap();
	assert_eq!(
		scalar_i64(
			&s.db,
			"SELECT server_id FROM applications WHERE id = $1",
			app
		)
		.await,
		s.from
	);
	let (status, step): (String, String) =
		sqlx::query_as("SELECT status, step FROM application_moves WHERE id = $1")
			.bind(id)
			.fetch_one(&s.db)
			.await
			.unwrap();
	assert_eq!(status, "failed");
	assert!(step.contains("put back"), "{step}");
}

/// One socket playing the agent of both (local) servers: health, deploys, the image relay of a
/// redeploy and the removal of the old container.
fn fake_agent(state: &AppState) {
	const IMAGE: &str = "sha256:abc";
	let done = json!({
		"type": "deployed", "container_id": "c1", "commit_sha": null,
		"image": "docker.io/traefik/whoami@sha256:0000000000000000000000000000000000000000000000000000000000000001",
	});
	let agent = Router::new()
		.route(
			"/v1/health",
			get(|| async {
				Json(proto::Health {
					version: "0.1.3".to_owned(),
					podman_version: "6".to_owned(),
					features: vec![proto::FEATURE_EGRESS.to_owned()],
					rootless: None,
					egress: None,
				})
			}),
		)
		.route(
			"/v1/deploy",
			post(move |_: Bytes| async move {
				(
					[(header::CONTENT_TYPE, "application/x-ndjson")],
					format!("{done}\n"),
				)
			}),
		)
		.route(
			"/v1/containers/{id}/{action}",
			post(|| async { StatusCode::NO_CONTENT }),
		)
		.route(
			"/v1/volume-backups/dump",
			post(|| async {
				ndjson(
					&[json!({ "type": "volume_dumped", "path": "/agent/1.tar.gz",
					"size": 12, "sha256": "ab".repeat(32), "entries": 1, "raw_bytes": 12 })],
				)
			}),
		)
		.route(
			"/v1/volume-backups/upload",
			post(|body: Bytes| async move {
				let req: Value = serde_json::from_slice(&body).unwrap();
				let parts = req["urls"].as_array().unwrap().len();
				ndjson(&[json!({ "type": "parts_uploaded", "etags": vec!["\"e\""; parts] })])
			}),
		)
		.route(
			"/v1/volume-backups/restore",
			post(|| async { ndjson(&[json!({ "type": "done" })]) }),
		)
		.route(
			"/v1/images/export",
			get(|| async { ([(proto::IMAGE_ID_HEADER, IMAGE)], "archive") }),
		)
		.route(
			"/v1/images/import",
			post(|_: Bytes| async { Json(json!({ "image_id": IMAGE })) }),
		)
		.route(
			"/v1/services/{name}",
			delete(|| async { StatusCode::NO_CONTENT }),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
}

/// An image application of `team` on `server` with a live deployment.
async fn running_application(
	app: &Router,
	db: &PgPool,
	borrower: i64,
	bob: &str,
	from: i64,
) -> i64 {
	let (s, project) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{borrower}/projects"),
		Some(bob),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	let (s, theirs) = call(
		app,
		"POST",
		&format!(
			"/api/v1/teams/{borrower}/projects/{}/applications",
			project["id"]
		),
		Some(bob),
		Some(json!({
			"name": "who", "slug": "who", "server_id": from,
			"image": "traefik/whoami:v1", "container_port": 80,
		})),
	)
	.await;
	assert!(s.is_success(), "{theirs}");
	let theirs = theirs["id"].as_i64().unwrap();
	sqlx::query(
		"INSERT INTO deployments (id, application_id, status, image_tag, container_id)
		VALUES ($1, $2, 'running', 'docker.io/traefik/whoami@sha256:abc', 'c0')",
	)
	.bind(crypto::generate_id())
	.bind(theirs)
	.execute(db)
	.await
	.unwrap();
	theirs
}

/// Gives `app` a volume and `team` a backup destination; returns the destination.
async fn volume_with_destination(db: &PgPool, app: i64, team: i64) -> i64 {
	sqlx::query(
		"INSERT INTO volumes (id, application_id, name, mount_path) VALUES ($1, $2, 'podkit-vol-1', '/data')",
	)
	.bind(crypto::generate_id())
	.bind(app)
	.execute(db)
	.await
	.unwrap();
	let destination = crypto::generate_id();
	sqlx::query(
		"INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, access_key_id, secret_access_key)
		VALUES ($1, $2, 'vault', 'http://127.0.0.1:9', 'us-east-1', 'b', 'k', 's')",
	)
	.bind(destination)
	.bind(team)
	.execute(db)
	.await
	.unwrap();
	destination
}

/// How a drain of a lent server ended.
struct Drained {
	borrower: i64,
	status: String,
	report: Value,
	/// Where the borrowing team's application is now.
	server: i64,
	from: i64,
	to: i64,
}

/// What the borrowing team's application has to copy.
enum Volume {
	None,
	/// A volume, and only the lender has a backup destination.
	LendersDestinationOnly,
	/// A volume whose team chose a destination of its own for it.
	WithOwnDestination,
}

/// Gives `team` a destination on a fake object store and chooses it for its volume.
async fn choose_own_destination(
	app: &Router,
	state: &AppState,
	team: i64,
	token: &str,
	theirs: i64,
) {
	let db = &state.db;
	let s3 = fake_s3().await;
	let target = crypto::generate_id();
	sqlx::query(
		"INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, path_style,
			access_key_id, secret_access_key)
		VALUES ($1, $2, 'own', $3, 'us-east-1', $4, TRUE, 'k', $5)",
	)
	.bind(target)
	.bind(team)
	.bind(format!("http://127.0.0.1:{}", s3.port))
	.bind(BUCKET)
	.bind(state.secrets.encrypt("secret").unwrap())
	.execute(db)
	.await
	.unwrap();
	let (project, volume): (i64, i64) = sqlx::query_as(
		"SELECT a.project_id, v.id FROM volumes v JOIN applications a ON a.id = v.application_id
		WHERE a.id = $1",
	)
	.bind(theirs)
	.fetch_one(db)
	.await
	.unwrap();
	let (s, policy) = call(
		app,
		"PUT",
		&format!(
			"/api/v1/teams/{team}/projects/{project}/applications/{theirs}/volumes/{volume}/backups/settings"
		),
		Some(token),
		Some(json!({ "target_id": target })),
	)
	.await;
	assert!(s.is_success(), "{policy}");
}

/// alice lends bob's team the server his application runs on, and the target as well when
/// `target_lent`, then drains the first onto the second.
async fn drain_lent_server(db: PgPool, target_lent: bool, volume: Volume) -> Drained {
	let state = state(db.clone());
	fake_agent(&state);
	let app = crate::routes::routes(state.clone()).await.unwrap();
	let (alice, lender) = user_with_team(&app, "alice").await;
	let (bob, borrower) = user_with_team(&app, "bob").await;
	let from = crate::tests::local_server_id(&db, lender).await;
	sqlx::query("UPDATE servers SET status = 'active' WHERE id = $1")
		.bind(from)
		.execute(&db)
		.await
		.unwrap();
	let to = crypto::generate_id();
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
		SELECT $1, team_id, 'node-02', hostname, podman_socket_path, TRUE, 'active'
		FROM servers WHERE id = $2",
	)
	.bind(to)
	.bind(from)
	.execute(&db)
	.await
	.unwrap();
	for server in if target_lent {
		vec![from, to]
	} else {
		vec![from]
	} {
		sqlx::query("INSERT INTO server_grants (server_id, team_id) VALUES ($1, $2)")
			.bind(server)
			.bind(borrower)
			.execute(&db)
			.await
			.unwrap();
	}
	let theirs = running_application(&app, &db, borrower, &bob, from).await;
	let mut body = json!({ "target_server_id": to });
	if !matches!(volume, Volume::None) {
		body["backup_target_id"] = json!(volume_with_destination(&db, theirs, lender).await);
	}
	if matches!(volume, Volume::WithOwnDestination) {
		choose_own_destination(&app, &state, borrower, &bob, theirs).await;
	}

	let (s, drain) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{lender}/servers/{from}/drain"),
		Some(&alice),
		Some(body),
	)
	.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{drain}");

	let stop = CancellationToken::new();
	let dispatcher = tokio::spawn(crate::jobs::worker::run_dispatcher(
		state.clone(),
		stop.clone(),
	));
	let (status, report) = tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			let row: (String, Value) =
				sqlx::query_as("SELECT status, report FROM server_drains WHERE id = $1")
					.bind(drain["id"].as_i64().unwrap())
					.fetch_one(&db)
					.await
					.unwrap();
			if !matches!(row.0.as_str(), "queued" | "running") {
				break row;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("the drain ends");
	stop.cancel();
	dispatcher.await.unwrap();

	let server = scalar_i64(
		&db,
		"SELECT server_id FROM applications WHERE id = $1",
		theirs,
	)
	.await;
	Drained {
		borrower,
		status,
		report,
		server,
		from,
		to,
	}
}

/// The Owner of a team that lends a server drains it: the borrowing team's application moves,
/// though the person draining, who the deploy is queued for, is not in that team.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn draining_a_lent_server_moves_the_borrowing_teams_application(db: PgPool) {
	let d = drain_lent_server(db, true, Volume::None).await;
	assert_eq!(d.server, d.to, "drain {}: {}", d.status, d.report);
}

/// The borrowing team was never lent the target: its application is not put there.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn draining_does_not_move_an_application_to_a_server_its_team_may_not_use(db: PgPool) {
	let d = drain_lent_server(db, false, Volume::None).await;
	assert_eq!(d.server, d.from, "drain {}: {}", d.status, d.report);
	let detail = d.report[0]["detail"].as_str().unwrap_or_default();
	assert!(
		detail.contains("may not use the new server"),
		"{}",
		d.report
	);
}

/// A borrowed application's volumes go through its own team's destination, from the lent
/// server to the new one; the destination the lender picked for the drain stays unused.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn draining_moves_a_borrowed_application_with_volumes_through_its_own_destination(
	db: PgPool,
) {
	let d = drain_lent_server(db.clone(), true, Volume::WithOwnDestination).await;
	assert_eq!(d.server, d.to, "drain {}: {}", d.status, d.report);
	let used: Vec<(i64,)> = sqlx::query_as(
		"SELECT t.team_id FROM volume_backups b JOIN backup_targets t ON t.id = b.target_id
		WHERE b.status = 'succeeded'",
	)
	.fetch_all(&db)
	.await
	.unwrap();
	assert_eq!(used, [(d.borrower,)]);
	let restored = scalar_i64(
		&db,
		"SELECT COUNT(*) FROM volume_restores WHERE status = 'succeeded' AND $1 > 0",
		1,
	)
	.await;
	assert_eq!(restored, 1);
}

/// Without a destination of its own it stays, and is told why: the lender's destination is
/// never used for another team's data.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn draining_does_not_use_the_lenders_destination_for_a_borrowed_applications_volumes(
	db: PgPool,
) {
	let d = drain_lent_server(db.clone(), true, Volume::LendersDestinationOnly).await;
	assert_eq!(d.server, d.from, "drain {}: {}", d.status, d.report);
	let detail = d.report[0]["detail"].as_str().unwrap_or_default();
	assert!(detail.contains("own backup destinations"), "{}", d.report);
	assert_eq!(count(&db, "volume_backups").await, 0);
}
