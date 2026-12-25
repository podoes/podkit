use super::{Deserialize, Serialize};

/// The web terminal speaks WebSocket on both hops (browser to server, server to agent):
/// **binary** frames are the raw terminal bytes (keystrokes towards the container, output
/// towards the browser), **text** frames are JSON: [`TerminalControl`] towards the
/// container, [`TerminalNotice`] towards the browser.
///
/// Agent route: `GET /v1/containers/{id}/terminal?cols=<n>&rows=<n>`.
///
/// `GET /v1/containers/{id}/command?cols=<n>&rows=<n>` ([`FEATURE_TERMINAL_EXEC`]) runs a command
/// instead of a shell: the first frame towards the container is [`TerminalControl::Exec`],
/// and every binary frame from it starts with one byte, [`EXEC_STDOUT`] or [`EXEC_STDERR`].
/// The argv travels in a frame, not in the URL, which proxies log.
pub const TERMINAL_MAX_COLS: u16 = 500;

/// See [`TERMINAL_MAX_COLS`].
pub const TERMINAL_MAX_ROWS: u16 = 200;

/// The first byte of an exec's output frame: standard output, or all of a TTY's.
pub const EXEC_STDOUT: u8 = 1;

/// The first byte of an exec's output frame: standard error of a command without a TTY.
pub const EXEC_STDERR: u8 = 2;

/// A control message from the browser, as a JSON text frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalControl {
	/// The terminal changed size.
	Resize {
		/// Width in characters.
		cols: u16,
		/// Height in lines.
		rows: u16,
	},
	/// The command of an exec, its first frame.
	Exec {
		/// Run as it is: no shell joins or splits it.
		argv: Vec<String>,
		/// Whether to give it a terminal.
		tty: bool,
	},
	/// The end of an exec's standard input.
	Eof,
}

/// A message from the container side, as a JSON text frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalNotice {
	/// The shell ended. `code` is its exit status when Podman reported one.
	Exit {
		/// The exit status.
		code: Option<i64>,
	},
	/// The terminal could not start or broke.
	Error {
		/// What to tell the user.
		message: String,
	},
}
