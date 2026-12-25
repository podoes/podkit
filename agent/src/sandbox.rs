//! Sandboxes: containers for code nobody trusts.
//!
//! A sandbox is created only by [`Podman::create_in_class`], with every capability dropped, a
//! non-root user, no new privileges, limits on processes, memory (no swap) and CPU, no IPv6, and
//! either no network, one of its own whose way to private addresses is closed
//! ([`crate::egress`]), or one with no way out but a proxy ([`crate::sandbox_proxy`]). Its lifetime is the OCI `timeout` of the container, which `conmon` on the
//! host enforces: nothing in the container can reach it, and it holds with the agent and the
//! Podman API stopped.
//!
//! Commands and file calls are execs as the sandbox's user, so the kernel applies file
//! permissions and a symlink resolves inside the container.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use futures_util::{Stream, StreamExt as _};
use proto::sandbox::{
	SANDBOX_CREATE_LIMIT_S, SANDBOX_MAX_CMD, SANDBOX_MAX_EXEC_S, SANDBOX_MAX_FILE,
	SANDBOX_MAX_LIST, SANDBOX_MAX_OUTPUT, SANDBOX_PREFIX, SANDBOX_USER, SandboxBlocks, SandboxExec,
	SandboxExecResult, SandboxFile, SandboxFiles, SandboxNetwork, SandboxProxy, SandboxSpec,
	SandboxState,
};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;
use tracing::warn;

use crate::egress;
use crate::podman::{ContainerSpec, Podman, PodmanError};
use crate::runtimes::ClassSpec;
use crate::sandbox_proxy::deploy;

/// The label that says what a sandbox may reach.
const LABEL: &str = "podkit.sandbox";
/// The label that names the control plane which made a sandbox.
const OWNER_LABEL: &str = "podkit.instance";
/// Longer than any lifetime: the OCI timeout ends the container, not this.
const FOREVER_S: &str = "100000";
const MAX_LIFETIME_S: u64 = 24 * 60 * 60;
const MAX_PIDS: i64 = 4096;
const FILE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an operation waits for the one before it in the same sandbox.
const BUSY_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);
/// How long output is still read after the command ended: a process it left running may hold
/// the pipe open for ever.
const DRAIN: Duration = Duration::from_millis(300);

/// How long the wrapper's first line is waited for after the reader of a command left.
const FIRST_LINE_WAIT: Duration = Duration::from_secs(5);

/// Writes the start time of its own process as the first line of stderr, then becomes the
/// command, so everything the command starts is at least that old.
///
/// The command then offers itself to the kernel first. One that outgrows the memory limit is
/// killed, but the kernel may go on before that memory is free, and could end the sandbox's own
/// first process too.
const WRAPPER: &str = r#"read -r s </proc/$$/stat; printf '%s\n' "$s" >&2
{ echo 1000 >/proc/$$/oom_score_adj; } 2>/dev/null
exec "$@""#;

/// Stops, then kills, every process of the sandbox's user that started at or after `$1`, again
/// until there is none new: a stopped process cannot fork, and `setsid` or a second fork changes
/// neither the user nor the start time. Processes can wake each other with `SIGCONT` and fork
/// before they die, so it looks again afterwards and fails while any of them is left; a killed
/// one is given 50 looks to go. Builtins only, so a full process limit cannot stop it.
const KILL: &str = r#"stat() {
	l=
	while IFS= read -r x || [ -n "$x" ]; do l="$l$x "; done 2>/dev/null <"$1/stat"
}
stopped=
while :; do
	new=
	for d in /proc/[0-9]*; do
		p=${d#/proc/}
		[ "$p" = 1 ] && continue
		[ "$p" = "$$" ] && continue
		case " $stopped " in *" $p "*) continue ;; esac
		stat "$d"
		set -- "$1" ${l##*) }
		[ "${21:-0}" -ge "$1" ] || continue
		kill -STOP "$p" 2>/dev/null || continue
		stopped="$stopped $p"
		new=1
	done
	[ -n "$new" ] || break
done
for p in $stopped; do kill -KILL "$p" 2>/dev/null; done
n=0
while [ "$n" -lt 50 ]; do
	left=
	for d in /proc/[0-9]*; do
		p=${d#/proc/}
		[ "$p" = 1 ] && continue
		[ "$p" = "$$" ] && continue
		stat "$d"
		set -- "$1" ${l##*) }
		[ "${21:-0}" -ge "$1" ] || continue
		case $2 in Z | X) continue ;; esac
		kill -0 "$p" 2>/dev/null && left=1
	done
	[ -n "$left" ] || exit 0
	n=$((n + 1))
done
exit 1"#;

const READ: &str = r#"[ -e "$1" ] || exit 44
[ -f "$1" ] || exit 45
exec head -c "$2" "$1""#;

const WRITE: &str = r#"d=${1%/*}
mkdir -p "${d:-/}" && head -c "$2" >"$1" && [ "$(wc -c <"$1")" -eq "$2" ]"#;

const LIST: &str = r#"[ -e "$1" ] || exit 44
[ -d "$1" ] || exit 45
cd "$1" || exit 1
n=0
for f in * .[!.]* ..?*; do
	[ -e "$f" ] || [ -L "$f" ] || continue
	if [ -L "$f" ]; then t=symlink; elif [ -d "$f" ]; then t=dir; elif [ -f "$f" ]; then t=file; else t=other; fi
	s=$(stat -c %s "./$f" 2>/dev/null) || s=0
	printf '%s\0%s\0%s\0' "$t" "$s" "$f"
	n=$((n + 1))
	[ "$n" -ge "$2" ] && break
done
:"#;

/// Why a sandbox call failed.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
	/// The request is wrong.
	#[error("{0}")]
	Invalid(String),
	/// No such sandbox or file.
	#[error("{0}")]
	NotFound(String),
	/// The container does not run any more.
	#[error("the sandbox is not running")]
	NotRunning,
	/// Another command runs in it.
	#[error("a command is still running in this sandbox")]
	Busy,
	/// The file is larger than [`SANDBOX_MAX_FILE`].
	#[error("the file is larger than {} MB", SANDBOX_MAX_FILE >> 20)]
	TooLarge,
	/// The server cannot give what was asked, or an operation in the sandbox failed.
	#[error("{0}")]
	Failed(String),
	/// Podman.
	#[error(transparent)]
	Podman(#[from] PodmanError),
}

impl From<bollard::errors::Error> for SandboxError {
	fn from(e: bollard::errors::Error) -> Self {
		Self::Podman(e.into())
	}
}

/// One lock per sandbox: commands and file calls run one at a time, so that killing what a
/// command started on a timeout cannot take another call's processes with it.
static LOCKS: Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);

async fn hold(name: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, SandboxError> {
	let lock = LOCKS
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.get_or_insert_default()
		.entry(name.to_owned())
		.or_default()
		.clone();
	tokio::time::timeout(BUSY_WAIT, lock.lock_owned())
		.await
		.map_err(|_| SandboxError::Busy)
}

fn check_name(name: &str) -> Result<(), SandboxError> {
	let id = name.strip_prefix(SANDBOX_PREFIX).unwrap_or_default();
	if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
		return Err(SandboxError::Invalid(format!("{name:?} is not a sandbox")));
	}
	Ok(())
}

fn check_path(path: &str) -> Result<(), SandboxError> {
	if !path.starts_with('/') || path.len() > 4096 || path.contains('\0') {
		return Err(SandboxError::Invalid(
			"a path in a sandbox is absolute".to_owned(),
		));
	}
	Ok(())
}

fn check_env(env: &[(String, String)]) -> Result<(), SandboxError> {
	for (key, value) in env {
		if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
			return Err(SandboxError::Invalid(format!("invalid variable {key:?}")));
		}
	}
	Ok(())
}

