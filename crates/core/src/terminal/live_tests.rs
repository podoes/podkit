//! The live test of the web terminal: the real agent, in this process, and a real Podman.
//!
//! It needs a Podman API socket of its own, named by `PODKIT_LIVE_PODMAN_SOCKET` (the same
//! convention as `cron_live`), so it never touches the Podman of the person running it:
//!
//! ```text
//! podman --root R --runroot X system service --time=900 unix:///path/podman.sock &
//! PODKIT_LIVE_PODMAN_SOCKET=/path/podman.sock \
//!   cargo test -p podkit-core --all-features -- --ignored terminal_live
//! ```
//!
//! It starts a busybox container, opens a terminal to it through the server's WebSocket
//! (browser side), runs `echo hi` and `stty size`, and exits the shell. `docker.io/library/busybox`
//! is pulled into that Podman when it is not there (a few MB).

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use proto::{TerminalControl, TerminalNotice};
use serde_json::json;
use sqlx::PgPool;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::tests::{call, state, user_with_team};

const IMAGE: &str = "docker.io/library/busybox:latest";

fn socket() -> String {
	// Only reached once the test has found the variable set (see `live_podman_socket`).
	std::env::var("PODKIT_LIVE_PODMAN_SOCKET").unwrap_or_default()
}

fn podman(args: &[&str]) -> std::process::Output {
	let bin = ["podman", "/run/current-system/sw/bin/podman"]
		.into_iter()
		.find(|b| {
			std::process::Command::new(b)
				.arg("--version")
				.output()
				.is_ok()
		})
		.expect("a podman binary");
	std::process::Command::new(bin)
		.arg("--url")
		.arg(format!("unix://{}", socket()))
		.args(args)
		.output()
		.unwrap()
}

/// Reads output frames until `needle` appears in what was printed, or fails after a while.
async fn read_until(
	ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
	printed: &mut String,
	needle: &str,
) {
	let found = tokio::time::timeout(Duration::from_secs(20), async {
		while !printed.contains(needle) {
			match ws.next().await {
				Some(Ok(Message::Binary(b))) => printed.push_str(&String::from_utf8_lossy(&b)),
				Some(Ok(_)) => {}
				other => {
					panic!("the terminal ended early ({other:?}); printed so far: {printed:?}")
				}
			}
		}
	})
	.await;
	assert!(found.is_ok(), "never saw {needle:?}; printed: {printed:?}");
}

