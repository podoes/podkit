//! Reads a compose file in a child process that has its own limits.
//!
//! [`parse`] turns a small file into a large structure in many places, and every limit
//! placed in one of them (see #77, #203) leaves the next place open. A file that gets
//! past them all still only takes down the process that reads it, so the server asks a
//! child to read files that come from users: `server parse-compose` gets the file and its
//! variables on stdin, sets its own memory and CPU limits before it parses the file (it
//! first reads and decodes the request, which the server built and capped), and writes the
//! result to stdout. A file that needs more than the limits allow, that runs too long, or
//! that overflows the stack, ends the child and is refused. The server goes on.
//!
//! The server reads its own catalog in-process: that file is the operator's.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{Compose, Inputs, Issue, MAX_BYTES, parse};

/// The subcommand of the server binary that reads one file.
pub const WORKER_COMMAND: &str = "parse-compose";

/// The most a child may send back. A file within the limits comes to a few megabytes; this
/// only keeps what the server holds finite.
const MAX_OUTPUT: usize = 128 << 20;

/// The most the child reads from its input. The parent sends the file and its variables.
const MAX_INPUT: u64 = 256 << 20;

/// What one child may use, and how many may run at once.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
	/// Heap and other anonymous memory, in bytes (`RLIMIT_DATA`). Address space is not
	/// limited: the binary maps more than the parse ever touches.
	pub data_bytes: u64,
	/// CPU seconds (`RLIMIT_CPU`).
	pub cpu_secs: u64,
	/// How long the server waits for one file, including time spent waiting for a turn.
	pub wall: Duration,
	/// Children running at once. A file that is refused for its size would otherwise be as
	/// many children as there are requests.
	pub children: usize,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			data_bytes: 512 << 20,
			cpu_secs: 5,
			wall: Duration::from_secs(10),
			children: 4,
		}
	}
}

static WORKER: OnceLock<(PathBuf, Limits)> = OnceLock::new();

/// Makes [`parse_untrusted`] use a child process, started from `worker`. Called once at
/// start-up; without it, [`parse_untrusted`] reads in the calling process (tests, tools).
pub fn install(worker: PathBuf, limits: Limits) {
	let _ = WORKER.set((worker, limits));
}

/// The path to start a child from: this very binary. `/proc/self/exe` still works when the
/// file was replaced by an upgrade while the server runs, where `current_exe` names a path
/// that is gone.
#[must_use]
pub fn own_executable() -> PathBuf {
	if cfg!(target_os = "linux") {
		PathBuf::from("/proc/self/exe")
	} else {
		std::env::current_exe().unwrap_or_else(|_| PathBuf::from("server"))
	}
}

/// [`parse`] for a file a user supplied.
///
/// # Errors
/// Every [`Issue`] found, or one saying the file could not be read within the limits.
pub fn parse_untrusted(yaml: &str, inputs: &Inputs<'_>) -> Result<Compose, Vec<Issue>> {
	match WORKER.get() {
		Some((worker, limits)) => blocking(|| parse_with(worker, limits, yaml, inputs)),
		None => parse(yaml, inputs),
	}
}

/// Runs `f`, which blocks, without holding up the async runtime's other tasks.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
	use tokio::runtime::{Handle, RuntimeFlavor};
	match Handle::try_current() {
		Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
			tokio::task::block_in_place(f)
		}
		_ => f(),
	}
}

#[derive(Serialize)]
struct RequestOut<'a> {
	yaml: &'a str,
	env: &'a BTreeMap<String, String>,
	files: &'a BTreeMap<String, String>,
	data_bytes: u64,
	cpu_secs: u64,
}

#[derive(Deserialize)]
struct RequestIn {
	yaml: String,
	env: BTreeMap<String, String>,
	files: BTreeMap<String, String>,
	data_bytes: u64,
	cpu_secs: u64,
}

fn refusal(message: impl Into<String>) -> Vec<Issue> {
	vec![Issue {
		service: None,
		path: String::new(),
		key: String::new(),
		message: message.into(),
	}]
}

/// Children running now, and the wait for a turn.
struct Gate {
	running: Mutex<usize>,
	turn: Condvar,
}

static GATE: Gate = Gate {
	running: Mutex::new(0),
	turn: Condvar::new(),
};

/// One of the children allowed to run; gives its turn back when dropped.
struct Turn;

impl Gate {
	fn enter(&self, children: usize, wait: Duration) -> Option<Turn> {
		let running = self
			.running
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let (mut running, timeout) = self
			.turn
			.wait_timeout_while(running, wait, |n| *n >= children)
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if timeout.timed_out() && *running >= children {
			return None;
		}
		*running += 1;
		Some(Turn)
	}
}

impl Drop for Turn {
	fn drop(&mut self) {
		let mut running = GATE
			.running
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		*running -= 1;
		GATE.turn.notify_one();
	}
}