fn check_spec(spec: &SandboxSpec) -> Result<(), SandboxError> {
	let invalid = |m: &str| Err(SandboxError::Invalid(m.to_owned()));
	check_name(&spec.name)?;
	check_env(&spec.env)?;
	if spec.runtime.is_empty() || spec.runtime == "krun" {
		// krun has no exec, so nothing could be run in the sandbox.
		return invalid("a sandbox needs a runtime class with exec");
	}
	if spec.image.is_empty() || spec.image.starts_with("localhost/") {
		return invalid("a sandbox runs an image from a registry");
	}
	if !(1..=MAX_PIDS).contains(&spec.pids_limit) {
		return invalid("the process limit is out of range");
	}
	if !(1..=MAX_LIFETIME_S).contains(&spec.lifetime_s) {
		return invalid("the lifetime is at most 24 hours");
	}
	if (spec.network == SandboxNetwork::Allowlist) != spec.proxy.is_some() {
		return invalid("an allow list goes with the allowlist network, and only with it");
	}
	if let Some(proxy) = &spec.proxy {
		check_proxy(proxy)?;
	}
	if spec.memory_bytes <= 0 || spec.cpu_cores <= 0.0 {
		return invalid("a sandbox needs a memory and a CPU limit");
	}
	if let Some(workspace) = &spec.workspace {
		check_path(&workspace.path)?;
		if workspace.path == "/" || workspace.path.contains(':') {
			return invalid("the workspace is a directory other than /");
		}
		crate::sources::validate(workspace).map_err(SandboxError::Invalid)?;
	}
	Ok(())
}

fn check_proxy(proxy: &SandboxProxy) -> Result<(), SandboxError> {
	let invalid = |m: &str| Err(SandboxError::Invalid(m.to_owned()));
	outbound::allow::normalize(&proxy.allow).map_err(SandboxError::Invalid)?;
	for credential in &proxy.inject {
		if outbound::allow::host(&credential.host).as_ref() != Some(&credential.host) {
			return invalid("a credential is for one host name");
		}
		if credential.header.parse::<axum::http::HeaderName>().is_err() {
			return invalid("a credential goes in a named header");
		}
		if credential.placeholder.len() < 16
			|| axum::http::HeaderValue::from_str(&credential.value).is_err()
		{
			return invalid("a credential's value cannot be a header value");
		}
	}
	Ok(())
}

