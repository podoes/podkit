//! The web terminal: an interactive shell in a running container, over one WebSocket.
//!
//! The agent creates a TTY exec (`create_exec` with `tty` and stdin attached), starts it
//! attached (`start_exec`) and copies bytes both ways. The wire format is in
//! [`proto::TerminalControl`] and [`proto::TerminalNotice`]. Podman's API for this:
//! <https://docs.podman.io/en/latest/_static/api.html#tag/exec-(compat)> (compat
//! `POST /containers/{id}/exec`, `POST /exec/{id}/start`, `POST /exec/{id}/resize`).
//!
//! Closing the socket ends the session: stdin is closed, which makes an interactive shell
//! exit on its own.
//!
//! [`serve_exec`] is the same for a command given by the caller, with or without a TTY.

use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, ResizeExecOptions, StartExecOptions, StartExecResults};
use bytes::Bytes;
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use proto::{
	EXEC_STDERR, EXEC_STDOUT, TERMINAL_MAX_COLS, TERMINAL_MAX_ROWS, TerminalControl, TerminalNotice,
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tracing::{debug, warn};

use crate::podman::{Podman, PodmanError};

/// Picks `bash` when the image has it, else `sh`, and replaces itself with the shell so
/// the exec's process is the shell.
const PICK_SHELL: &str = "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi";

/// The window size to use: `0` or absent falls back to 80x24, big values are clamped.
#[must_use]
pub fn clamp_size(cols: Option<u16>, rows: Option<u16>) -> (u16, u16) {
	let fit =
		|v: Option<u16>, default: u16, max: u16| v.filter(|v| *v > 0).unwrap_or(default).min(max);
	(
		fit(cols, 80, TERMINAL_MAX_COLS),
		fit(rows, 24, TERMINAL_MAX_ROWS),
	)
}

/// How long [`serve_exec`] waits to be told what to run.
const EXEC_WAIT: Duration = Duration::from_secs(30);

/// Creates the TTY exec in `container`; returns its id. Nothing runs until [`serve`].
///
/// # Errors
/// The container is missing (404) or not running (409), or Podman is unreachable.
pub async fn prepare(podman: &Podman, container: &str) -> Result<String, PodmanError> {
	let shell = vec!["sh".to_owned(), "-c".to_owned(), PICK_SHELL.to_owned()];
	create(podman, container, shell, true).await
}

async fn create(
	podman: &Podman,
	container: &str,
	argv: Vec<String>,
	tty: bool,
) -> Result<String, PodmanError> {
	let created = podman
		.docker()
		.create_exec(
			container,
			CreateExecOptions::<String> {
				attach_stdin: Some(true),
				attach_stdout: Some(true),
				attach_stderr: Some(true),
				tty: Some(tty),
				env: tty.then(|| vec!["TERM=xterm-256color".to_owned()]),
				cmd: Some(argv),
				..Default::default()
			},
		)
		.await?;
	Ok(created.id)
}

async fn notice(socket: &mut WebSocket, notice: &TerminalNotice) {
	if let Ok(text) = serde_json::to_string(notice) {
		let _ = socket.send(Message::Text(text.into())).await;
	}
}

/// Runs the session until the shell or the socket ends.
pub async fn serve(podman: Podman, exec_id: String, size: (u16, u16), mut socket: WebSocket) {
	let started = podman
		.docker()
		.start_exec(
			&exec_id,
			Some(StartExecOptions {
				detach: false,
				tty: true,
				output_capacity: None,
			}),
		)
		.await;
	let (mut output, mut input) = match started {
		Ok(StartExecResults::Attached { output, input }) => (output, input),
		Ok(StartExecResults::Detached) => return,
		Err(e) => {
			warn!(error = %e, "terminal: start_exec failed");
			notice(
				&mut socket,
				&TerminalNotice::Error {
					message: "the shell could not start".to_owned(),
				},
			)
			.await;
			return;
		}
	};
	resize(&podman, &exec_id, size.0, size.1).await;

	let mut shell_ended = false;
	loop {
		tokio::select! {
			item = output.next() => match item {
				Some(Ok(LogOutput::Console { message } | LogOutput::StdOut { message } | LogOutput::StdErr { message })) => {
					if socket.send(Message::Binary(message)).await.is_err() {
						break;
					}
				}
				Some(Ok(_)) => {}
				Some(Err(e)) => {
					debug!(error = %e, "terminal: output closed");
					shell_ended = true;
					break;
				}
				None => {
					shell_ended = true;
					break;
				}
			},
			frame = socket.recv() => match frame {
				Some(Ok(Message::Binary(bytes))) => {
					if input.write_all(&bytes).await.is_err() || input.flush().await.is_err() {
						shell_ended = true;
						break;
					}
				}
				Some(Ok(Message::Text(text))) => {
					if let Ok(TerminalControl::Resize { cols, rows }) = serde_json::from_str(&text) {
						let (cols, rows) = clamp_size(Some(cols), Some(rows));
						resize(&podman, &exec_id, cols, rows).await;
					}
				}
				Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
				Some(Ok(Message::Close(_)) | Err(_)) | None => break,
			},
		}
	}
	drop(input);

	if shell_ended {
		let code = exit_code(&podman, &exec_id).await;
		notice(&mut socket, &TerminalNotice::Exit { code }).await;
		let _ = socket
			.send(Message::Close(Some(CloseFrame {
				code: 1000,
				reason: "shell ended".into(),
			})))
			.await;
	}
}

async fn resize(podman: &Podman, exec_id: &str, cols: u16, rows: u16) {
	let result = podman
		.docker()
		.resize_exec(
			exec_id,
			ResizeExecOptions {
				height: rows,
				width: cols,
			},
		)
		.await;
	if let Err(e) = result {
		debug!(error = %e, "terminal: resize failed");
	}
}

/// Waits for [`TerminalControl::Exec`], runs it in `container` and copies both ways until
/// the command ends or the socket does. A command without a TTY outlives a socket that
/// closes early, as with `podman exec`.
pub async fn serve_exec(
	podman: Podman,
	container: String,
	size: (u16, u16),
	mut socket: WebSocket,
) {
	let first = tokio::time::timeout(EXEC_WAIT, async {
		while let Some(Ok(message)) = socket.recv().await {
			if let Message::Text(text) = message {
				return serde_json::from_str(&text).ok();
			}
		}
		None
	})
	.await;
	let Ok(Some(TerminalControl::Exec { argv, tty })) = first else {
		return;
	};
	let started = async {
		let exec_id = create(&podman, &container, argv, tty).await?;
		let started = podman
			.docker()
			.start_exec(
				&exec_id,
				Some(StartExecOptions {
					detach: false,
					tty,
					output_capacity: None,
				}),
			)
			.await?;
		Ok::<_, PodmanError>((exec_id, started))
	}
	.await;
	let (exec_id, mut output, mut input) = match started {
		Ok((exec_id, StartExecResults::Attached { output, input })) => (exec_id, output, input),
		Ok((_, StartExecResults::Detached)) => return,
		Err(e) => {
			debug!(error = %e, "exec: the command could not start");
			let message = format!("the command could not start: {e}");
			notice(&mut socket, &TerminalNotice::Error { message }).await;
			return;
		}
	};
	if tty {
		resize(&podman, &exec_id, size.0, size.1).await;
	}

	// The two directions run apart: a command that is not reading its input must not stop its
	// output from being read, nor the other way round.
	let (mut to_caller, from_caller) = socket.split();
	let feed = feed_exec(&podman, &exec_id, tty, from_caller, &mut input);
	let drain = async {
		while let Some(Ok(item)) = output.next().await {
			let (stream, message) = match item {
				LogOutput::Console { message } | LogOutput::StdOut { message } => {
					(EXEC_STDOUT, message)
				}
				LogOutput::StdErr { message } => (EXEC_STDERR, message),
				LogOutput::StdIn { .. } => continue,
			};
			let mut frame = Vec::with_capacity(message.len() + 1);
			frame.push(stream);
			frame.extend_from_slice(&message);
			if to_caller
				.send(Message::Binary(Bytes::from(frame)))
				.await
				.is_err()
			{
				return false;
			}
		}
		true
	};
	let ended = tokio::select! {
		() = feed => false,
		ended = drain => ended,
	};
	if ended {
		let code = exit_code(&podman, &exec_id).await;
		if let Ok(text) = serde_json::to_string(&TerminalNotice::Exit { code }) {
			let _ = to_caller.send(Message::Text(text.into())).await;
		}
		let _ = to_caller
			.send(Message::Close(Some(CloseFrame {
				code: 1000,
				reason: "command ended".into(),
			})))
			.await;
	}
}

/// Writes what the caller sends into the command, until the caller goes.
async fn feed_exec(
	podman: &Podman,
	exec_id: &str,
	tty: bool,
	mut from_caller: SplitStream<WebSocket>,
	input: &mut (impl AsyncWrite + Unpin),
) {
	let mut open = true;
	while let Some(Ok(message)) = from_caller.next().await {
		match message {
			Message::Binary(bytes) if open => {
				// A command that closed its input still runs: keep listening.
				open = input.write_all(&bytes).await.is_ok() && input.flush().await.is_ok();
			}
			Message::Text(text) => match serde_json::from_str(&text) {
				Ok(TerminalControl::Resize { cols, rows }) if tty => {
					let (cols, rows) = clamp_size(Some(cols), Some(rows));
					resize(podman, exec_id, cols, rows).await;
				}
				// A terminal has no end of input: closing it would take the tty with it.
				Ok(TerminalControl::Eof) if open && !tty => {
					open = false;
					let _ = input.shutdown().await;
				}
				_ => {}
			},
			Message::Close(_) => break,
			Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
		}
	}
}

/// Podman can report the exec as running for a moment after its output closed.
async fn exit_code(podman: &Podman, exec_id: &str) -> Option<i64> {
	for _ in 0..20 {
		let info = podman.docker().inspect_exec(exec_id).await.ok()?;
		if info.running != Some(true) {
			return info.exit_code;
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	None
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn size_defaults_and_clamps() {
		assert_eq!(clamp_size(None, None), (80, 24));
		assert_eq!(clamp_size(Some(0), Some(0)), (80, 24));
		assert_eq!(clamp_size(Some(120), Some(40)), (120, 40));
		assert_eq!(clamp_size(Some(u16::MAX), Some(u16::MAX)), (500, 200));
	}
}
