//! `run`, `exec`, `status` and the one-variable commands against a stand-in podkit.

use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use cli::api::Api;
use cli::commands::{Ctx, Target, client_command, status_report};
use cli::config::{Settings, Source};
use cli::session::{self, Exec, Io};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Its owner may reveal and it has `exec`; any other token may only read.
const FULL: &str = "pk_abc_full";

#[derive(Default)]
struct Seen {
	/// The query and the frames of each terminal.
	terminal: Vec<String>,
}

type Shared = Arc<Mutex<Seen>>;

fn full(headers: &HeaderMap) -> bool {
	headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {FULL}"))
}

async fn resolved(headers: HeaderMap) -> Response {
	if !full(&headers) {
		return (
			StatusCode::FORBIDDEN,
			Json(json!({ "error": "this API token lacks the read:sensitive scope" })),
		)
			.into_response();
	}
	Json(
		json!({ "variables": { "GREETING": "hello there", "TOKEN": "hunter2" }, "unresolved": [] }),
	)
	.into_response()
}

async fn terminal(
	State(seen): State<Shared>,
	headers: HeaderMap,
	RawQuery(query): RawQuery,
	ws: WebSocketUpgrade,
) -> Response {
	if !full(&headers) {
		return (
			StatusCode::FORBIDDEN,
			Json(json!({ "error": "this API token lacks the exec scope" })),
		)
			.into_response();
	}
	seen.lock()
		.unwrap()
		.terminal
		.push(query.unwrap_or_default());
	ws.on_upgrade(move |socket| answer(seen, socket))
}

/// Takes the command and its input, then prints the input on stdout, a line on stderr and
/// exits 7.
async fn answer(seen: Shared, mut socket: WebSocket) {
	let mut input = Vec::new();
	while let Some(Ok(message)) = socket.recv().await {
		match message {
			Message::Binary(bytes) => input.extend_from_slice(&bytes),
			Message::Text(text) => {
				seen.lock().unwrap().terminal.push(text.to_string());
				if text.contains("eof") {
					break;
				}
			}
			_ => {}
		}
	}
	for (stream, bytes) in [(1, input), (2, b"oops".to_vec())] {
		let frame = [vec![stream], bytes].concat();
		socket.send(Message::Binary(frame.into())).await.unwrap();
	}
	let exit = json!({ "type": "exit", "code": 7 }).to_string();
	socket.send(Message::Text(exit.into())).await.unwrap();
}

async fn stand_in() -> (String, Shared) {
	let seen = Shared::default();
	let app = "/api/v1/teams/1/projects/2/applications";
	let router = Router::new()
		.route(
			"/api/v1/teams",
			get(async || Json(json!([{ "id": 1, "slug": "t" }]))),
		)
		.route(
			"/api/v1/teams/1/projects",
			get(async || Json(json!([{ "id": 2, "slug": "shop" }]))),
		)
		.route(
			app,
			get(async || Json(json!([{ "id": 3, "slug": "web", "server_id": 9 }]))),
		)
		.route(
			&format!("{app}/3/deployments"),
			get(async || {
				Json(json!([
					{ "id": 5, "status": "running", "commit_sha": "abc", "health": "healthy" },
					{ "id": 4, "status": "stopped", "commit_sha": "old" },
				]))
			}),
		)
		.route(
			"/api/v1/teams/1/projects/2/databases",
			get(async || {
				Json(
					json!([{ "id": 6, "name": "pg", "engine": "postgres", "version": "18",
					"status": "running", "server_id": 9 }]),
				)
			}),
		)
		.route(
			"/api/v1/teams/1/servers",
			get(async || Json(json!([{ "id": 9, "name": "node-1" }]))),
		)
		.route(&format!("{app}/3/env-vars/resolved"), get(resolved))
		.route(
			&format!("{app}/3/env-vars"),
			get(async || Json(json!([{ "id": 8, "application_id": 3, "key": "TOKEN" }]))).post(
				async |State(seen): State<Shared>, body: String| {
					seen.lock().unwrap().terminal.push(body);
					Json(json!({}))
				},
			),
		)
		.route(
			&format!("{app}/3/env-vars/8"),
			delete(async || Json(json!({ "id": 8 }))),
		)
		.route(
			"/api/v1/teams/1/sandboxes",
			get(async || {
				Json(json!([
					{ "id": 40, "name": "box", "status": "killed" },
					{ "id": 41, "name": "box", "status": "running" },
				]))
			}),
		)
		.route(
			"/api/v1/teams/1/sandboxes/41/exec",
			post(async |body: String| {
				let cmd = serde_json::from_str::<Value>(&body).unwrap()["cmd"].clone();
				Json(json!({ "stdout": cmd, "stderr": "warn", "exit_code": 3,
					"timed_out": false, "truncated": false }))
			}),
		)
		.route(
			"/api/v1/teams/1/sandboxes/41/file",
			get(async |State(seen): State<Shared>| seen.lock().unwrap().terminal.concat()).put(
				async |State(seen): State<Shared>, RawQuery(q): RawQuery, body: String| {
					seen.lock()
						.unwrap()
						.terminal
						.push(format!("{}={body}", q.unwrap()));
				},
			),
		)
		.route("/ws/terminal/{resource}", get(terminal))
		.with_state(Arc::clone(&seen));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
	(url, seen)
}