/// Runs one command over the server's WebSocket, sending `input` and then its end; the
/// standard output and error, and the exit status.
async fn command(
	addr: std::net::SocketAddr,
	uri: &str,
	token: &str,
	command: String,
	input: &[u8],
) -> (String, String, Option<i64>) {
	let mut req = uri.into_client_request().unwrap();
	req.headers_mut().insert(
		axum::http::header::AUTHORIZATION,
		format!("Bearer {token}").parse().unwrap(),
	);
	let stream = TcpStream::connect(addr).await.unwrap();
	let (ws, _) = tokio_tungstenite::client_async(req, stream).await.unwrap();
	let (mut to, mut from) = ws.split();
	to.send(Message::Text(command.into())).await.unwrap();
	let send = async {
		for chunk in input.chunks(32 * 1024) {
			to.send(Message::Binary(chunk.to_vec().into()))
				.await
				.unwrap();
		}
		let eof = serde_json::to_string(&TerminalControl::Eof).unwrap();
		to.send(Message::Text(eof.into())).await.unwrap();
	};
	let receive = async {
		let (mut out, mut err) = (Vec::new(), Vec::new());
		while let Some(Ok(message)) = from.next().await {
			match message {
				Message::Binary(b) if b[0] == proto::EXEC_STDERR => err.extend_from_slice(&b[1..]),
				Message::Binary(b) => out.extend_from_slice(&b[1..]),
				Message::Text(t) => {
					let code = match serde_json::from_str(t.as_str()).unwrap() {
						TerminalNotice::Exit { code } => code,
						TerminalNotice::Error { message } => panic!("{message}"),
					};
					return (
						String::from_utf8(out).unwrap(),
						String::from_utf8(err).unwrap(),
						code,
					);
				}
				_ => {}
			}
		}
		panic!("closed without a status");
	};
	// A command that exits without reading its input may close first.
	let receive = std::pin::pin!(receive);
	tokio::time::timeout(Duration::from_secs(30), async {
		tokio::select! {
			done = receive => done,
			() = async { send.await; std::future::pending().await } => unreachable!(),
		}
	})
	.await
	.expect("the command did not end")
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "runs a real container in the Podman named by PODKIT_LIVE_PODMAN_SOCKET, pulls busybox"]
async fn terminal_live_echo_hi_comes_back_through_the_websocket(db: PgPool) {
	let state = state(db.clone());
	let Some(socket) = crate::tests::live_podman_socket("terminal_live") else {
		return;
	};
	let podman_agent =
		agent::podman::Podman::connect(&socket).expect("connect to the private podman.sock");
	let data_dir = tempfile::tempdir().unwrap().keep();
	let ctx = Arc::new(agent::Ctx {
		docker: podman_agent.docker().clone(),
		supervisor: agent::supervisor::Supervisor::start(podman_agent.clone(), &data_dir).await,
		data_dir,
		podman_socket: socket.clone(),
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move {
		axum::serve(listener, agent::routes::router(ctx))
			.await
			.unwrap();
	});

	let router = crate::routes::routes(state.clone()).await.unwrap();
	let (token, team) = user_with_team(&router, "alice").await;
	let (_, project) = call(
		&router,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&token),
		Some(json!({ "name": "live", "slug": "live" })),
	)
	.await;
	let project = project["id"].as_i64().unwrap();
	let server = crate::tests::server_id(&db, team).await;
	crate::tests::seed_application_on(&db, project, server).await;

	// The container the terminal opens in: a plain busybox the test starts and removes.
	let name = format!("pk-t-cd3ea927-live-{}", std::process::id());
	let started = podman(&["run", "-d", "--name", &name, IMAGE, "sleep", "600"]);
	assert!(
		started.status.success(),
		"podman run: {}",
		String::from_utf8_lossy(&started.stderr)
	);
	let outcome = std::panic::AssertUnwindSafe(async {
		crate::tests::insert_deployment(&db, 5002, 9001, "running", Some(IMAGE), Some(&name)).await;

		let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = tcp.local_addr().unwrap();
		let app = router.clone();
		tokio::spawn(async move {
			let _ = axum::serve(tcp, app).await;
		});
		let uri_for = |exec: bool| {
			format!(
				"ws://{addr}/ws/terminal/app-5002?team={team}&project={project}&cols=100&rows=30&exec={exec}"
			)
		};
		let uri = uri_for(false);
		let mut req = uri.into_client_request().unwrap();
		req.headers_mut().insert(
			axum::http::header::AUTHORIZATION,
			format!("Bearer {token}").parse().unwrap(),
		);
		req.headers_mut().insert(
			axum::http::header::ORIGIN,
			format!("http://{addr}").parse().unwrap(),
		);
		let stream = TcpStream::connect(addr).await.unwrap();
		let (mut ws, _) = tokio_tungstenite::client_async(req, stream)
			.await
			.expect("the terminal opens");

		let mut printed = String::new();
		// A shell is there when it echoes what is typed. `echo hi` prints hi on a line of its
		// own, after the typed command line has been echoed back by the tty.
		ws.send(Message::Binary(b"echo hi\n".to_vec().into()))
			.await
			.unwrap();
		read_until(&mut ws, &mut printed, "\r\nhi\r\n").await;

		// The size announced when opening is the tty's size, and a resize changes it.
		ws.send(Message::Binary(b"stty size\n".to_vec().into()))
			.await
			.unwrap();
		read_until(&mut ws, &mut printed, "\r\n30 100\r\n").await;
		let resize = serde_json::to_string(&TerminalControl::Resize {
			cols: 120,
			rows: 40,
		})
		.unwrap();
		ws.send(Message::Text(resize.into())).await.unwrap();
		tokio::time::sleep(Duration::from_millis(300)).await;
		ws.send(Message::Binary(b"stty size\n".to_vec().into()))
			.await
			.unwrap();
		read_until(&mut ws, &mut printed, "\r\n40 120\r\n").await;

		// Ending the shell is told to the browser with its status.
		ws.send(Message::Binary(b"exit 3\n".to_vec().into()))
			.await
			.unwrap();
		let notice = tokio::time::timeout(Duration::from_secs(20), async {
			loop {
				match ws.next().await {
					Some(Ok(Message::Text(t))) => {
						break serde_json::from_str::<TerminalNotice>(t.as_str()).unwrap();
					}
					Some(Ok(_)) => {}
					other => panic!("closed without a notice: {other:?}"),
				}
			}
		})
		.await
		.expect("an exit notice");
		assert_eq!(notice, TerminalNotice::Exit { code: Some(3) });

		// A command gets its argv as it is, its input up to the end, both streams apart and
		// its status.
		let exec = |tty: bool, argv: &[&str]| {
			serde_json::to_string(&TerminalControl::Exec {
				argv: argv.iter().map(|a| (*a).to_owned()).collect(),
				tty,
			})
			.unwrap()
		};
		let script = "printf '[%s]' \"$@\"; cat; printf oops >&2; exit 7";
		let large = "x".repeat(4 * 1024 * 1024);
		for (input, argv) in [
			("piped\n", ["sh", "-c", script, "sh", "a  b", "$HOME"]),
			// More than every buffer on the way holds, printed back while it is read.
			(large.as_str(), ["sh", "-c", script, "sh", "a", "b"]),
		] {
			let (stdout, stderr, code) = command(
				addr,
				&uri_for(true),
				&token,
				exec(false, &argv),
				input.as_bytes(),
			)
			.await;
			let echoed = format!("[{}][{}]{input}", argv[4], argv[5]);
			assert_eq!(stdout.len(), echoed.len());
			assert!(stdout == echoed, "the output differs");
			assert_eq!((stderr.as_str(), code), ("oops", Some(7)));
		}
		let (stdout, _, code) = command(
			addr,
			&uri_for(true),
			&token,
			exec(true, &["sh", "-c", "sleep 1; test -t 1 && stty size"]),
			b"",
		)
		.await;
		assert_eq!((stdout.as_str(), code), ("30 100\r\n", Some(0)));

		// Start and end are in the audit log.
		let mut actions: Vec<String> = Vec::new();
		for _ in 0..100 {
			actions = sqlx::query_scalar(
				"SELECT action FROM audit_events WHERE action LIKE 'terminal.%' ORDER BY id",
			)
			.fetch_all(&db)
			.await
			.unwrap();
			if actions.len() == 8 {
				break;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		// The shell and the three commands. An end is written after its socket closed, so it may
		// follow the next start.
		actions.sort();
		assert_eq!(
			actions,
			[["terminal.end"; 4], ["terminal.start"; 4]].concat()
		);
		let reason: String =
			sqlx::query_scalar("SELECT DISTINCT end_reason FROM terminal_sessions")
				.fetch_one(&db)
				.await
				.unwrap();
		assert_eq!(reason, "exited");
	});
	let result = futures_util::FutureExt::catch_unwind(outcome).await;
	let _ = podman(&["rm", "-f", &name]);
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}
