//! The terminal WebSocket of a running container, as `exec`, `shell` and `connect` use it:
//! bytes both ways, the window size, and the command's exit status.

use futures_util::{SinkExt as _, StreamExt as _};
use reqwest::Upgraded;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::api::{Fail, Result};

/// The first byte of an exec's output frame that is its standard error.
const STDERR: u8 = 2;

/// A command to run instead of the container's shell.
pub struct Exec<'a> {
	/// Run as it is, with no shell in between.
	pub argv: &'a [String],
	/// Whether it gets a terminal.
	pub tty: bool,
}

/// What a session reads and writes.
pub struct Io<O, E> {
	/// Bytes for the container. A closed channel is the end of the input.
	pub input: mpsc::Receiver<Vec<u8>>,
	/// Window sizes, columns and rows, as they change.
	pub resizes: mpsc::Receiver<(u16, u16)>,
	/// The container's output, and all of a terminal's.
	pub output: O,
	/// The standard error of a command without a terminal.
	pub errors: E,
}

fn text(value: &Value) -> Message {
	Message::Text(value.to_string().into())
}

/// Runs a session over `socket` until the shell or command ends; its exit status.
///
/// # Errors
/// What podkit or the agent said, or that the connection closed first.
pub async fn run<O, E>(
	socket: WebSocketStream<Upgraded>,
	command: Option<Exec<'_>>,
	io: Io<O, E>,
) -> Result<i64>
where
	O: AsyncWrite + Unpin,
	E: AsyncWrite + Unpin,
{
	let Io {
		mut input,
		mut resizes,
		mut output,
		mut errors,
	} = io;
	let (mut to, mut from) = socket.split();
	let exec = command.is_some();
	if let Some(Exec { argv, tty }) = command {
		to.send(text(&json!({ "type": "exec", "argv": argv, "tty": tty })))
			.await
			.map_err(|e| Fail::new(format!("could not send the command: {e}")))?;
	}
	// A send that fails is told by what comes back, or by the socket closing.
	let up = async {
		let (mut reading, mut resizing) = (true, true);
		while reading || resizing {
			let message = tokio::select! {
				data = input.recv(), if reading => if let Some(data) = data {
					Message::Binary(data.into())
				} else {
					reading = false;
					if !exec {
						continue;
					}
					text(&json!({ "type": "eof" }))
				},
				size = resizes.recv(), if resizing => if let Some((cols, rows)) = size {
					text(&json!({ "type": "resize", "cols": cols, "rows": rows }))
				} else {
					resizing = false;
					continue;
				},
			};
			if to.send(message).await.is_err() {
				break;
			}
		}
		std::future::pending::<()>().await;
	};
	let down = async {
		let written = |e| Fail::new(format!("could not write the output: {e}"));
		while let Some(Ok(message)) = from.next().await {
			match message {
				Message::Binary(bytes) => {
					let (error, bytes) = match bytes.split_first() {
						Some((stream, rest)) if exec => (*stream == STDERR, rest),
						_ => (false, &bytes[..]),
					};
					if error {
						errors.write_all(bytes).await.map_err(written)?;
						errors.flush().await.map_err(written)?;
					} else {
						output.write_all(bytes).await.map_err(written)?;
						output.flush().await.map_err(written)?;
					}
				}
				Message::Text(notice) => {
					let notice: Value = serde_json::from_str(&notice).unwrap_or_default();
					match notice["type"].as_str() {
						Some("exit") => {
							return notice["code"].as_i64().ok_or_else(|| {
								Fail::new("podkit could not learn the command's exit status")
							});
						}
						Some("error") => {
							return Err(Fail::new(
								notice["message"].as_str().unwrap_or("the terminal failed"),
							));
						}
						_ => {}
					}
				}
				Message::Close(_) => break,
				Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
			}
		}
		Err(Fail::new(
			"the connection to podkit closed before the command finished",
		))
	};
	tokio::select! {
		ended = down => ended,
		() = up => unreachable!("sending never finishes"),
	}
}

/// Standard input as a channel. It is read on a thread of its own: a read in the runtime's
/// pool would keep the process from ending until the next line.
#[must_use]
pub fn stdin() -> mpsc::Receiver<Vec<u8>> {
	let (tx, rx) = mpsc::channel(8);
	std::thread::spawn(move || {
		use std::io::Read as _;
		let mut stdin = std::io::stdin().lock();
		let mut buffer = [0; 16 * 1024];
		loop {
			match stdin.read(&mut buffer) {
				Ok(0) => break,
				Ok(n) => {
					if tx.blocking_send(buffer[..n].to_vec()).is_err() {
						break;
					}
				}
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
				Err(_) => break,
			}
		}
	});
	rx
}