/// Reads `yaml` in a child started from `worker`. A file that cannot be read within
/// `limits` comes back as one [`Issue`] saying so.
///
/// # Errors
/// Every [`Issue`] found, or the one saying the limits were not enough.
pub fn parse_with(
	worker: &Path,
	limits: &Limits,
	yaml: &str,
	inputs: &Inputs<'_>,
) -> Result<Compose, Vec<Issue>> {
	// Too large to read at all is refused by `parse`, without a child.
	if yaml.len() > MAX_BYTES {
		return parse(yaml, inputs);
	}
	let started = Instant::now();
	let Some(_turn) = GATE.enter(limits.children.max(1), limits.wall) else {
		return Err(refusal(
			"the server is reading other compose files; try again in a moment",
		));
	};
	let request = serde_json::to_vec(&RequestOut {
		yaml,
		env: inputs.env,
		files: inputs.files,
		data_bytes: limits.data_bytes,
		cpu_secs: limits.cpu_secs,
	})
	.map_err(|e| {
		refusal(format!(
			"the compose file could not be sent to be read: {e}"
		))
	})?;

	let mut child = Command::new(worker)
		.arg(WORKER_COMMAND)
		.current_dir("/")
		.env_clear()
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.map_err(|e| {
			tracing::error!(error = %e, worker = %worker.display(), "cannot start the compose reader");
			refusal("the compose file could not be read: the reader did not start")
		})?;

	let mut stdin = child.stdin.take();
	let writer = std::thread::spawn(move || {
		if let Some(stdin) = stdin.as_mut() {
			let _ = stdin.write_all(&request);
		}
	});
	let mut stdout = child.stdout.take();
	let reader = std::thread::spawn(move || {
		let mut out = Vec::new();
		if let Some(stdout) = stdout.as_mut() {
			let _ = stdout.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut out);
		}
		out
	});

	let deadline = started + limits.wall;
	let (status, timed_out) = loop {
		match child.try_wait() {
			Ok(Some(status)) => break (Some(status), false),
			Ok(None) if Instant::now() >= deadline => {
				let _ = child.kill();
				break (child.wait().ok(), true);
			}
			Ok(None) => std::thread::sleep(Duration::from_millis(2)),
			Err(_) => {
				let _ = child.kill();
				break (child.wait().ok(), false);
			}
		}
	};
	let _ = writer.join();
	let output = reader.join().unwrap_or_default();

	if timed_out {
		return Err(refusal(format!(
			"the compose file took longer than {} s to read",
			limits.wall.as_secs().max(1)
		)));
	}
	if !status.is_some_and(|s| s.success()) {
		// SIGXCPU (24) is the CPU limit; an aborted allocation or a stack overflow is
		// another signal, or a failing exit, and reads as running out of room.
		return Err(refusal(match status.and_then(|s| s.signal()) {
			Some(24) => format!(
				"the compose file needs more than {} s of processing to read",
				limits.cpu_secs
			),
			_ => format!(
				"the compose file needs more than {} MiB to read, or could not be read",
				limits.data_bytes >> 20
			),
		}));
	}
	if output.len() > MAX_OUTPUT {
		return Err(refusal(
			"the compose file comes to more than the server will hold",
		));
	}
	serde_json::from_slice::<Result<Compose, Vec<Issue>>>(&output)
		.map_err(|_| refusal("the compose reader gave an answer that could not be understood"))?
}

/// `server parse-compose`: reads one request from stdin and answers on stdout. `None` when
/// this process was not started as the reader. Call it first thing in `main`, before any
/// threads or runtime exist: the child stays one thread, so its limits mean what they say.
#[must_use]
pub fn worker_cli() -> Option<i32> {
	if std::env::args().nth(1).as_deref() != Some(WORKER_COMMAND) {
		return None;
	}
	Some(run_worker())
}

fn run_worker() -> i32 {
	let mut input = Vec::new();
	if std::io::stdin()
		.lock()
		.take(MAX_INPUT)
		.read_to_end(&mut input)
		.is_err()
	{
		return 2;
	}
	let Ok(request) = serde_json::from_slice::<RequestIn>(&input) else {
		return 2;
	};
	drop(input);
	if limit_self(request.data_bytes, request.cpu_secs).is_err() {
		return 3;
	}
	let result = parse(
		&request.yaml,
		&Inputs {
			env: &request.env,
			files: &request.files,
		},
	);
	let mut out = std::io::BufWriter::new(std::io::stdout().lock());
	if serde_json::to_writer(&mut out, &result).is_err() || out.flush().is_err() {
		return 4;
	}
	0
}

/// Sets the child's own limits: no core file, and the memory and CPU it was given.
fn limit_self(data_bytes: u64, cpu_secs: u64) -> rustix::io::Result<()> {
	use rustix::process::{Resource, Rlimit, setrlimit};
	let both = |n: u64| Rlimit {
		current: Some(n),
		maximum: Some(n),
	};
	setrlimit(Resource::Core, both(0))?;
	setrlimit(Resource::Cpu, both(cpu_secs))?;
	setrlimit(Resource::Data, both(data_bytes))
}