/// The built `podkit`, run against the stand-in; its status, stdout and stderr.
async fn podkit(url: &str, token: &str, args: &[&str], stdin: &str) -> (i32, String, String) {
	let mut command = Command::new(env!("CARGO_BIN_EXE_podkit"));
	command
		.args(args)
		.env("PODKIT_URL", url)
		.env("PODKIT_TOKEN", token)
		.env("PODKIT_CONFIG", "/nonexistent/podkit.json")
		.env_remove("PODKIT_TEAM")
		.env_remove("PODKIT_PROJECT")
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::piped())
		.stderr(std::process::Stdio::piped());
	let stdin = stdin.to_owned();
	tokio::task::spawn_blocking(move || {
		use std::io::Write as _;
		let mut child = command.spawn().unwrap();
		// A command that refuses may be gone before it reads.
		let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
		let out = child.wait_with_output().unwrap();
		(
			out.status.code().unwrap_or(-1),
			String::from_utf8_lossy(&out.stdout).into_owned(),
			String::from_utf8_lossy(&out.stderr).into_owned(),
		)
	})
	.await
	.unwrap()
}

#[tokio::test]
async fn run_gives_the_command_the_variables_and_passes_its_status_on() {
	let (url, _) = stand_in().await;
	let (code, out, err) = podkit(
		&url,
		FULL,
		&[
			"run",
			"web",
			"--",
			"sh",
			"-c",
			"printf %s \"$GREETING\"; cat; exit 5",
		],
		" and stdin",
	)
	.await;
	assert_eq!((code, out.as_str()), (5, "hello there and stdin"), "{err}");
}

#[tokio::test]
async fn run_with_a_token_that_may_not_reveal_runs_nothing_and_prints_no_value() {
	let (url, _) = stand_in().await;
	let (code, out, err) = podkit(
		&url,
		"pk_abc_read",
		&["run", "web", "--", "sh", "-c", "echo ran"],
		"",
	)
	.await;
	assert_eq!((code, out.as_str()), (1, ""));
	assert!(err.contains("read:sensitive"), "{err}");
	assert!(!err.contains("hunter2"), "{err}");
}

#[tokio::test]
async fn exec_sends_the_argv_as_it_is_and_keeps_the_streams_and_status() {
	let (url, seen) = stand_in().await;
	let (code, out, err) = podkit(
		&url,
		FULL,
		&["exec", "web", "--", "sh", "-c", "a  'b'", ""],
		"piped in\n",
	)
	.await;
	assert_eq!(
		(code, out.as_str(), err.as_str()),
		(7, "piped in\n", "oops")
	);
	let seen = seen.lock().unwrap();
	assert_eq!(
		seen.terminal[0],
		"team=1&project=2&cols=80&rows=24&exec=true"
	);
	let command: Value = serde_json::from_str(&seen.terminal[1]).unwrap();
	assert_eq!(
		command,
		json!({ "type": "exec", "argv": ["sh", "-c", "a  'b'", ""], "tty": false })
	);
}

#[tokio::test]
async fn exec_without_the_scope_is_refused_naming_it() {
	let (url, _) = stand_in().await;
	let (code, out, err) = podkit(&url, "pk_abc_read", &["exec", "web", "--", "true"], "").await;
	assert_eq!((code, out.as_str()), (1, ""));
	assert!(
		err.contains("403: this API token lacks the exec scope"),
		"{err}"
	);
}

#[tokio::test]
async fn a_shell_without_a_terminal_is_refused() {
	let (url, _) = stand_in().await;
	let (code, _, err) = podkit(&url, FULL, &["shell", "web"], "ls\n").await;
	assert_eq!(code, 2, "{err}");
}