/// The local terminal in raw mode, keys going to the container as they are typed. It is put
/// back when this is dropped, and by the panic hook: a release build aborts, dropping nothing.
#[cfg(unix)]
pub struct Raw {
	saved: String,
}

#[cfg(unix)]
fn stty(args: &[&str]) -> Option<String> {
	let out = std::process::Command::new("stty")
		.args(args)
		.stdin(std::process::Stdio::inherit())
		.output()
		.ok()?;
	out.status
		.success()
		.then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(unix)]
impl Raw {
	/// Puts the terminal on standard input in raw mode.
	///
	/// # Errors
	/// When `stty` cannot.
	pub fn enter() -> Result<Self> {
		let failed = || Fail::new("could not put the terminal in raw mode (is stty installed?)");
		let saved = stty(&["-g"]).ok_or_else(failed)?;
		let restore = saved.clone();
		let previous = std::panic::take_hook();
		std::panic::set_hook(Box::new(move |panic| {
			stty(&[&restore]);
			previous(panic);
		}));
		let raw = Self { saved };
		stty(&["raw", "-echo"]).ok_or_else(failed)?;
		Ok(raw)
	}

	/// The window's columns and rows.
	#[must_use]
	pub fn size() -> Option<(u16, u16)> {
		let size = stty(&["size"])?;
		let (rows, cols) = size.split_once(' ')?;
		Some((cols.parse().ok()?, rows.parse().ok()?))
	}
}

#[cfg(unix)]
impl Drop for Raw {
	fn drop(&mut self) {
		stty(&[&self.saved]);
	}
}

/// Runs a session on this process's terminal or pipes. With `tty` the terminal is raw for as
/// long as it lasts, and put back however it ends, a signal included.
///
/// # Errors
/// As [`run`]; a signal ends it with status 128 plus its number.
pub async fn local(
	socket: WebSocketStream<Upgraded>,
	command: Option<Exec<'_>>,
	tty: bool,
) -> Result<i64> {
	let (resize, resizes) = mpsc::channel(1);
	// A terminal's input is only for a command that has a terminal too.
	let input = if tty || !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
		stdin()
	} else {
		mpsc::channel(1).1
	};
	let io = Io {
		input,
		resizes,
		output: tokio::io::stdout(),
		errors: tokio::io::stderr(),
	};
	if !tty {
		return run(socket, command, io).await;
	}
	raw(socket, command, io, resize).await
}

#[cfg(unix)]
async fn raw<O, E>(
	socket: WebSocketStream<Upgraded>,
	command: Option<Exec<'_>>,
	io: Io<O, E>,
	resize: mpsc::Sender<(u16, u16)>,
) -> Result<i64>
where
	O: AsyncWrite + Unpin,
	E: AsyncWrite + Unpin,
{
	use tokio::signal::unix::{SignalKind, signal};

	let listen = |kind: SignalKind| {
		signal(kind).map_err(|e| Fail::new(format!("could not listen for signals: {e}")))
	};
	// Before raw mode: a signal in between must not leave the terminal raw.
	let mut window = listen(SignalKind::window_change())?;
	let mut hangup = listen(SignalKind::hangup())?;
	let mut interrupt = listen(SignalKind::interrupt())?;
	let mut quit = listen(SignalKind::quit())?;
	let mut terminate = listen(SignalKind::terminate())?;
	let _raw = Raw::enter()?;
	let resizing = async {
		loop {
			window.recv().await;
			if let Some(size) = Raw::size() {
				let _ = resize.send(size).await;
			}
		}
	};
	let signalled = |number: u8| {
		Err(Fail {
			code: 128 + number,
			message: "ended by a signal".to_owned(),
		})
	};
	tokio::select! {
		ended = run(socket, command, io) => ended,
		() = resizing => unreachable!("resizing never finishes"),
		_ = hangup.recv() => signalled(1),
		_ = interrupt.recv() => signalled(2),
		_ = quit.recv() => signalled(3),
		_ = terminate.recv() => signalled(15),
	}
}

#[cfg(not(unix))]
async fn raw<O, E>(
	_: WebSocketStream<Upgraded>,
	_: Option<Exec<'_>>,
	_: Io<O, E>,
	_: mpsc::Sender<(u16, u16)>,
) -> Result<i64>
where
	O: AsyncWrite + Unpin,
	E: AsyncWrite + Unpin,
{
	Err(Fail::usage(
		"an interactive terminal needs Linux or macOS; pipe the input to run a command",
	))
}

/// The window's size to open the session with; 80 by 24 when there is none.
#[must_use]
pub fn window() -> (u16, u16) {
	#[cfg(unix)]
	let size = Raw::size();
	#[cfg(not(unix))]
	let size = None;
	size.unwrap_or((80, 24))
}