fn class_spec(spec: &SandboxSpec) -> ClassSpec {
	let bridged = spec.network != SandboxNetwork::None;
	let workspace = spec.workspace.as_ref();
	let mut env = spec.env.clone();
	if !env.iter().any(|(k, _)| k == "HOME") {
		env.push(("HOME".to_owned(), "/tmp".to_owned()));
	}
	ClassSpec {
		container: ContainerSpec {
			name: spec.name.clone(),
			image: spec.image.clone(),
			entrypoint: Some(vec!["sleep".to_owned()]),
			command: Some(vec![FOREVER_S.to_owned()]),
			env,
			network: if bridged {
				spec.name.clone()
			} else {
				String::new()
			},
			no_network: !bridged,
			labels: vec![
				(LABEL.to_owned(), spec.network.as_str().to_owned()),
				(OWNER_LABEL.to_owned(), spec.owner.clone()),
			],
			binds: workspace
				.and_then(crate::sources::bind)
				.into_iter()
				.collect(),
			tmpfs: workspace
				.and_then(crate::sources::tmpfs)
				.into_iter()
				.collect(),
			memory_bytes: Some(spec.memory_bytes),
			cpu_cores: Some(spec.cpu_cores),
			// An allow list sandbox has no way out of its own: its proxy carries the limits.
			egress: spec
				.egress
				.clone()
				.filter(|_| spec.network == SandboxNetwork::Open),
			stop_timeout_s: Some(0),
			options: proto::ContainerOptions {
				user: Some(SANDBOX_USER.to_owned()),
				cap_drop: vec!["ALL".to_owned()],
				working_dir: workspace.map(|w| w.path.clone()),
				// Reaps what commands leave behind, which would count against the process limit.
				init: true,
				..Default::default()
			},
			..Default::default()
		},
		runtime: spec.runtime.clone(),
		no_new_privileges: true,
		pids_limit: Some(spec.pids_limit),
		no_swap: true,
		timeout_s: Some(spec.lifetime_s),
		disable_ipv6: bridged,
		account: Some((
			"sandbox:*:1000:1000::/tmp:/bin/sh".to_owned(),
			"sandbox:x:1000:".to_owned(),
		)),
	}
}

async fn pull(podman: &Podman, image: &str, builtin: bool) -> Result<(), SandboxError> {
	// Pulled even when the server has it: an image another team fetched with its registry
	// credentials is not this sandbox's to run, and a refused pull says so. Only podkit's own
	// templates, public and pinned by digest, run from the server's copy.
	let mut pull = std::pin::pin!(podman.pull_image(image));
	while let Some(item) = pull.next().await {
		if let Err(e) = item {
			if builtin && image.contains("@sha256:") && podman.inspect_image(image).await?.is_some()
			{
				return Ok(());
			}
			return Err(SandboxError::Failed(format!("cannot pull {image}: {e}")));
		}
	}
	Ok(())
}

/// Creates and starts the sandbox. A failure leaves neither container nor network.
/// `data_dir` holds the settings of an allowlist sandbox's proxy.
///
/// # Errors
/// The spec is wrong, the image cannot be pulled, the runtime class is missing, an open
/// sandbox's limits cannot be applied on this server, or it all takes longer than
/// [`SANDBOX_CREATE_LIMIT_S`].
pub async fn create(
	podman: &Podman,
	data_dir: &Path,
	spec: &SandboxSpec,
) -> Result<(), SandboxError> {
	let limit = Duration::from_secs(SANDBOX_CREATE_LIMIT_S);
	create_within(podman, data_dir, spec, limit).await
}

async fn create_within(
	podman: &Podman,
	data_dir: &Path,
	spec: &SandboxSpec,
	limit: Duration,
) -> Result<(), SandboxError> {
	let deadline = tokio::time::Instant::now() + limit;
	let too_slow = || {
		SandboxError::Failed(format!(
			"the sandbox did not start within {} seconds",
			limit.as_secs()
		))
	};
	check_spec(spec)?;
	if podman.inspect(&spec.name).await?.is_some() {
		return Err(SandboxError::Invalid(format!("{} exists", spec.name)));
	}
	tokio::time::timeout_at(deadline, pull(podman, &spec.image, spec.builtin))
		.await
		.map_err(|_| too_slow())??;
	let open = spec.network == SandboxNetwork::Open;
	let allowlist = spec.network == SandboxNetwork::Allowlist;
	// Held to the end: the name stays known while the container is being made. An allowlist
	// sandbox has no way out of its own; its proxy is the one that is limited.
	let limited = match spec.network {
		SandboxNetwork::None => None,
		SandboxNetwork::Allowlist => Some(deploy::proxy_name(&spec.name)),
		SandboxNetwork::Open => Some(spec.name.clone()),
	};
	let _admitted = match &limited {
		Some(name) => Some(
			egress::admit_sandbox(name)
				.await
				.map_err(SandboxError::Failed)?,
		),
		None => None,
	};
	let making = async {
		let mut class = class_spec(spec);
		let mut authority = None;
		if open {
			podman.create_network(&spec.name, false).await?;
		} else if allowlist {
			let (address, certificate) = deploy::start(podman, data_dir, spec).await?;
			authority = certificate;
			for (key, value) in deploy::environment(address, authority.is_some()) {
				if !class.container.env.iter().any(|(k, _)| *k == key) {
					class.container.env.push((key, value));
				}
			}
		}
		let workspace = spec.workspace.as_slice();
		crate::sources::create_in_class(podman, class, workspace)
			.await
			.map_err(SandboxError::Failed)?;
		if let Some(pem) = authority {
			deploy::install_authority(podman, &spec.name, &pem).await?;
		}
		if open || allowlist {
			// The network exists from here on and nothing of the image runs before the limits
			// are in force: the sandbox's own, or its proxy's.
			podman.init(&spec.name).await?;
		}
		if open {
			egress::verify_sandbox(podman, &spec.name)
				.await
				.map_err(SandboxError::Failed)?;
		} else if allowlist {
			deploy::verify(podman, &spec.name).await?;
		}
		podman.start(&spec.name).await?;
		if !running(podman, &spec.name).await? {
			return Err(SandboxError::Failed(
				"the sandbox stopped as it started: its image needs `sh` and `sleep`".to_owned(),
			));
		}
		Ok(())
	};
	let made = tokio::time::timeout_at(deadline, making)
		.await
		.unwrap_or_else(|_| Err(too_slow()));
	if made.is_err()
		&& let Err(e) = delete(podman, data_dir, &spec.name).await
	{
		warn!(sandbox = spec.name, error = %e, "removing a sandbox that failed to start");
	}
	made
}

