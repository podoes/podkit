//! The web terminal end to end, against a fake agent: who may open it (session, permission,
//! tenancy, origin, token scope), what crosses the socket, and what is written down.
//!
//! The pump's own cases (resize clamping, idle timeout, transcript cap) are in `pump.rs`;
//! here the pieces are wired through the real routes and a real WebSocket.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use proto::TerminalControl;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;

use crate::tests::{self, call, db_test, notifications_ui::add_member, user_with_team};

/// What the fake agent saw: the request line of each connection, and each text frame.
#[derive(Default)]
struct AgentLog {
	uris: Vec<String>,
	texts: Vec<String>,
}

struct World {
	app: Router,
	db: PgPool,
	session: String,
	team: i64,
	project: i64,
	log: Arc<Mutex<AgentLog>>,
}

const CONTAINER: &str = "ctr-terminal-1";

type Handshake =
	Result<tokio_tungstenite::WebSocketStream<TcpStream>, tokio_tungstenite::tungstenite::Error>;

/// Serves the routes on a real port and opens the terminal at `uri` as `bearer`.
pub(crate) async fn handshake(app: &Router, uri: &str, bearer: &str) -> Handshake {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let app = app.clone();
	tokio::spawn(async move {
		let _ = axum::serve(listener, app).await;
	});
	let mut req = format!("ws://{addr}{uri}").into_client_request().unwrap();
	req.headers_mut().insert(
		header::AUTHORIZATION,
		format!("Bearer {bearer}").parse().unwrap(),
	);
	req.headers_mut()
		.insert(header::ORIGIN, format!("http://{addr}").parse().unwrap());
	let stream = TcpStream::connect(addr).await?;
	tokio_tungstenite::client_async(req, stream)
		.await
		.map(|(ws, _)| ws)
}

impl World {
	/// Alice owns a team with one project and an application (5002) whose newest deployment
	/// is running in `CONTAINER`; a fake agent answers on the local server's socket.
	async fn new(db: PgPool) -> Self {
		let mut state = tests::state(db.clone());
		state.access_recheck = Duration::from_millis(50);
		let socket = state.config.local_agent_socket.clone();
		let app = crate::routes::routes(state).await.unwrap();
		let (session, team) = user_with_team(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&session),
			Some(json!({ "name": "Web", "slug": "web" })),
		)
		.await;
		assert!(s.is_success(), "project: {s}");
		let project = project["id"].as_i64().unwrap();
		let server = tests::server_id(&db, team).await;
		tests::seed_application_on(&db, project, server).await;
		tests::insert_deployment(&db, 5002, 9001, "running", Some("img"), Some(CONTAINER)).await;

