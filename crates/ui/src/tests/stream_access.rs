//! Every long-lived stream, open in a member's hands, ends once that member is removed from
//! the team, once their account is suspended, and once their role no longer allows it. The agent's logs and answers
//! never end by themselves, so only the access check can close them.

use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::testing::{HOST, ui_login};
use crate::tests::{
	PgPool, call, db_test, insert_deployment, join_as_project_reader, join_by_invite, project_id,
	seed_app_and_database, seed_model, server_id, signup, state, user_id, user_with_team,
};
use podkit_core::ids::JobId;
use podkit_core::logs::JobLog;
use podkit_core::state::AppState;

/// One NDJSON line, then silence for good.
fn hanging(event: &Value) -> impl IntoResponse + use<> {
	let first = Ok::<_, Infallible>(Bytes::from(format!("{event}\n")));
	(
		[(header::CONTENT_TYPE, "application/x-ndjson")],
		Body::from_stream(stream::iter([first]).chain(stream::pending())),
	)
}

fn fake_agent(state: &AppState) {
	let router = Router::new()
		.route(
			"/v1/containers/{id}/logs",
			get(|| async {
				hanging(&json!({ "type": "log", "stream": "stdout", "line": "hello" }))
			}),
		)
		.route(
			"/v1/gateway/config",
			put(|| async { axum::Json(json!({})) }),
		)
		.route(
			"/v1/gateway/chat",
			post(|| async {
				let chunk = json!({ "choices": [{ "delta": { "content": "hello" } }] });
				let line = json!({ "data": chunk.to_string() }).to_string();
				hanging(&json!({ "type": "log", "stream": "stdout", "line": line }))
			}),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
}

/// One stream to open: what it is, how to ask, and what it says last.
struct Ask {
	name: &'static str,
	uri: String,
	/// `POST` with these signals (the playground); `GET` without.
	signals: Option<Value>,
	/// The page's cookie, or the API's bearer token.
	page: bool,
	ends_with: &'static str,
}

struct Setup {
	app: Router,
	db: PgPool,
	/// alice, who owns the team and is the instance administrator.
	owner: String,
	team: i64,
	token: String,
	cookie: String,
	asks: Vec<Ask>,
	/// Keeps the deploy job's log open, so it is followed.
	_job: JobLog,
}

impl Setup {
	#[allow(clippy::too_many_lines, reason = "one team with one of each resource")]
	async fn new(db: PgPool) -> Self {
		let mut state = state(db.clone());
		state.access_recheck = Duration::from_millis(50);
		fake_agent(&state);
		let app = crate::routes(state.clone()).await.unwrap();
		let (owner, team) = user_with_team(&app, "alice").await;
		let token = signup(&app, "bob").await;
		join_by_invite(&app, &owner, team, &token, "bob@example.com", 4).await;
		let cookie = ui_login(&app, "bob").await;

		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&owner),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let project = project_id(&db, "web").await;
		let server = server_id(&db, team).await;
		crate::tests::execute(&db, "UPDATE servers SET status = 'active'").await;
		seed_app_and_database(&db, team, project).await;
		crate::tests::execute(
			&db,
			"UPDATE databases SET status = 'running', container_id = 'c1' WHERE id = 6001",
		)
		.await;
		insert_deployment(&db, 5001, 9001, "running", Some("img"), Some("c1")).await;
		crate::tests::execute(
			&db,
			"INSERT INTO jobs (id, kind, server_id, target_id, lock_key, status)
			SELECT 77, 'deploy', server_id, 9001, 'app:5001', 'running'
			FROM applications WHERE id = 5001",
		)
		.await;
		let job = state.logs.open(JobId(77)).await.unwrap();
		let (s, stack) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects/{project}/stacks"),
			Some(&owner),
			Some(json!({
				"name": "shop", "server_id": server,
				"compose_yaml": "services:\n  web:\n    image: nginx:1.28\n",
			})),
		)
		.await;
		assert!(s.is_success(), "{stack}");
		let stack = crate::tests::scalar(&db, "SELECT id FROM stacks", None).await;
		crate::tests::execute(
			&db,
			"UPDATE stack_services SET status = 'running', container_id = 'c1'",
		)
		.await;
		let (_, model) = seed_model(&db, team, project, "chat", "running", Some("c1")).await;

		let api = format!("/api/v1/teams/{team}/projects/{project}");
		let ui = format!("/teams/{team}/projects/{project}");
		let log = |name, uri: String| Ask {
			name,
			uri,
			signals: None,
			page: false,
			ends_with: "event: end",
		};
		let live = |name, uri: String| Ask {
			name,
			uri,
			signals: None,
			page: true,
			ends_with: r#""_live":false"#,
		};
		let asks = vec![
			log("application log", format!("{api}/applications/5001/logs")),
			log("database log", format!("{api}/databases/6001/logs")),
			log(
				"stack log",
				format!("{api}/stacks/{stack}/services/web/logs"),
			),
			log("model log", format!("{api}/models/{model}/logs")),
			log(
				"job log",
				format!("{api}/applications/5001/deployments/9001/build-logs"),
			),
			live(
				"application log page",
				format!("{ui}/apps/5001/logs/stream"),
			),
			live(
				"database log page",
				format!("{ui}/databases/6001/logs/stream"),
			),
			live(
				"stack log page",
				format!("{ui}/stacks/{stack}/logs/stream?service=web"),
			),
			live("model log page", format!("{ui}/models/{model}/logs")),
			live(
				"job log page",
				format!("{ui}/apps/5001/deployments/9001/log"),
			),
			live(
				"stored log tail",
				format!("/teams/{team}/logs/stream?tail=1"),
			),
			Ask {
				name: "playground answer",
				uri: format!("{ui}/models/{model}/chat"),
				signals: Some(json!({ "prompt": "hi", "chat": [] })),
				page: true,
				// The answer is cut off where it is: the stream just closes.
				ends_with: "hello",
			},
		];
		Self {
			app,
			db,
			owner,
			team,
			token,
			cookie,
			asks,
			_job: job,
		}
	}

	/// Opens one stream as bob and reads it to its end in a task.
	async fn open(&self, ask: &Ask) -> JoinHandle<String> {
		let mut request = Request::builder().uri(&ask.uri).header(header::HOST, HOST);
		request = if ask.page {
			request.header(header::COOKIE, &self.cookie)
		} else {
			request.header(header::AUTHORIZATION, format!("Bearer {}", self.token))
		};
		let body = match &ask.signals {
			Some(signals) => {
				request = request
					.method("POST")
					.header(header::ORIGIN, format!("http://{HOST}"))
					.header(header::CONTENT_TYPE, "application/json")
					.header("datastar-request", "true");
				Body::from(signals.to_string())
			}
			None => Body::empty(),
		};
		let response = self
			.app
			.clone()
			.oneshot(request.body(body).unwrap())
			.await
			.unwrap();
		assert_eq!(response.status(), StatusCode::OK, "{}", ask.name);
		tokio::spawn(async move {
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
				.await
				.unwrap();
			String::from_utf8(bytes.to_vec()).unwrap()
		})
	}

	/// Every stream stays open while bob may read it and ends once `revoke` has run.
	async fn every_stream_ends(&self, revoke: impl Future<Output = ()>) {
		let mut open = Vec::new();
		for ask in &self.asks {
			open.push((ask, self.open(ask).await));
		}
		// Several rechecks' worth: a stream that ends now ended for no reason.
		tokio::time::sleep(Duration::from_millis(400)).await;
		for (ask, reader) in &open {
			assert!(!reader.is_finished(), "{} ended on its own", ask.name);
		}
		revoke.await;
		for (ask, reader) in open {
			let text = tokio::time::timeout(Duration::from_secs(10), reader)
				.await
				.unwrap_or_else(|_| panic!("{} outlived the access", ask.name))
				.unwrap();
			assert!(text.contains(ask.ends_with), "{}: {text}", ask.name);
		}
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_stream_ends_when_its_reader_is_removed_from_the_team(db: PgPool) {
	let s = Setup::new(db).await;
	s.every_stream_ends(async {
		let bob = user_id(&s.db, "bob").await;
		let (status, body) = call(
			&s.app,
			"DELETE",
			&format!("/api/v1/teams/{}/members/{bob}", s.team),
			Some(&s.owner),
			None,
		)
		.await;
		assert!(status.is_success(), "{body}");
	})
	.await;
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_stream_ends_when_its_reader_is_suspended(db: PgPool) {
	let s = Setup::new(db).await;
	s.every_stream_ends(async {
		let bob = user_id(&s.db, "bob").await;
		let (status, body) = call(
			&s.app,
			"POST",
			&format!("/api/v1/instance/users/{bob}/suspend"),
			Some(&s.owner),
			None,
		)
		.await;
		assert!(status.is_success(), "{body}");
	})
	.await;
}

/// Gives bob a new role that may read projects and nothing else.
async fn demote(db: &PgPool, team: i64) {
	let app = crate::routes(state(db.clone())).await.unwrap();
	signup(&app, "carol").await;
	join_as_project_reader(db, team, user_id(db, "carol").await, 88001).await;
	crate::tests::execute(
		db,
		"UPDATE team_members SET role_id = 88001
		WHERE user_id = (SELECT id FROM users WHERE name = 'bob')",
	)
	.await;
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn every_stream_ends_when_its_readers_role_no_longer_allows_it(db: PgPool) {
	let s = Setup::new(db).await;
	s.every_stream_ends(demote(&s.db, s.team)).await;
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_stream_stays_while_the_new_role_still_allows_it(db: PgPool) {
	let s = Setup::new(db).await;
	let reader = s.open(&s.asks[0]).await;
	// From Developer to Viewer, which still reads applications.
	crate::tests::execute(
		&s.db,
		"UPDATE team_members SET role_id = 5
		WHERE user_id = (SELECT id FROM users WHERE name = 'bob')",
	)
	.await;
	tokio::time::sleep(Duration::from_millis(400)).await;
	assert!(
		!reader.is_finished(),
		"{} ended on a role that allows it",
		s.asks[0].name
	);
	reader.abort();
}