/// Removes the sandbox, its anonymous volumes and its network; a missing one is fine.
///
/// # Errors
/// Podman refuses the removal.
pub async fn delete(podman: &Podman, data_dir: &Path, name: &str) -> Result<(), SandboxError> {
	check_name(name)?;
	podman.remove(name).await?;
	deploy::remove(podman, data_dir, name).await?;
	egress::forget(name).await;
	match podman.remove_network(name).await {
		Ok(()) => egress::refresh(podman).await,
		Err(e) if e.is_not_found() => {}
		Err(e) => return Err(e.into()),
	}
	if let Some(locks) = LOCKS
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.as_mut()
	{
		locks.remove(name);
	}
	Ok(())
}

async fn running(podman: &Podman, name: &str) -> Result<bool, SandboxError> {
	Ok(podman
		.inspect(name)
		.await?
		.and_then(|c| c.state)
		.and_then(|s| s.running)
		.unwrap_or(false))
}

/// The names of the sandbox containers the control plane `owner` made. A container without the
/// label is nobody's.
///
/// # Errors
/// Podman is unreachable.
pub async fn owned(podman: &Podman, owner: &str) -> Result<Vec<String>, SandboxError> {
	Ok(podman
		.list(SANDBOX_PREFIX)
		.await?
		.iter()
		.filter(|c| {
			c.labels
				.as_ref()
				.and_then(|l| l.get(OWNER_LABEL))
				.is_some_and(|label| !owner.is_empty() && label == owner)
		})
		.filter_map(|c| crate::podman::summary_name(c).map(str::to_owned))
		.collect())
}

/// Whether the sandbox runs.
///
/// # Errors
/// Not a sandbox's name, or Podman is unreachable.
pub async fn state(podman: &Podman, name: &str) -> Result<SandboxState, SandboxError> {
	check_name(name)?;
	Ok(SandboxState {
		running: running(podman, name).await?,
	})
}

/// Refuses a sandbox that does not run, and one whose network limits are not in force; returns
/// the directory commands start in.
///
/// # Errors
/// The sandbox is missing, stopped or cannot be limited.
pub async fn ready(podman: &Podman, name: &str) -> Result<String, SandboxError> {
	usable(podman, name, true).await
}

/// As [`ready`]. A file call does not need an allow list's proxy to run: with it gone there is
/// no way out at all, and the files can still be fetched.
async fn usable(podman: &Podman, name: &str, command: bool) -> Result<String, SandboxError> {
	check_name(name)?;
	let info = podman
		.inspect(name)
		.await?
		.ok_or_else(|| SandboxError::NotFound("no such sandbox".to_owned()))?;
	if info.state.and_then(|s| s.running) != Some(true) {
		return Err(SandboxError::NotRunning);
	}
	let config = info.config.unwrap_or_default();
	let network = config
		.labels
		.as_ref()
		.and_then(|l| l.get(LABEL))
		.and_then(|v| SandboxNetwork::parse(v))
		.unwrap_or_default();
	match network {
		SandboxNetwork::None => {}
		SandboxNetwork::Allowlist if command => deploy::verify(podman, name).await?,
		SandboxNetwork::Allowlist => deploy::verify_closed(podman, name).await?,
		SandboxNetwork::Open => egress::verify_sandbox(podman, name)
			.await
			.map_err(SandboxError::Failed)?,
	}
	Ok(config
		.working_dir
		.filter(|d| !d.is_empty() && d != "/")
		.unwrap_or_else(|| "/tmp".to_owned()))
}

/// One piece of a streamed command's output.
#[derive(Debug)]
pub struct Chunk {
	/// Whether it came on standard error.
	pub stderr: bool,
	/// The bytes, as they came.
	pub bytes: Vec<u8>,
}

struct Run<'a> {
	/// Takes the output as it comes, in place of keeping it. A reader that goes away ends the
	/// command.
	sink: Option<&'a mpsc::Sender<Chunk>>,
	argv: Vec<&'a str>,
	env: Vec<String>,
	cwd: Option<String>,
	stdin: Option<&'a [u8]>,
	cap: usize,
	timeout: Duration,
}

#[derive(Debug, Default)]
struct Output {
	stdout: Vec<u8>,
	stderr: Vec<u8>,
	exit_code: i64,
	timed_out: bool,
	truncated: bool,
}

fn keep(into: &mut Vec<u8>, bytes: &[u8], cap: usize, truncated: &mut bool) {
	let room = cap.saturating_sub(into.len());
	*truncated |= bytes.len() > room;
	into.extend_from_slice(&bytes[..bytes.len().min(room)]);
}

