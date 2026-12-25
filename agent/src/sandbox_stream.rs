//! A sandbox command over a WebSocket. The caller sends the command as one text message
//! ([`SandboxExec`]); the output comes in binary messages whose first byte names the stream, and
//! one text message ([`SandboxStreamEnd`]) ends it. Closing the socket kills the command.

use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use proto::sandbox::{SANDBOX_STREAM_STDERR, SANDBOX_STREAM_STDOUT, SandboxExec, SandboxStreamEnd};
use tokio::sync::mpsc;

use crate::podman::Podman;
use crate::sandbox::{self, Chunk};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A caller that takes this long to read one message is gone.
const SEND_TIMEOUT: Duration = Duration::from_mins(1);
/// Pieces waiting to be sent; the command is read no faster than the caller reads.
const WAITING: usize = 16;

async fn say(socket: &mut WebSocket, end: &SandboxStreamEnd) {
	if let Ok(text) = serde_json::to_string(end) {
		let message = Message::Text(text.into());
		let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(message)).await;
	}
}

fn refused(why: impl std::fmt::Display) -> SandboxStreamEnd {
	SandboxStreamEnd {
		exit_code: -1,
		error: Some(why.to_string()),
		..SandboxStreamEnd::default()
	}
}

pub async fn serve(podman: Podman, name: String, mut socket: WebSocket) {
	let first = tokio::time::timeout(REQUEST_TIMEOUT, socket.recv()).await;
	let request: Option<SandboxExec> = match first {
		Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(text.as_str()).ok(),
		_ => None,
	};
	let Some(request) = request else {
		return say(&mut socket, &refused("no command was sent")).await;
	};
	let (sink, mut output) = mpsc::channel::<Chunk>(WAITING);
	// Spawned so that the time limit is kept when the caller goes away.
	let running =
		tokio::spawn(async move { sandbox::exec_stream(&podman, &name, &request, &sink).await });
	loop {
		tokio::select! {
			chunk = output.recv() => {
				let Some(chunk) = chunk else { break };
				let mut message = Vec::with_capacity(chunk.bytes.len() + 1);
				message.push(if chunk.stderr { SANDBOX_STREAM_STDERR } else { SANDBOX_STREAM_STDOUT });
				message.extend_from_slice(&chunk.bytes);
				let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Binary(message.into())));
				if !matches!(sent.await, Ok(Ok(()))) {
					break;
				}
			}
			message = socket.recv() => {
				if matches!(message, None | Some(Err(_) | Ok(Message::Close(_)))) {
					break;
				}
			}
		}
	}
	// The command's reader is gone now; it is killed if it still runs.
	drop(output);
	let end = match running.await {
		Ok(Ok(result)) => SandboxStreamEnd {
			exit_code: result.exit_code,
			timed_out: result.timed_out,
			truncated: result.truncated,
			error: None,
		},
		Ok(Err(e)) => refused(e),
		Err(e) => refused(e),
	};
	say(&mut socket, &end).await;
}