		let log = Arc::new(Mutex::new(AgentLog::default()));
		fake_agent(&socket, Arc::clone(&log));
		Self {
			app,
			db,
			session,
			team,
			project,
			log,
		}
	}

	fn path(&self) -> String {
		format!(
			"/ws/terminal/app-5002?team={}&project={}&cols=100&rows=30",
			self.team, self.project
		)
	}

	/// A plain `GET` of a terminal path (no upgrade): what the guards answer.
	async fn get(&self, uri: &str, bearer: Option<&str>, headers: &[(&str, &str)]) -> StatusCode {
		let mut req = Request::builder().method("GET").uri(uri);
		if let Some(t) = bearer {
			req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
		}
		for (k, v) in headers {
			req = req.header(*k, *v);
		}
		self.app
			.clone()
			.oneshot(req.body(Body::empty()).unwrap())
			.await
			.unwrap()
			.status()
	}

	async fn open(&self, uri: &str, bearer: &str) -> Handshake {
		handshake(&self.app, uri, bearer).await
	}

	async fn actions(&self) -> Vec<String> {
		sqlx::query_scalar(
			"SELECT action FROM audit_events WHERE action LIKE 'terminal.%' ORDER BY id",
		)
		.fetch_all(&self.db)
		.await
		.unwrap()
	}

	/// Waits for the session's end to be written (it happens after the socket closes).
	async fn wait_for_end(&self) {
		for _ in 0..100 {
			if self.actions().await.iter().any(|a| a == "terminal.end") {
				return;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
		panic!("the session never ended");
	}
}

/// Listens on `socket` and plays the agent: every binary frame comes back as `out:<bytes>`,
/// text frames are recorded.
/// The handshake callback's `Err` type is fixed by tungstenite's `Callback` trait.
#[allow(clippy::result_large_err)]
fn fake_agent(socket: &std::path::Path, log: Arc<Mutex<AgentLog>>) {
	let listener = UnixListener::bind(socket).unwrap();
	tokio::spawn(async move {
		loop {
			let Ok((stream, _)) = listener.accept().await else {
				return;
			};
			let log = Arc::clone(&log);
			tokio::spawn(async move {
				let uri = Arc::new(Mutex::new(String::new()));
				let seen = Arc::clone(&uri);
				let ws = tokio_tungstenite::accept_hdr_async(
					stream,
					move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
					      resp| {
						*seen.lock().unwrap() = req.uri().to_string();
						Ok(resp)
					},
				)
				.await;
				let Ok(mut ws) = ws else { return };
				let line = uri.lock().unwrap().clone();
				log.lock().unwrap().uris.push(line);
				while let Some(Ok(frame)) = ws.next().await {
					match frame {
						Message::Binary(b) => {
							let mut out = b"out:".to_vec();
							out.extend_from_slice(&b);
							if ws.send(Message::Binary(out.into())).await.is_err() {
								return;
							}
						}
						Message::Text(t) => log.lock().unwrap().texts.push(t.as_str().to_owned()),
						Message::Close(_) => return,
						_ => {}
					}
				}
			});
		}
	});
}

// --- who may open it ---------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_open_terminal_ends_once_the_role_no_longer_allows_it(db: PgPool) {
	let w = World::new(db).await;
	let (bob, _) = user_with_team(&w.app, "bob").await;
	add_member(&w.db, w.team, "bob").await;
	user_with_team(&w.app, "carol").await;
	let carol = tests::user_id(&w.db, "carol").await;
	let bob_id = tests::user_id(&w.db, "bob").await;
	tests::join_as_project_reader(&w.db, w.team, carol, 88001).await;
	sqlx::query(
		"INSERT INTO role_permissions (role_id, permission_id) SELECT 88001, id FROM permissions
		WHERE (action = 'create' AND resource = 'terminal')
			OR (action = 'read' AND resource = 'application')",
	)
	.execute(&w.db)
	.await
	.unwrap();
	let set_role = async |role: i64| {
		sqlx::query("UPDATE team_members SET role_id = $1 WHERE team_id = $2 AND user_id = $3")
			.bind(role)
			.bind(w.team)
			.bind(bob_id)
			.execute(&w.db)
			.await
			.unwrap();
	};

	// The terminal permission and the application's: losing either ends it.
	for (action, resource) in [("create", "terminal"), ("read", "application")] {
		set_role(1).await;
		let mut ws = w.open(&w.path(), &bob).await.expect("opens");
		set_role(88001).await;
		assert!(
			tokio::time::timeout(Duration::from_millis(400), ws.next())
				.await
				.is_err(),
			"ended on a role that allows it"
		);
		tests::revoke_permission(&w.db, 88001, action, resource).await;
		tokio::time::timeout(Duration::from_secs(5), async {
			while let Some(Ok(frame)) = ws.next().await {
				if matches!(frame, Message::Close(_)) {
					break;
				}
			}
		})
		.await
		.unwrap_or_else(|_| panic!("the terminal outlived {action} {resource}"));
		sqlx::query(
			"INSERT INTO role_permissions (role_id, permission_id)
			SELECT 88001, id FROM permissions WHERE action = $1 AND resource = $2",
		)
		.bind(action)
		.bind(resource)
		.execute(&w.db)
		.await
		.unwrap();
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn no_session_is_401(db: PgPool) {
	let w = World::new(db).await;
	assert_eq!(w.get(&w.path(), None, &[]).await, StatusCode::UNAUTHORIZED);
	assert_eq!(
		w.get(&w.path(), Some("not-a-session"), &[]).await,
		StatusCode::UNAUTHORIZED
	);
	assert!(w.actions().await.is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_member_without_the_permission_is_403(db: PgPool) {
	let w = World::new(db).await;
	let (bob, _) = user_with_team(&w.app, "bob").await;
	add_member(&w.db, w.team, "bob").await;
	assert_eq!(
		w.get(&w.path(), Some(&bob), &[]).await,
		StatusCode::FORBIDDEN
	);
	assert!(w.actions().await.is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn another_teams_member_gets_404_for_every_way_in(db: PgPool) {
	let w = World::new(db).await;
	let (bob, bob_team) = user_with_team(&w.app, "bob").await;
	// Alice's team, which bob is not in.
	assert_eq!(
		w.get(&w.path(), Some(&bob), &[]).await,
		StatusCode::NOT_FOUND
	);
	// His own team, but alice's project and application.
	let own = format!(
		"/ws/terminal/app-5002?team={bob_team}&project={}",
		w.project
	);
	assert_eq!(w.get(&own, Some(&bob), &[]).await, StatusCode::NOT_FOUND);
	// A path that is no resource at all is the same answer.
	for bad in ["app-x", "host-1", "stack-1", "app-0"] {
		let uri = format!("/ws/terminal/{bad}?team={}&project={}", w.team, w.project);
		assert_eq!(
			w.get(&uri, Some(&w.session), &[]).await,
			StatusCode::NOT_FOUND,
			"{bad}"
		);
	}
	assert!(w.actions().await.is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_wrong_origin_is_403_before_anything_else(db: PgPool) {
	let w = World::new(db).await;
	// A good session, from another site.
	let cross = [("host", "podkit.test"), ("origin", "https://evil.example")];
	assert_eq!(
		w.get(&w.path(), Some(&w.session), &cross).await,
		StatusCode::FORBIDDEN
	);
	// Even with no session at all, the origin is what is refused first.
	assert_eq!(w.get(&w.path(), None, &cross).await, StatusCode::FORBIDDEN);
	// The browser says it is another site and sends no origin.
	let site = [("host", "podkit.test"), ("sec-fetch-site", "cross-site")];
	assert_eq!(
		w.get(&w.path(), Some(&w.session), &site).await,
		StatusCode::FORBIDDEN
	);
	// The same site passes the guard (and is then only refused for not being an upgrade).
	let same = [("host", "podkit.test"), ("origin", "http://podkit.test")];
	assert_ne!(
		w.get(&w.path(), Some(&w.session), &same).await,
		StatusCode::FORBIDDEN
	);
	assert!(w.actions().await.is_empty());
}

/// Makes an API token of `session`'s user and returns its secret and id.
async fn make_token(w: &World, session: &str, name: &str, scopes: Value) -> (String, i64) {
	let (s, made) = call(
		&w.app,
		"POST",
		&format!("/api/v1/teams/{}/api-tokens", w.team),
		Some(session),
		Some(json!({ "name": name, "scopes": scopes })),
	)
	.await;
	assert!(s.is_success(), "{s} {made}");
	(
		made["secret"].as_str().unwrap().to_owned(),
		made["id"].as_i64().unwrap(),
	)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_api_token_needs_exec(db: PgPool) {
	let w = World::new(db).await;
	let (write, _) = make_token(
		&w,
		&w.session,
		"narrow",
		json!(["read:sensitive", "write", "deploy", "delete"]),
	)
	.await;
	let refused = w
		.app
		.clone()
		.oneshot(
			Request::builder()
				.uri(w.path())
				.header(header::AUTHORIZATION, format!("Bearer {write}"))
				.body(Body::empty())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	let body = axum::body::to_bytes(refused.into_body(), 1024)
		.await
		.unwrap();
	assert!(
		String::from_utf8_lossy(&body).contains("lacks the exec scope"),
		"{body:?}"
	);
	assert!(w.actions().await.is_empty());

	let (exec, _) = make_token(&w, &w.session, "shells", json!(["exec"])).await;
	let mut ws = w.open(&w.path(), &exec).await.expect("an exec token opens");
	ws.close(None).await.unwrap();
	w.wait_for_end().await;

	// A root token gets in, and the audit log says a token did it.
	let (root, _) = make_token(&w, &w.session, "full", json!(["root"])).await;
	let mut ws = w.open(&w.path(), &root).await.expect("root token opens");
	ws.close(None).await.unwrap();
	w.wait_for_end().await;
	let token: Option<i64> = sqlx::query_scalar(
		"SELECT actor_token_id FROM audit_events WHERE action = 'terminal.start' LIMIT 1",
	)
	.fetch_one(&w.db)
	.await
	.unwrap();
	assert!(token.is_some(), "a token session is logged with its token");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_project_limited_token_opens_no_sandbox_by_naming_its_project(db: PgPool) {
	let w = World::new(db).await;
	let token = async |name: &str, projects: Value| {
		let (s, made) = call(
			&w.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", w.team),
			Some(&w.session),
			Some(json!({ "name": name, "scopes": ["root"], "project_ids": projects })),
		)
		.await;
		assert!(s.is_success(), "{s} {made}");
		made["secret"].as_str().unwrap().to_owned()
	};
	sqlx::query(
		"INSERT INTO sandboxes (id, team_id, server_id, name, image, runtime, network, memory_mb,
			cpu_millis, pids_limit, idle_s, lifetime_s, expires_at, status, via_token, workspace)
		SELECT 77, $1, id, 'box', 'alpine', 'crun', 'none', 64, 500, 64, 300, 3600,
			NOW() + INTERVAL '1 hour', 'running', FALSE, '{\"kind\":\"none\"}'
		FROM servers WHERE team_id = $1",
	)
	.bind(w.team)
	.execute(&w.db)
	.await
	.unwrap();
	let uri = format!(
		"/ws/terminal/sandbox-77?team={}&project={}",
		w.team, w.project
	);
	let limited = token("limited", json!([w.project])).await;
	let refused = w.open(&uri, &limited).await;
	assert!(
		matches!(&refused, Err(tokio_tungstenite::tungstenite::Error::Http(r))
			if r.status() == StatusCode::NOT_FOUND),
		"{:?}",
		refused.map(drop)
	);
	let unlimited = token("whole team", json!([])).await;
	w.open(&uri, &unlimited)
		.await
		.expect("the team's token opens it");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_stopped_application_is_a_409(db: PgPool) {
	let w = World::new(db).await;
	tests::set_deployment_status(&w.db, 9001, "stopped").await;
	assert_eq!(
		w.get(&w.path(), Some(&w.session), &[]).await,
		StatusCode::CONFLICT
	);
	assert!(w.actions().await.is_empty());
}

// --- a session ---------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn bytes_and_resizes_cross_and_start_and_end_are_audited(db: PgPool) {
	let w = World::new(db).await;
	let mut ws = w.open(&w.path(), &w.session).await.expect("opens");

	ws.send(Message::Binary(b"echo hi\n".to_vec().into()))
		.await
		.unwrap();
	let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(reply, Message::Binary(b"out:echo hi\n".to_vec().into()));

	// A resize reaches the agent, clamped; other text does not.
	let resize = serde_json::to_string(&TerminalControl::Resize {
		cols: 9999,
		rows: 40,
	})
	.unwrap();
	ws.send(Message::Text(resize.into())).await.unwrap();
	ws.send(Message::Text("{\"type\":\"rm -rf\"}".into()))
		.await
		.unwrap();
	ws.send(Message::Binary(b"x".to_vec().into()))
		.await
		.unwrap();
	let _ = ws.next().await; // the echo of "x": the text frames before it were handled
	ws.close(None).await.unwrap();
	w.wait_for_end().await;

	{
		let seen = w.log.lock().unwrap();
		assert_eq!(seen.uris.len(), 1);
		assert!(
			seen.uris[0].contains(&format!("/v1/containers/{CONTAINER}/terminal")),
			"{:?}",
			seen.uris
		);
		assert!(seen.uris[0].contains("cols=100") && seen.uris[0].contains("rows=30"));
		assert_eq!(seen.texts.len(), 1, "{:?}", seen.texts);
		let sent: TerminalControl = serde_json::from_str(&seen.texts[0]).unwrap();
		let TerminalControl::Resize { cols, rows } = sent else {
			panic!("not a resize: {sent:?}");
		};
		assert_eq!(rows, 40);
		assert!((1..=proto::TERMINAL_MAX_COLS).contains(&cols), "{cols}");
	}

	// Start, then end; both name the person and the resource; no keystrokes anywhere.
	assert_eq!(w.actions().await, ["terminal.start", "terminal.end"]);
	let rows: Vec<(String, Value, Option<i64>, String)> = sqlx::query_as(
		"SELECT action, diff, actor_user_id, summary FROM audit_events
		 WHERE action LIKE 'terminal.%' ORDER BY id",
	)
	.fetch_all(&w.db)
	.await
	.unwrap();
	let alice = tests::user_id(&w.db, "alice").await;
	for (_, _, actor, _) in &rows {
		assert_eq!(*actor, Some(alice));
	}
	assert_eq!(rows[0].3, "Opened terminal in application Pinned");
	assert_eq!(rows[1].3, "Closed terminal in application Pinned");
	assert_eq!(rows[1].1["reason"], "closed");
	assert!(rows[1].1["bytes_typed"].as_i64().unwrap() >= 9);
	assert!(
		!format!("{rows:?}").contains("echo hi"),
		"keystrokes reached the log"
	);

	// The session row is closed and, with recording off, keeps no transcript.
	let (reason, transcript): (String, Option<Vec<u8>>) =
		sqlx::query_as("SELECT end_reason, transcript FROM terminal_sessions WHERE team_id = $1")
			.bind(w.team)
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(reason, "closed");
	assert!(transcript.is_none());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_team_option_records_the_output(db: PgPool) {
	let w = World::new(db).await;
	let (s, _) = call(
		&w.app,
		"PUT",
		&format!("/api/v1/teams/{}/terminal/recording", w.team),
		Some(&w.session),
		Some(json!({ "enabled": true })),
	)
	.await;
	assert_eq!(s, StatusCode::OK);

	let mut ws = w.open(&w.path(), &w.session).await.unwrap();
	ws.send(Message::Binary(b"typed\n".to_vec().into()))
		.await
		.unwrap();
	let _ = ws.next().await;
	ws.close(None).await.unwrap();
	w.wait_for_end().await;

	let (_, sessions) = call(
		&w.app,
		"GET",
		&format!("/api/v1/teams/{}/terminal/sessions", w.team),
		Some(&w.session),
		None,
	)
	.await;
	assert_eq!(sessions[0]["has_transcript"], true, "{sessions}");
	let id = sessions[0]["id"].as_i64().unwrap();
	let resp = w
		.app
		.clone()
		.oneshot(
			Request::builder()
				.uri(format!(
					"/api/v1/teams/{}/terminal/sessions/{id}/transcript",
					w.team
				))
				.header(header::AUTHORIZATION, format!("Bearer {}", w.session))
				.body(Body::empty())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(resp.status(), StatusCode::OK);
	let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
		.await
		.unwrap();
	// The recorder keeps what came from the container (the fake echoes with a prefix).
	assert_eq!(String::from_utf8_lossy(&body), "out:typed\n");

	// Turning it on and reading it back were both audited.
	let actions = w.actions().await;
	assert!(
		actions.contains(&"terminal.transcript".to_owned()),
		"{actions:?}"
	);
	let on: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'terminal.record'")
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(on, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn only_someone_who_may_update_the_team_changes_the_option(db: PgPool) {
	let w = World::new(db).await;
	let (bob, _) = user_with_team(&w.app, "bob").await;
	add_member(&w.db, w.team, "bob").await;
	let uri = format!("/api/v1/teams/{}/terminal/recording", w.team);
	let (s, _) = call(
		&w.app,
		"PUT",
		&uri,
		Some(&bob),
		Some(json!({ "enabled": true })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, on) = call(&w.app, "GET", &uri, Some(&bob), None).await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(on["enabled"], false);
	// A stranger cannot even see it.
	let (carol, _) = user_with_team(&w.app, "carol").await;
	let (s, _) = call(&w.app, "GET", &uri, Some(&carol), None).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_terminal_opens_in_its_container(db: PgPool) {
	let w = World::new(db).await;
	tests::seed_app_and_database(&w.db, w.team, w.project).await;
	tests::dbs::set_state(&w.db, 6001, "running", Some("dbctr")).await;
	let uri = format!(
		"/ws/terminal/database-6001?team={}&project={}",
		w.team, w.project
	);
	let mut ws = w.open(&uri, &w.session).await.unwrap();
	ws.send(Message::Binary(b"\n".to_vec().into()))
		.await
		.unwrap();
	let _ = ws.next().await;
	ws.close(None).await.unwrap();
	w.wait_for_end().await;
	let uris = w.log.lock().unwrap().uris.clone();
	assert!(
		uris[0].contains("/v1/containers/dbctr/terminal"),
		"{uris:?}"
	);
	let summary: String =
		sqlx::query_scalar("SELECT summary FROM audit_events WHERE action = 'terminal.start'")
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(summary, "Opened terminal in database orders");
}

/// The notice an open terminal is ended with, or a panic when it stays open.
async fn ended_with(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>) -> String {
	tokio::time::timeout(Duration::from_secs(5), async {
		while let Some(Ok(frame)) = ws.next().await {
			if let Message::Text(t) = frame {
				return t.as_str().to_owned();
			}
		}
		String::new()
	})
	.await
	.expect("the terminal stayed open")
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_tokens_terminal_ends_when_the_token_is_revoked(db: PgPool) {
	let w = World::new(db).await;
	let (secret, id) = make_token(&w, &w.session, "shells", json!(["exec"])).await;
	let mut ws = w.open(&w.path(), &secret).await.expect("opens");
	let (s, body) = call(
		&w.app,
		"DELETE",
		&format!("/api/v1/teams/{}/api-tokens/{id}", w.team),
		Some(&w.session),
		None,
	)
	.await;
	assert!(s.is_success(), "{s} {body}");
	let notice = ended_with(&mut ws).await;
	assert!(notice.contains("has ended"), "{notice}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_tokens_terminal_ends_when_its_owner_loses_the_permission(db: PgPool) {
	let w = World::new(db).await;
	let (bob, _) = user_with_team(&w.app, "bob").await;
	add_member(&w.db, w.team, "bob").await;
	let set_role = |role: i64| {
		sqlx::query(
			"UPDATE team_members SET role_id = $1
			WHERE team_id = $2 AND user_id = (SELECT id FROM users WHERE name = 'bob')",
		)
		.bind(role)
		.bind(w.team)
		.execute(&w.db)
	};
	set_role(3).await.unwrap();
	let (secret, _) = make_token(&w, &bob, "shells", json!(["exec"])).await;
	let mut ws = w.open(&w.path(), &secret).await.expect("an admin opens");
	set_role(2).await.unwrap();
	let notice = ended_with(&mut ws).await;
	assert!(notice.contains("has ended"), "{notice}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_command_on_an_old_agent_is_refused_naming_the_server_and_version(db: PgPool) {
	let state = tests::state(db.clone());
	let socket = state.config.local_agent_socket.clone();
	let app = crate::routes::routes(state).await.unwrap();
	let agent = Router::new().route(
		"/v1/health",
		axum::routing::get(|| async {
			axum::Json(json!({ "version": "0.1.9", "podman_version": "5", "features": [] }))
		}),
	);
	let listener = UnixListener::bind(&socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
	let (session, team) = user_with_team(&app, "alice").await;
	let (_, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&session),
		Some(json!({ "name": "Web", "slug": "web" })),
	)
	.await;
	let project = project["id"].as_i64().unwrap();
	let server = tests::server_id(&db, team).await;
	tests::seed_application_on(&db, project, server).await;
	tests::insert_deployment(&db, 5002, 9001, "running", Some("img"), Some(CONTAINER)).await;

	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let mut req =
		format!("ws://{addr}/ws/terminal/app-5002?team={team}&project={project}&exec=true")
			.into_client_request()
			.unwrap();
	req.headers_mut().insert(
		header::AUTHORIZATION,
		format!("Bearer {session}").parse().unwrap(),
	);
	let stream = TcpStream::connect(addr).await.unwrap();
	let Err(tokio_tungstenite::tungstenite::Error::Http(refused)) =
		tokio_tungstenite::client_async(req, stream).await
	else {
		panic!("the command socket opened");
	};
	assert_eq!(refused.status(), StatusCode::CONFLICT);
	let body = String::from_utf8_lossy(refused.body().as_deref().unwrap_or_default()).into_owned();
	assert!(
		body.contains("version 0.1.9") && body.contains("server local"),
		"{body}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_exec_token_reaches_no_sandbox_and_no_host_container(db: PgPool) {
	let w = World::new(db).await;
	let (exec, _) = make_token(&w, &w.session, "shells", json!(["exec"])).await;
	for resource in ["sandbox-9".to_owned(), format!("host-1-{}", "a".repeat(64))] {
		let uri = format!("/ws/terminal/{resource}?team={}", w.team);
		let refused = w
			.app
			.clone()
			.oneshot(
				Request::builder()
					.uri(uri)
					.header(header::AUTHORIZATION, format!("Bearer {exec}"))
					.body(Body::empty())
					.unwrap(),
			)
			.await
			.unwrap();
		assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{resource}");
		let body = axum::body::to_bytes(refused.into_body(), 1024)
			.await
			.unwrap();
		assert!(
			String::from_utf8_lossy(&body).contains("lacks the root scope"),
			"{resource}: {body:?}"
		);
	}
	assert!(w.actions().await.is_empty());
}