/// The 22nd field of a `/proc/<pid>/stat` line: when the process started.
fn start_time(stat: &str) -> Option<u64> {
	stat.rsplit_once(") ")?.1.split(' ').nth(19)?.parse().ok()
}

/// The longest first line of standard error that is buffered; a `stat` line is far shorter.
const MAX_FIRST_LINE: usize = 4096;

/// Takes the wrapper's own line, up to its newline, off the front of standard error. The image
/// chooses `sh`, so the line may never end: past [`MAX_FIRST_LINE`] it is ordinary output and
/// the start time stays unknown.
#[derive(Default)]
struct FirstLine {
	line: Vec<u8>,
	seen: bool,
	started: Option<u64>,
}

impl FirstLine {
	fn strip<'a>(&mut self, bytes: &'a [u8]) -> &'a [u8] {
		if self.seen {
			return bytes;
		}
		let at = bytes.iter().position(|b| *b == b'\n');
		if self.line.len() + at.unwrap_or(bytes.len()) > MAX_FIRST_LINE {
			self.line = Vec::new();
			self.seen = true;
			return bytes;
		}
		let Some(at) = at else {
			self.line.extend_from_slice(bytes);
			return &[];
		};
		self.line.extend_from_slice(&bytes[..at]);
		self.started = start_time(&String::from_utf8_lossy(&self.line));
		self.seen = true;
		&bytes[at + 1..]
	}
}

#[allow(clippy::too_many_lines, reason = "one exec, from its start to its end")]
async fn run(podman: &Podman, name: &str, run: Run<'_>) -> Result<Output, SandboxError> {
	let docker = podman.docker();
	let cmd = ["sh", "-c", WRAPPER, "sh"]
		.into_iter()
		.chain(run.argv)
		.map(str::to_owned)
		.collect();
	let created = docker
		.create_exec(
			name,
			CreateExecOptions::<String> {
				attach_stdin: Some(run.stdin.is_some()),
				attach_stdout: Some(true),
				attach_stderr: Some(true),
				user: Some(SANDBOX_USER.to_owned()),
				env: Some(run.env),
				working_dir: run.cwd,
				cmd: Some(cmd),
				..Default::default()
			},
		)
		.await?;
	// The reader left while the call waited: nothing is started for nobody.
	if run.sink.is_some_and(mpsc::Sender::is_closed) {
		return Ok(Output {
			exit_code: 137,
			..Output::default()
		});
	}
	let deadline = Instant::now() + run.timeout;
	let StartExecResults::Attached {
		mut output,
		mut input,
	} = docker.start_exec(&created.id, None).await?
	else {
		return Err(SandboxError::Failed(
			"the command did not attach".to_owned(),
		));
	};
	if let Some(bytes) = run.stdin {
		let write = async {
			input.write_all(bytes).await?;
			input.flush().await
		};
		// A command that already failed stops reading; its exit status says why.
		let _ = tokio::time::timeout(run.timeout, write).await;
	}

	let mut out = Output::default();
	let mut sent = [0_usize; 2];
	let mut gone = false;
	let mut first = FirstLine::default();
	let mut poll = tokio::time::interval(POLL);
	let mut ended: Option<Instant> = None;
	loop {
		tokio::select! {
			item = output.next() => match item {
				Some(Ok(LogOutput::StdOut { message } | LogOutput::Console { message })) => {
					keep(&mut out.stdout, &message, run.cap - sent[0], &mut out.truncated);
				}
				Some(Ok(LogOutput::StdErr { message })) => {
					let rest = first.strip(&message);
					keep(&mut out.stderr, rest, run.cap - sent[1], &mut out.truncated);
				}
				Some(Ok(_)) => {}
				Some(Err(_)) | None => break,
			},
			() = closed(run.sink) => gone = true,
			_ = poll.tick() => {
				if ended.is_some_and(|at| at.elapsed() >= DRAIN) {
					break;
				}
				if ended.is_none() {
					if docker.inspect_exec(&created.id).await?.running != Some(true) {
						ended = Some(Instant::now());
					} else if Instant::now() >= deadline {
						out.timed_out = true;
						break;
					}
				}
			}
		}
		if let Some(sink) = run.sink {
			for (stream, buffer) in [&mut out.stdout, &mut out.stderr].into_iter().enumerate() {
				if buffer.is_empty() {
					continue;
				}
				sent[stream] += buffer.len();
				let chunk = Chunk {
					stderr: stream == 1,
					bytes: std::mem::take(buffer),
				};
				// A reader that stops reading must not hold the time limit off.
				match tokio::time::timeout_at(deadline.into(), sink.send(chunk)).await {
					Ok(Ok(())) => {}
					Ok(Err(_)) => gone = true,
					Err(_) => out.timed_out = true,
				}
			}
		}
		if gone || out.timed_out {
			break;
		}
	}
	drop(input);

	if gone {
		// A reader that left at once must not cost the sandbox: the wrapper gets a moment to
		// say when it started, within the command's time limit.
		let until = deadline.min(Instant::now() + FIRST_LINE_WAIT);
		await_first_line(&mut output, &mut first, until).await;
		kill_since(podman, name, first.started).await?;
		out.exit_code = 137;
		return Ok(out);
	}
	if out.timed_out {
		kill_since(podman, name, first.started).await?;
		out.exit_code = 124;
		return Ok(out);
	}
	// The output can close while the command runs on, and Podman can report the exec as running
	// for a moment after it ended.
	loop {
		let info = docker.inspect_exec(&created.id).await?;
		if info.running != Some(true) {
			out.exit_code = info.exit_code.unwrap_or(-1);
			return Ok(out);
		}
		if Instant::now() >= deadline {
			// It closed its output and runs on.
			kill_since(podman, name, first.started).await?;
			out.timed_out = true;
			out.exit_code = 124;
			return Ok(out);
		}
		tokio::time::sleep(POLL).await;
	}
}