#[tokio::test]
async fn a_session_writes_each_stream_where_it_belongs() {
	let (url, _) = stand_in().await;
	let api = Api::new(cli::client(), &url, FULL);
	let target = Target {
		resource: "database-6".into(),
		team: 1,
		project: 2,
	};
	let socket = api.socket(&target.path(true, (80, 24))).await.unwrap();
	let argv = client_command("redis").unwrap();
	let (input, receive) = mpsc::channel(1);
	input.send(b"PING\n".to_vec()).await.unwrap();
	drop(input);
	let (mut out, mut errors) = (Vec::new(), Vec::new());
	let code = session::run(
		socket,
		Some(Exec {
			argv: &argv,
			tty: false,
		}),
		Io {
			input: receive,
			resizes: mpsc::channel(1).1,
			output: &mut out,
			errors: &mut errors,
		},
	)
	.await
	.unwrap();
	assert_eq!(
		(code, out.as_slice(), errors.as_slice()),
		(7, &b"PING\n"[..], &b"oops"[..])
	);
}

#[tokio::test]
async fn status_and_variables_as_json() {
	let (url, _) = stand_in().await;
	let ctx = Ctx::new(Settings {
		url: url.clone(),
		url_from: Source::Flag,
		token: Some(FULL.into()),
		token_from: Source::Flag,
		team: None,
		project: None,
	})
	.unwrap();
	assert_eq!(
		status_report(&ctx, &cli::args::Place::default())
			.await
			.unwrap(),
		json!({
			"applications": [{ "project": "shop", "id": 3, "slug": "web", "server": "node-1",
				"deployment": { "id": 5, "status": "running", "commit_sha": "abc", "health": "healthy" } }],
			"databases": [{ "project": "shop", "id": 6, "name": "pg", "engine": "postgres",
				"version": "18", "status": "running", "server": "node-1" }],
		})
	);
	let (code, out, err) = podkit(&url, FULL, &["status", "--json"], "").await;
	assert_eq!(code, 0, "{err}");
	let out: Value = serde_json::from_str(&out).unwrap();
	assert_eq!(out["applications"][0]["slug"], "web");

	let (code, out, err) = podkit(&url, FULL, &["env", "ls", "web", "--json"], "").await;
	assert_eq!(code, 0, "{err}");
	let out: Value = serde_json::from_str(&out).unwrap();
	assert_eq!(
		out,
		json!([{ "id": 8, "application_id": 3, "key": "TOKEN" }])
	);
	let (code, out, _) = podkit(&url, FULL, &["env", "ls", "web"], "").await;
	assert_eq!((code, out.as_str()), (0, "TOKEN\n"));
}

#[tokio::test]
async fn env_set_reads_a_secret_from_stdin_and_unset_names_a_missing_one() {
	let (url, seen) = stand_in().await;
	for arg in ["TOKEN", "TOKEN=-"] {
		let (code, out, err) = podkit(&url, FULL, &["env", "set", "web", arg], "s3cr3t\n").await;
		assert_eq!(code, 0, "{err}");
		assert!(!out.contains("s3cr3t") && !err.contains("s3cr3t"));
	}
	for body in &seen.lock().unwrap().terminal {
		let body: Value = serde_json::from_str(body).unwrap();
		assert_eq!(body, json!({ "key": "TOKEN", "value": "s3cr3t" }));
	}
	let (code, _, err) = podkit(&url, FULL, &["env", "set", "web", "TOKEN"], "").await;
	assert_eq!(code, 2, "{err}");

	let (code, _, err) = podkit(&url, FULL, &["env", "unset", "web", "TOKEN"], "").await;
	assert_eq!(code, 0, "{err}");
	let (code, _, err) = podkit(&url, FULL, &["env", "unset", "web", "NOPE"], "").await;
	assert_eq!(code, 2, "{err}");
}

#[tokio::test]
async fn sandbox_exec_and_cp_reach_the_running_one_of_that_name() {
	let (url, _) = stand_in().await;
	let (code, out, err) = podkit(
		&url,
		FULL,
		&["sandbox", "exec", "box", "--", "ls", "a b"],
		"",
	)
	.await;
	assert_eq!(
		(code, out.as_str(), err.as_str()),
		(3, "'ls' 'a b'", "warn")
	);

	let (code, _, err) = podkit(
		&url,
		FULL,
		&["sandbox", "cp", "-", "box:/tmp/a b"],
		"content",
	)
	.await;
	assert_eq!(code, 0, "{err}");
	let (code, out, err) = podkit(&url, FULL, &["sandbox", "cp", "box:/tmp/a b", "-"], "").await;
	assert_eq!(
		(code, out.as_str()),
		(0, "path=/tmp/a%20b=content"),
		"{err}"
	);
}