/// Reads on, keeping nothing, until the wrapper's line is in or `until`.
async fn await_first_line(
	output: &mut (impl Stream<Item = Result<LogOutput, bollard::errors::Error>> + Unpin),
	first: &mut FirstLine,
	until: Instant,
) {
	let read = async {
		while !first.seen {
			match output.next().await {
				Some(Ok(LogOutput::StdErr { message })) => {
					first.strip(&message);
				}
				Some(Ok(_)) => {}
				Some(Err(_)) | None => break,
			}
		}
	};
	let _ = tokio::time::timeout_at(until.into(), read).await;
}

/// Completes when nobody reads the stream any more.
async fn closed(sink: Option<&mpsc::Sender<Chunk>>) {
	match sink {
		Some(sink) => sink.closed().await,
		None => std::future::pending().await,
	}
}

/// Kills what started since `since`. When that cannot be done, the sandbox is stopped: a command
/// must not outlive its time limit.
async fn kill_since(podman: &Podman, name: &str, since: Option<u64>) -> Result<(), SandboxError> {
	let killed = async {
		let since = since
			.ok_or("the command's start time is unknown")?
			.to_string();
		let (code, _) = tokio::time::timeout(
			Duration::from_secs(20),
			podman.exec_output(name, &["sh", "-c", KILL, "sh", &since]),
		)
		.await
		.map_err(|_| "it did not finish")?
		.map_err(|_| "it could not run")?;
		(code == 0).then_some(()).ok_or("it failed")
	}
	.await;
	if let Err(why) = killed {
		warn!(
			sandbox = name,
			why, "cannot kill a timed out command; stopping the sandbox"
		);
		podman.stop(name).await?;
	}
	Ok(())
}

/// Runs a command line in the sandbox.
///
/// # Errors
/// The request is wrong, the sandbox does not run or is busy, or Podman fails.
pub async fn exec(
	podman: &Podman,
	name: &str,
	request: &SandboxExec,
) -> Result<SandboxExecResult, SandboxError> {
	command(podman, name, request, None).await
}

/// As [`exec`], giving the output to `sink` as it comes; the answer's two streams are empty.
/// Dropping the receiver kills the command.
///
/// # Errors
/// As [`exec`].
pub async fn exec_stream(
	podman: &Podman,
	name: &str,
	request: &SandboxExec,
	sink: &mpsc::Sender<Chunk>,
) -> Result<SandboxExecResult, SandboxError> {
	command(podman, name, request, Some(sink)).await
}

async fn command(
	podman: &Podman,
	name: &str,
	request: &SandboxExec,
	sink: Option<&mpsc::Sender<Chunk>>,
) -> Result<SandboxExecResult, SandboxError> {
	if request.cmd.is_empty() || request.cmd.len() > SANDBOX_MAX_CMD || request.cmd.contains('\0') {
		return Err(SandboxError::Invalid(
			"a command is between 1 byte and 64 KiB".to_owned(),
		));
	}
	if !(1..=SANDBOX_MAX_EXEC_S).contains(&request.timeout_s) {
		return Err(SandboxError::Invalid(
			"a timeout is between 1 and 600 seconds".to_owned(),
		));
	}
	check_env(&request.env)?;
	if let Some(cwd) = &request.cwd {
		check_path(cwd)?;
	}
	let _held = hold(name).await?;
	let workspace = ready(podman, name).await?;
	let out = run(
		podman,
		name,
		Run {
			sink,
			argv: vec!["sh", "-c", &request.cmd],
			env: request
				.env
				.iter()
				.map(|(k, v)| format!("{k}={v}"))
				.collect(),
			cwd: Some(request.cwd.clone().unwrap_or(workspace)),
			stdin: None,
			cap: SANDBOX_MAX_OUTPUT,
			timeout: Duration::from_secs(u64::from(request.timeout_s)),
		},
	)
	.await?;
	Ok(SandboxExecResult {
		stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
		stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
		exit_code: out.exit_code,
		timed_out: out.timed_out,
		truncated: out.truncated,
	})
}

/// Runs one of the file scripts on `path` as the sandbox's user.
async fn file_call<'a>(
	podman: &Podman,
	name: &str,
	script: &'a str,
	path: &'a str,
	arg: &'a str,
	stdin: Option<&'a [u8]>,
	cap: usize,
) -> Result<Output, SandboxError> {
	check_path(path)?;
	let _held = hold(name).await?;
	usable(podman, name, false).await?;
	let out = run(
		podman,
		name,
		Run {
			sink: None,
			argv: vec!["sh", "-c", script, "sh", path, arg],
			env: Vec::new(),
			cwd: None,
			stdin,
			cap,
			timeout: FILE_TIMEOUT,
		},
	)
	.await?;
	match out.exit_code {
		0 => Ok(out),
		44 => Err(SandboxError::NotFound(format!("{path} does not exist"))),
		45 => Err(SandboxError::Invalid(format!(
			"{path} is not the kind of entry this needs"
		))),
		_ if out.timed_out => Err(SandboxError::Failed(format!("{path}: it took too long"))),
		_ => {
			let why = String::from_utf8_lossy(&out.stderr);
			let why = why.trim().lines().last().unwrap_or("it failed");
			Err(SandboxError::Failed(format!("{path}: {why}")))
		}
	}
}

/// What the proxy of a sandbox refused.
///
/// # Errors
/// Not a sandbox's name, or it has no proxy.
pub async fn blocks(podman: &Podman, name: &str) -> Result<SandboxBlocks, SandboxError> {
	check_name(name)?;
	deploy::blocks(podman, name).await
}

/// Puts a new allow list of a sandbox in force.
///
/// # Errors
/// Not a sandbox's name, a wrong entry, or it has no proxy.
pub async fn set_allow(data_dir: &Path, name: &str, allow: &[String]) -> Result<(), SandboxError> {
	check_name(name)?;
	deploy::set_allow(data_dir, name, allow).await
}

/// The bytes of a file.
///
/// # Errors
/// As [`exec`]; also when the file is missing, not readable by the sandbox's user or too large.
pub async fn read_file(podman: &Podman, name: &str, path: &str) -> Result<Vec<u8>, SandboxError> {
	let limit = (SANDBOX_MAX_FILE + 1).to_string();
	let out = file_call(podman, name, READ, path, &limit, None, SANDBOX_MAX_FILE + 1).await?;
	if out.stdout.len() > SANDBOX_MAX_FILE {
		return Err(SandboxError::TooLarge);
	}
	Ok(out.stdout)
}

/// Writes a file, making its directory.
///
/// # Errors
/// As [`exec`]; also when the sandbox's user may not write there or the content is too large.
pub async fn write_file(
	podman: &Podman,
	name: &str,
	path: &str,
	content: &[u8],
) -> Result<(), SandboxError> {
	if content.len() > SANDBOX_MAX_FILE {
		return Err(SandboxError::TooLarge);
	}
	let length = content.len().to_string();
	file_call(
		podman,
		name,
		WRITE,
		path,
		&length,
		Some(content),
		SANDBOX_MAX_OUTPUT,
	)
	.await?;
	Ok(())
}

/// The entries of a directory.
///
/// # Errors
/// As [`exec`]; also when the path is no directory the sandbox's user may list.
pub async fn list_files(
	podman: &Podman,
	name: &str,
	path: &str,
) -> Result<SandboxFiles, SandboxError> {
	let limit = (SANDBOX_MAX_LIST + 1).to_string();
	// A name is at most 255 bytes, so this holds the most entries the script writes.
	let cap = (SANDBOX_MAX_LIST + 1) * 300;
	let out = file_call(podman, name, LIST, path, &limit, None, cap).await?;
	let mut fields = out.stdout.split(|b| *b == 0);
	let mut entries = Vec::new();
	while let (Some(kind), Some(size), Some(file)) = (fields.next(), fields.next(), fields.next()) {
		entries.push(SandboxFile {
			name: String::from_utf8_lossy(file).into_owned(),
			kind: String::from_utf8_lossy(kind).into_owned(),
			size: String::from_utf8_lossy(size).parse().unwrap_or(0),
		});
	}
	let truncated = entries.len() > SANDBOX_MAX_LIST;
	entries.truncate(SANDBOX_MAX_LIST);
	entries.sort_by(|a, b| a.name.cmp(&b.name));
	Ok(SandboxFiles { entries, truncated })
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The calls a fake Podman was made.
	type Calls = Arc<Mutex<Vec<String>>>;

	/// A Podman that creates and starts anything. A request whose path ends in `hang` is never
	/// answered, and a pull answers `pull`.
	fn fake_podman(dir: &std::path::Path, hang: &'static str, pull: u16) -> (Podman, Calls) {
		use axum::http::{Method, StatusCode, Uri};
		use axum::response::IntoResponse as _;

		outbound::install_ring_provider();
		let calls = Calls::default();
		let seen = calls.clone();
		let socket = dir.join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
			let seen = seen.clone();
			async move {
				let path = uri.path();
				let created = seen
					.lock()
					.unwrap()
					.iter()
					.any(|c| c.ends_with("/libpod/containers/create"));
				seen.lock().unwrap().push(format!("{method} {path}"));
				if !hang.is_empty() && path.ends_with(hang) {
					std::future::pending::<()>().await;
				}
				let json = |v: serde_json::Value| axum::Json(v).into_response();
				match method {
					Method::POST if path.ends_with("/images/create") => {
						StatusCode::from_u16(pull).unwrap().into_response()
					}
					Method::GET if path.contains("/images/") => {
						json(serde_json::json!({ "Id": "sha256:abc" }))
					}
					Method::POST if path.ends_with("/libpod/containers/create") => {
						json(serde_json::json!({ "Id": "abc" }))
					}
					Method::GET if path.ends_with("/libpod/containers/abc/json") => {
						json(serde_json::json!({ "Id": "abc", "OCIRuntime": "crun" }))
					}
					Method::GET
						if path.ends_with("/json") && path.contains("/containers/podkit") =>
					{
						if created {
							json(serde_json::json!({ "Id": "abc", "State": { "Running": true } }))
						} else {
							StatusCode::NOT_FOUND.into_response()
						}
					}
					Method::POST if path.contains("/containers/") && path.ends_with("/exec") => {
						json(serde_json::json!({ "Id": "e1" }))
					}
					Method::POST if path.ends_with("/start") => {
						StatusCode::NO_CONTENT.into_response()
					}
					Method::DELETE if path.contains("/containers/") => {
						StatusCode::NO_CONTENT.into_response()
					}
					Method::DELETE => StatusCode::NOT_FOUND.into_response(),
					// Never an empty container list: stale DNS files are removed on that.
					_ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
				}
			}
		});
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		(podman, calls)
	}

	fn spec() -> SandboxSpec {
		serde_json::from_value(serde_json::json!({
			"name": "podkit-sbx-7",
			"image": format!("docker.io/library/alpine@sha256:{}", "a".repeat(64)),
			"runtime": "crun",
			"memory_bytes": 64 << 20,
			"cpu_cores": 0.5,
			"pids_limit": 64,
			"lifetime_s": 60,
		}))
		.unwrap()
	}

	#[tokio::test]
	async fn only_a_template_runs_from_the_servers_copy_when_the_pull_is_refused() {
		for builtin in [false, true] {
			let dir = tempfile::tempdir().unwrap();
			let (podman, calls) = fake_podman(dir.path(), "", 401);
			let spec = SandboxSpec { builtin, ..spec() };
			let made = create(&podman, dir.path(), &spec).await;
			assert_eq!(made.is_ok(), builtin, "{made:?}");
			let created = calls
				.lock()
				.unwrap()
				.iter()
				.any(|c| c.ends_with("/containers/create"));
			assert_eq!(created, builtin);
		}
	}

	#[tokio::test]
	async fn a_sandbox_that_got_another_runtime_is_removed_and_never_started() {
		let dir = tempfile::tempdir().unwrap();
		let (podman, calls) = fake_podman(dir.path(), "", 200);
		let spec = SandboxSpec {
			runtime: "runsc".to_owned(),
			..spec()
		};
		let failed = create(&podman, dir.path(), &spec).await.unwrap_err();
		assert!(failed.to_string().contains("needs Podman 6"), "{failed}");
		let calls = calls.lock().unwrap();
		assert!(
			calls
				.iter()
				.any(|c| c.starts_with("DELETE") && c.ends_with("/containers/abc")),
			"{calls:?}"
		);
		assert!(!calls.iter().any(|c| c.ends_with("/start")), "{calls:?}");
	}

	#[tokio::test]
	async fn a_create_that_takes_too_long_leaves_nothing_behind() {
		for hang in ["/images/create", "/start"] {
			let dir = tempfile::tempdir().unwrap();
			let (podman, calls) = fake_podman(dir.path(), hang, 200);
			let limit = Duration::from_millis(500);
			let failed = create_within(&podman, dir.path(), &spec(), limit)
				.await
				.unwrap_err();
			assert!(
				failed.to_string().contains("did not start within"),
				"{failed}"
			);
			let calls = calls.lock().unwrap();
			let created = calls.iter().any(|c| c.ends_with("/containers/create"));
			let removed = calls
				.iter()
				.any(|c| c.starts_with("DELETE") && c.ends_with("/containers/podkit-sbx-7"));
			assert_eq!(
				(created, removed),
				(hang == "/start", hang == "/start"),
				"{calls:?}"
			);
		}
	}

	#[tokio::test]
	async fn nothing_is_started_for_a_reader_that_has_gone() {
		let dir = tempfile::tempdir().unwrap();
		let (podman, calls) = fake_podman(dir.path(), "", 200);
		let (sink, output) = mpsc::channel(1);
		drop(output);
		let gone = Run {
			sink: Some(&sink),
			argv: vec!["true"],
			env: Vec::new(),
			cwd: None,
			stdin: None,
			cap: 1024,
			timeout: Duration::from_secs(5),
		};
		let out = run(&podman, "podkit-sbx-7", gone).await.unwrap();
		assert_eq!(out.exit_code, 137);
		let calls = calls.lock().unwrap();
		assert!(!calls.iter().any(|c| c.contains("/exec/e1/")), "{calls:?}");
	}

	#[test]
	fn only_an_open_sandbox_itself_carries_the_outbound_limits() {
		let egress = Some(proto::Egress {
			required: true,
			rules: proto::EgressRules::default(),
		});
		for (network, carried) in [
			(SandboxNetwork::Allowlist, false),
			(SandboxNetwork::Open, true),
		] {
			let spec = SandboxSpec {
				network,
				egress: egress.clone(),
				..spec()
			};
			assert_eq!(class_spec(&spec).container.egress.is_some(), carried);
		}
	}

	#[test]
	fn a_first_line_that_never_ends_is_not_buffered_past_the_cap() {
		let mut first = FirstLine::default();
		let (mut kept, mut truncated) = (Vec::new(), false);
		let chunk = [b'x'; 1024];
		for _ in 0..4096 {
			keep(&mut kept, first.strip(&chunk), 8192, &mut truncated);
			assert!(first.line.len() <= MAX_FIRST_LINE);
		}
		assert_eq!((first.started, kept.len(), truncated), (None, 8192, true));
	}

	#[test]
	fn the_start_time_is_read_past_a_name_with_spaces_and_parentheses() {
		let stat = "7 (a) b (c) S 1 7 7 0 -1 4194560 90 0 0 0 0 0 0 0 20 0 1 0 4242 1 1";
		assert_eq!(start_time(stat), Some(4242));
	}
}
