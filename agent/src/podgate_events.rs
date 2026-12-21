//! podgate's event feed, consumed by the agent.
//!
//! podgate tells the agent when a request found a sleeping application (`wake_requested`) and
//! when an application had no request for its idle time (`app_idle`). The agent starts or stops
//! the application's containers, and keeps every event worth a control plane's attention in a
//! bounded [`Log`] that it serves on `GET /v1/podgate/events`.
//!
//! The feed is a long poll on the admin socket (`GET /v1/events?after=<seq>&timeout_secs=25`).
//! The agent keeps its position in `<data_dir>/podgate/events.cursor`, so an agent restart
//! resumes where it stopped. When podgate restarted (another `boot_id`) or the position fell out
//! of its ring (`410`), the old numbers mean nothing and the agent starts from the newest event
//! without replaying the rest: an application that is still asleep asks for a wake again.

use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bollard::models::ContainerSummaryStateEnum;
use proto::{PodgateEvent, PodgateEventRecord, PodgateEvents, PodgateEventsGone};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tracing::{debug, info, warn};

use crate::podman::{Podman, PodmanError, summary_name};
use crate::supervisor::{Supervisor, write_atomic};

/// Events the agent keeps for the control plane.
pub const LOG_CAPACITY: usize = 1024;
/// How long podgate may hold one poll open.
const POLL_SECS: u64 = 25;
/// The whole of one request, poll included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A feed of podgate's 4096-event ring is well under this.
const MAX_READ: u64 = 4 << 20;
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Name of the provider's Docker source (`podgate::provider_config`): podgate's app id is
/// `<source>-<app>`, and the app defaults to the container's Traefik service name.
const SOURCE: &str = "podkit";
const SERVICE_LABEL: &str = "podkit.service";
/// The label that makes an application sleep; only containers that carry it are stopped.
pub const IDLE_LABEL: &str = "podgate.scale_to_zero.idle_secs";

/// The events the agent handled or forwarded, newest last, with a number of its own.
pub struct Log {
	boot_id: String,
	ring: Mutex<Ring>,
}

#[derive(Default)]
struct Ring {
	newest: u64,
	events: VecDeque<PodgateEventRecord>,
}

impl Default for Log {
	fn default() -> Self {
		let mut bytes = [0_u8; 8];
		getrandom::fill(&mut bytes).expect("OS RNG unavailable");
		let mut id = String::new();
		for byte in bytes {
			let _ = write!(id, "{byte:02x}");
		}
		Self::with_boot_id(id)
	}
}

impl Log {
	fn with_boot_id(boot_id: String) -> Self {
		Self {
			boot_id,
			ring: Mutex::new(Ring::default()),
		}
	}

	/// Adds an event, forgetting the oldest when the log is full.
	pub fn push(&self, event: PodgateEvent) {
		let at = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or(0, |d| d.as_secs());
		let mut ring = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
		ring.newest += 1;
		let seq = ring.newest;
		if ring.events.len() == LOG_CAPACITY {
			ring.events.pop_front();
		}
		ring.events.push_back(PodgateEventRecord { seq, at, event });
	}

	/// The events with a number above `after`. An `after` beyond the newest event answers
	/// no events and the newest number, which is how a reader starts from now.
	///
	/// # Errors
	/// Events after `after` were dropped.
	pub fn after(&self, after: u64) -> Result<PodgateEvents, PodgateEventsGone> {
		let ring = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
		let oldest = ring.events.front().map_or(ring.newest + 1, |e| e.seq);
		if after.saturating_add(1) < oldest {
			return Err(PodgateEventsGone {
				boot_id: self.boot_id.clone(),
				oldest,
			});
		}
		Ok(PodgateEvents {
			boot_id: self.boot_id.clone(),
			latest: ring.newest,
			events: ring
				.events
				.iter()
				.filter(|e| e.seq > after)
				.cloned()
				.collect(),
		})
	}
}

/// The log of this agent process; its `boot_id` is new at every start.
#[must_use]
pub fn log() -> &'static Log {
	static LOG: std::sync::LazyLock<Log> = std::sync::LazyLock::new(Log::default);
	&LOG
}

/// Where the agent is in podgate's feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
	/// podgate's boot the number belongs to.
	pub boot_id: String,
	/// The last event handled.
	pub seq: u64,
}

/// One event of podgate's feed: `{"seq": 3, "kind": "app_idle", "app": "podkit-app-7"}`.
#[derive(Debug, Deserialize)]
struct Raw {
	seq: u64,
	#[serde(flatten)]
	event: PodgateEvent,
}

/// An entry of podgate's feed: one this build reads, or the JSON of one it cannot (a kind it
/// knows with fields it does not). The second must not take the others in the poll with it.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Entry {
	Event(Raw),
	Unreadable(serde_json::Value),
}

impl Entry {
	fn seq(&self) -> Option<u64> {
		match self {
			Self::Event(raw) => Some(raw.seq),
			Self::Unreadable(value) => value.get("seq").and_then(serde_json::Value::as_u64),
		}
	}
}

#[derive(Debug, Deserialize)]
struct Feed {
	boot_id: String,
	events: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
struct Gone {
	oldest: u64,
}

/// What podgate answered to a poll.
#[derive(Debug)]
enum Answer {
	Events(Feed),
	Gone(Gone),
}

/// What to do with an answer.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
	/// The numbers are no longer comparable: start from the newest event, replay nothing.
	Resync,
	/// Handle these, oldest first. `None` is an entry that cannot be read: it is skipped, but
	/// the position moves past it.
	Handle(Vec<(u64, Option<PodgateEvent>)>),
}

fn plan(cursor: &Cursor, answer: Answer) -> Plan {
	match answer {
		Answer::Gone(_) => Plan::Resync,
		Answer::Events(feed) if feed.boot_id != cursor.boot_id => Plan::Resync,
		Answer::Events(feed) => Plan::Handle(
			feed.events
				.into_iter()
				.filter_map(|entry| {
					let seq = entry.seq().or_else(|| {
						warn!(entry = ?entry, "podgate sent an event with no position, skipping it");
						None
					})?;
					(seq > cursor.seq).then_some((
						seq,
						match entry {
							Entry::Event(raw) => Some(raw.event),
							Entry::Unreadable(_) => None,
						},
					))
				})
				.collect(),
		),
	}
}

/// The position after the newest event of `answer` to a poll from the start, or the number to
/// ask from when that poll fell out of the ring.
fn newest(answer: Answer) -> Result<Cursor, u64> {
	match answer {
		Answer::Events(feed) => Ok(Cursor {
			seq: feed.events.iter().filter_map(Entry::seq).max().unwrap_or(0),
			boot_id: feed.boot_id,
		}),
		Answer::Gone(gone) => Err(gone.oldest),
	}
}

/// Waits between failures: 1 s, doubling, at most 30 s.
#[derive(Debug, Default)]
struct Backoff(u32);

impl Backoff {
	fn next(&mut self) -> Duration {
		let delay = BACKOFF_FIRST
			.saturating_mul(1_u32.checked_shl(self.0).unwrap_or(u32::MAX))
			.min(BACKOFF_MAX);
		self.0 = self.0.saturating_add(1);
		delay
	}

	fn reset(&mut self) {
		self.0 = 0;
	}
}

/// The service name of podgate's app id: `podkit-app-7` is `app-7`.
fn service_of(app: &str) -> Option<&str> {
	app.strip_prefix(SOURCE)?.strip_prefix('-')
}

// --- containers that sleep -----------------------------------------------------------------

static SLEEPING_FILE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn sleeping_path(data_dir: &Path) -> PathBuf {
	data_dir.join("podgate/sleeping.json")
}

/// The containers the agent stopped because their application was idle.
pub async fn sleeping(data_dir: &Path) -> BTreeSet<String> {
	let _guard = SLEEPING_FILE.lock().await;
	read_sleeping(data_dir).await
}

async fn read_sleeping(data_dir: &Path) -> BTreeSet<String> {
	match tokio::fs::read(sleeping_path(data_dir)).await {
		Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
			warn!(error = %e, "sleeping.json is corrupt, starting empty");
			BTreeSet::new()
		}),
		Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
		Err(e) => {
			warn!(error = %e, "reading sleeping.json failed, starting empty");
			BTreeSet::new()
		}
	}
}

async fn write_sleeping(data_dir: &Path, names: &BTreeSet<String>) {
	let written = match serde_json::to_vec(names) {
		Ok(bytes) => write_atomic(&sleeping_path(data_dir), &bytes).await,
		Err(e) => Err(e.into()),
	};
	if let Err(e) = written {
		warn!(error = %e, "writing sleeping.json failed");
	}
}

/// Records `name` as asleep. Entries under `prefix` (the same service) whose container is no
/// longer in `live` are dropped with it: a deploy replaced them, and nothing else would.
async fn mark_asleep(data_dir: &Path, prefix: &str, live: &BTreeSet<String>, name: &str) {
	let _guard = SLEEPING_FILE.lock().await;
	let mut names = read_sleeping(data_dir).await;
	names.retain(|n| !n.starts_with(prefix) || live.contains(n));
	names.insert(name.to_owned());
	write_sleeping(data_dir, &names).await;
}

/// Stops `name` so that it sleeps: recorded first, then stopped. The other way round, the agent
/// dying between the two leaves a stopped container that no wake may start, and a stop someone
/// asked for in between (it forgets the name first) would be recorded as sleep afterwards. A
/// running container with an entry shows as awake and is never woken, so the record can wait for
/// the stop; one whose stop failed is forgotten again.
///
/// # Errors
/// The stop failed.
async fn put_to_sleep(
	data_dir: &Path,
	prefix: &str,
	live: &BTreeSet<String>,
	name: &str,
	stop: impl AsyncFnOnce() -> Result<(), PodmanError>,
) -> Result<(), PodmanError> {
	mark_asleep(data_dir, prefix, live, name).await;
	if let Err(e) = stop().await {
		forget(data_dir, name).await;
		return Err(e);
	}
	Ok(())
}

/// `name` no longer sleeps: it started, or someone stopped or removed it on purpose. Its idle
/// label stays, so only this list tells a wake which stopped containers are the agent's to start.
pub async fn forget(data_dir: &Path, name: &str) {
	let _guard = SLEEPING_FILE.lock().await;
	let mut names = read_sleeping(data_dir).await;
	if names.remove(name) {
		write_sleeping(data_dir, &names).await;
	}
}

/// What the agent does to an application's containers.
trait Sleepers {
	/// Starts the stopped containers of `service` that sleep. Returns how many it started.
	async fn wake(&self, service: &str) -> Result<usize, PodmanError>;
	/// Stops the running containers of `service` that sleep when idle. Returns how many.
	async fn sleep(&self, service: &str) -> Result<usize, PodmanError>;
}

/// The name of `summary` when a wake may start it: the agent stopped it for being idle. A
/// container someone stopped (it keeps its idle label) stays stopped.
fn wakeable<'a>(
	summary: &'a bollard::models::ContainerSummary,
	asleep: &BTreeSet<String>,
) -> Option<&'a str> {
	if !matches!(
		summary.state,
		Some(ContainerSummaryStateEnum::EXITED | ContainerSummaryStateEnum::CREATED)
	) {
		return None;
	}
	summary_name(summary).filter(|name| asleep.contains(*name))
}

struct Host {
	podman: Podman,
	supervisor: Supervisor,
	data_dir: PathBuf,
}

impl Host {
	async fn sleepers(
		&self,
		service: &str,
	) -> Result<Vec<bollard::models::ContainerSummary>, PodmanError> {
		self.podman
			.containers_with_labels(&[format!("{SERVICE_LABEL}={service}"), IDLE_LABEL.to_owned()])
			.await
	}
}

impl Sleepers for Host {
	async fn wake(&self, service: &str) -> Result<usize, PodmanError> {
		let mut started = 0;
		let asleep = sleeping(&self.data_dir).await;
		for summary in self.sleepers(service).await? {
			let Some(name) = wakeable(&summary, &asleep) else {
				continue;
			};
			self.supervisor.add(name).await;
			self.podman.start(name).await?;
			forget(&self.data_dir, name).await;
			started += 1;
		}
		Ok(started)
	}

	async fn sleep(&self, service: &str) -> Result<usize, PodmanError> {
		let mut stopped = 0;
		let summaries = self.sleepers(service).await?;
		let live: BTreeSet<String> = summaries
			.iter()
			.filter_map(|c| summary_name(c).map(str::to_owned))
			.collect();
		for summary in summaries {
			if summary.state != Some(ContainerSummaryStateEnum::RUNNING) {
				continue;
			}
			let Some(name) = summary_name(&summary) else {
				continue;
			};
			// Out of the desired set first, or the supervisor would start it again.
			self.supervisor.remove(name).await;
			put_to_sleep(
				&self.data_dir,
				&format!("podkit-{service}-"),
				&live,
				name,
				|| self.podman.stop(name),
			)
			.await?;
			stopped += 1;
		}
		Ok(stopped)
	}
}

/// Acts on one event and, when a control plane should hear of it, adds it to `log`.
async fn handle(
	actions: &impl Sleepers,
	log: &Log,
	event: &PodgateEvent,
) -> Result<(), PodmanError> {
	match event {
		PodgateEvent::WakeRequested { app } => {
			if let Some(service) = service_of(app) {
				let started = actions.wake(service).await?;
				info!(app = %app, started, "request for a sleeping application");
			}
		}
		PodgateEvent::AppIdle { app } => {
			if let Some(service) = service_of(app) {
				let stopped = actions.sleep(service).await?;
				info!(app = %app, stopped, "application idle");
			}
		}
		PodgateEvent::CanaryRegressed { .. } | PodgateEvent::RevisionDrained { .. } => {}
		PodgateEvent::Other => return Ok(()),
	}
	log.push(event.clone());
	Ok(())
}

// --- the feed ------------------------------------------------------------------------------

pub(crate) async fn get(socket: &Path, target: &str) -> io::Result<(u16, Vec<u8>)> {
	let ask = async {
		let mut stream = UnixStream::connect(socket).await?;
		stream
			.write_all(format!("GET {target} HTTP/1.0\r\nHost: podgate\r\n\r\n").as_bytes())
			.await?;
		let mut answer = Vec::new();
		stream.take(MAX_READ).read_to_end(&mut answer).await?;
		let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
		let split = answer
			.windows(4)
			.position(|w| w == b"\r\n\r\n")
			.ok_or_else(|| bad("podgate sent no header"))?;
		let status = std::str::from_utf8(&answer[..split])
			.ok()
			.and_then(|head| head.lines().next())
			.and_then(|line| line.split_whitespace().nth(1))
			.and_then(|code| code.parse().ok())
			.ok_or_else(|| bad("podgate sent no status"))?;
		Ok((status, answer.split_off(split + 4)))
	};
	tokio::time::timeout(REQUEST_TIMEOUT, ask)
		.await
		.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "podgate did not answer in time"))?
}

async fn poll(socket: &Path, after: u64, timeout_secs: u64) -> io::Result<Answer> {
	let (status, body) = get(
		socket,
		&format!("/v1/events?after={after}&timeout_secs={timeout_secs}"),
	)
	.await?;
	let invalid = |e: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, e);
	match status {
		200 => Ok(Answer::Events(
			serde_json::from_slice(&body).map_err(invalid)?,
		)),
		410 => Ok(Answer::Gone(
			serde_json::from_slice(&body).map_err(invalid)?,
		)),
		other => Err(io::Error::other(format!("podgate answered {other}"))),
	}
}

/// The newest position of the feed, without handling anything.
async fn resync(socket: &Path) -> io::Result<Cursor> {
	match newest(poll(socket, 0, 0).await?) {
		Ok(cursor) => Ok(cursor),
		// The ring moved past the start: ask from its oldest event.
		Err(oldest) => match newest(poll(socket, oldest, 0).await?) {
			Ok(cursor) => Ok(cursor),
			Err(oldest) => Err(io::Error::other(format!(
				"podgate's feed keeps moving, oldest event {oldest}"
			))),
		},
	}
}

async fn load_cursor(path: &Path) -> Option<Cursor> {
	let bytes = tokio::fs::read(path).await.ok()?;
	serde_json::from_slice(&bytes)
		.inspect_err(
			|e| warn!(error = %e, "events.cursor is corrupt, starting from the newest event"),
		)
		.ok()
}

async fn save_cursor(path: &Path, cursor: &Cursor) {
	let written = match serde_json::to_vec(cursor) {
		Ok(bytes) => write_atomic(path, &bytes).await,
		Err(e) => Err(e.into()),
	};
	if let Err(e) = written {
		warn!(error = %e, "persisting events.cursor failed");
	}
}

#[derive(Debug, thiserror::Error)]
enum StepError {
	#[error("podgate's admin socket: {0}")]
	Feed(#[from] io::Error),
	#[error("{0}")]
	Podman(#[from] PodmanError),
}

/// One poll and what follows from it.
async fn step(
	socket: &Path,
	cursor_path: &Path,
	cursor: &mut Option<Cursor>,
	actions: &impl Sleepers,
	log: &Log,
) -> Result<(), StepError> {
	let Some(current) = cursor.clone() else {
		let fresh = resync(socket).await?;
		save_cursor(cursor_path, &fresh).await;
		*cursor = Some(fresh);
		return Ok(());
	};
	match plan(&current, poll(socket, current.seq, POLL_SECS).await?) {
		Plan::Resync => {
			let fresh = resync(socket).await?;
			info!(boot_id = %fresh.boot_id, seq = fresh.seq, "podgate's feed restarted, following from now");
			save_cursor(cursor_path, &fresh).await;
			*cursor = Some(fresh);
		}
		Plan::Handle(events) => {
			let mut at = current;
			for (seq, event) in events {
				match event {
					None => warn!(
						boot_id = %at.boot_id, seq,
						"podgate sent an event this build cannot read, skipping it"
					),
					Some(event) => match handle(actions, log, &event).await {
						Ok(()) => {}
						// Podman answered that it will not do it: it would say so again, and the
						// events behind this one would wait for it for good.
						Err(e) if !e.is_transient() => warn!(
							boot_id = %at.boot_id, seq, event = ?event, error = %e,
							"podman refused what podgate's event asks for, skipping it"
						),
						Err(e) => return Err(e.into()),
					},
				}
				at.seq = seq;
				save_cursor(cursor_path, &at).await;
				*cursor = Some(at.clone());
			}
		}
	}
	Ok(())
}

/// Follows podgate's feed for as long as the agent runs. podgate may not run yet, or at all.
pub fn spawn(podman: Podman, supervisor: Supervisor, data_dir: PathBuf) {
	tokio::spawn(async move {
		let socket = data_dir.join("podgate/run/admin.sock");
		let cursor_path = data_dir.join("podgate/events.cursor");
		let mut cursor = load_cursor(&cursor_path).await;
		let host = Host {
			podman,
			supervisor,
			data_dir,
		};
		let mut backoff = Backoff::default();
		loop {
			match step(&socket, &cursor_path, &mut cursor, &host, log()).await {
				Ok(()) => backoff.reset(),
				Err(e) => {
					let delay = backoff.next();
					match &e {
						StepError::Feed(io)
							if matches!(
								io.kind(),
								io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
							) =>
						{
							debug!(delay = ?delay, "podgate is not running: {e}");
						}
						_ => warn!(delay = ?delay, "following podgate's events failed: {e}"),
					}
					tokio::time::sleep(delay).await;
				}
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use std::cell::RefCell;

	use super::*;

	fn feed(boot_id: &str, events: &[(u64, &str)]) -> Answer {
		let events: Vec<serde_json::Value> = events
			.iter()
			.map(|(seq, kind)| serde_json::json!({"seq": seq, "kind": kind, "app": "podkit-app-7"}))
			.collect();
		Answer::Events(
			serde_json::from_value(serde_json::json!({"boot_id": boot_id, "events": events}))
				.unwrap(),
		)
	}

	fn cursor(boot_id: &str, seq: u64) -> Cursor {
		Cursor {
			boot_id: boot_id.to_owned(),
			seq,
		}
	}

	#[test]
	fn podgate_event_shapes_parse_and_unknown_kinds_are_kept_apart() {
		let body = r#"{"boot_id":"b1","events":[
			{"seq":1,"kind":"wake_requested","app":"podkit-app-7"},
			{"seq":2,"kind":"certificate_issued","hosts":["a.test"],"cert_pem":"x","key_pem":"y"},
			{"seq":3,"kind":"canary_regressed","app":"podkit-app-7","revision":"d-4","error_permille":80},
			{"seq":4,"kind":"revision_drained","app":"podkit-app-7","revision":"d-3"}]}"#;
		let feed: Feed = serde_json::from_str(body).unwrap();
		let kinds: Vec<_> = feed
			.events
			.iter()
			.map(|e| match e {
				Entry::Event(raw) => (raw.seq, &raw.event),
				Entry::Unreadable(v) => panic!("unreadable: {v}"),
			})
			.collect();
		assert_eq!(
			kinds,
			[
				(
					1,
					&PodgateEvent::WakeRequested {
						app: "podkit-app-7".into()
					}
				),
				(2, &PodgateEvent::Other),
				(
					3,
					&PodgateEvent::CanaryRegressed {
						app: "podkit-app-7".into(),
						revision: "d-4".into(),
						error_permille: 80
					}
				),
				(
					4,
					&PodgateEvent::RevisionDrained {
						app: "podkit-app-7".into(),
						revision: "d-3".into()
					}
				),
			]
		);
	}

	#[test]
	fn a_feed_of_the_same_boot_is_handled_from_the_cursor_on() {
		let answer = feed(
			"b1",
			&[(4, "app_idle"), (5, "wake_requested"), (6, "app_idle")],
		);
		let Plan::Handle(events) = plan(&cursor("b1", 4), answer) else {
			panic!("same boot must be handled");
		};
		let seqs: Vec<u64> = events.iter().map(|(seq, _)| *seq).collect();
		assert_eq!(seqs, [5, 6]);
		assert!(events.iter().all(|(_, event)| event.is_some()));
	}

	#[test]
	fn another_boot_or_a_410_starts_from_the_newest_without_replaying() {
		assert_eq!(
			plan(
				&cursor("b1", 4),
				feed("b2", &[(1, "app_idle"), (2, "app_idle")])
			),
			Plan::Resync
		);
		let gone = Answer::Gone(Gone { oldest: 900 });
		assert_eq!(plan(&cursor("b1", 4), gone), Plan::Resync);
	}

	#[test]
	fn the_newest_position_is_the_last_event_or_zero_and_a_410_names_where_to_ask_from() {
		assert_eq!(
			newest(feed("b2", &[(1, "app_idle"), (7, "app_idle")])).unwrap(),
			cursor("b2", 7)
		);
		assert_eq!(newest(feed("b2", &[])).unwrap(), cursor("b2", 0));
		let gone = Answer::Gone(Gone { oldest: 900 });
		assert_eq!(newest(gone), Err(900));
	}

	#[test]
	fn backoff_doubles_from_one_second_to_thirty_and_starts_over() {
		let mut backoff = Backoff::default();
		let delays: Vec<u64> = (0..8).map(|_| backoff.next().as_secs()).collect();
		assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
		backoff.reset();
		assert_eq!(backoff.next(), Duration::from_secs(1));
		for _ in 0..100 {
			backoff.next();
		}
		assert_eq!(backoff.next(), BACKOFF_MAX);
	}

	#[tokio::test]
	async fn the_cursor_is_persisted_and_a_corrupt_file_starts_over() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("events.cursor");
		assert_eq!(load_cursor(&path).await, None);
		save_cursor(&path, &cursor("b1", 12)).await;
		assert_eq!(load_cursor(&path).await, Some(cursor("b1", 12)));
		tokio::fs::write(&path, b"{not json").await.unwrap();
		assert_eq!(load_cursor(&path).await, None);
	}

	fn app_idle(seq_hint: &str) -> PodgateEvent {
		PodgateEvent::AppIdle {
			app: format!("podkit-{seq_hint}"),
		}
	}

	#[test]
	fn the_log_numbers_events_keeps_a_bounded_window_and_says_when_a_reader_fell_behind() {
		let log = Log::with_boot_id("boot".to_owned());
		let empty = log.after(0).unwrap();
		assert_eq!((empty.latest, empty.events.len()), (0, 0));
		for i in 0..LOG_CAPACITY + 10 {
			log.push(app_idle(&format!("app-{i}")));
		}
		// 1034 events were pushed; the oldest 10 are gone.
		let newest = (LOG_CAPACITY + 10) as u64;
		let all = log.after(10).unwrap();
		assert_eq!(all.boot_id, "boot");
		assert_eq!(all.events.len(), LOG_CAPACITY);
		assert_eq!(all.events[0].seq, 11);
		assert_eq!(all.events.last().unwrap().seq, newest);
		assert_eq!(all.latest, newest);
		assert_eq!(
			log.after(9),
			Err(PodgateEventsGone {
				boot_id: "boot".into(),
				oldest: 11
			})
		);
		assert_eq!(log.after(0).unwrap_err().oldest, 11);
		// A reader that is up to date gets nothing, and one from the future gets the newest number.
		assert!(log.after(newest).unwrap().events.is_empty());
		let future = log.after(u64::MAX).unwrap();
		assert_eq!((future.events.len(), future.latest), (0, newest));
	}

	#[test]
	fn the_agent_restarts_with_a_new_boot_id() {
		assert_ne!(
			Log::default().after(0).unwrap().boot_id,
			Log::default().after(0).unwrap().boot_id
		);
	}

	#[test]
	fn podgate_app_ids_name_the_service() {
		assert_eq!(service_of("podkit-app-7"), Some("app-7"));
		assert_eq!(service_of("podkit-stack-3-web"), Some("stack-3-web"));
		assert_eq!(service_of("other-app-7"), None);
		assert_eq!(service_of("podkit"), None);
	}

	#[derive(Default)]
	struct Fake {
		calls: RefCell<Vec<String>>,
		fail: bool,
		/// A wake of this service is refused by Podman for good.
		refused: Option<&'static str>,
		/// A wake of this service fails because Podman cannot be reached.
		unreachable: Option<&'static str>,
	}

	#[allow(
		clippy::unused_async_trait_impl,
		reason = "a stand-in for Podman calls"
	)]
	impl Sleepers for Fake {
		async fn wake(&self, service: &str) -> Result<usize, PodmanError> {
			self.calls.borrow_mut().push(format!("wake {service}"));
			if self.fail || self.refused == Some(service) {
				return Err(PodmanError::Invalid("podman is down".into()));
			}
			if self.unreachable == Some(service) {
				return Err(PodmanError::Io(io::Error::other("podman is restarting")));
			}
			Ok(1)
		}

		async fn sleep(&self, service: &str) -> Result<usize, PodmanError> {
			self.calls.borrow_mut().push(format!("sleep {service}"));
			Ok(1)
		}
	}

	#[tokio::test]
	async fn wake_and_idle_act_and_every_handled_event_is_logged_but_unknown_ones_are_not() {
		let fake = Fake::default();
		let log = Log::with_boot_id("b".into());
		let canary = PodgateEvent::CanaryRegressed {
			app: "podkit-app-7".into(),
			revision: "d-4".into(),
			error_permille: 80,
		};
		for event in [
			PodgateEvent::WakeRequested {
				app: "podkit-app-7".into(),
			},
			PodgateEvent::AppIdle {
				app: "podkit-app-7".into(),
			},
			canary.clone(),
			PodgateEvent::Other,
		] {
			handle(&fake, &log, &event).await.unwrap();
		}
		assert_eq!(*fake.calls.borrow(), ["wake app-7", "sleep app-7"]);
		let logged = log.after(0).unwrap().events;
		assert_eq!(logged.len(), 3);
		assert_eq!(logged[2].event, canary);
		assert_eq!(logged[2].seq, 3);
	}

	#[tokio::test]
	async fn a_failed_wake_is_not_logged_so_the_poll_repeats_it() {
		let fake = Fake {
			fail: true,
			..Fake::default()
		};
		let log = Log::with_boot_id("b".into());
		let event = PodgateEvent::WakeRequested {
			app: "podkit-app-7".into(),
		};
		assert!(handle(&fake, &log, &event).await.is_err());
		assert!(log.after(0).unwrap().events.is_empty());
	}

	fn summary(name: &str, state: ContainerSummaryStateEnum) -> bollard::models::ContainerSummary {
		bollard::models::ContainerSummary {
			names: Some(vec![format!("/{name}")]),
			state: Some(state),
			..Default::default()
		}
	}

	#[test]
	fn a_wake_starts_only_the_containers_the_agent_put_to_sleep() {
		let asleep = BTreeSet::from(["podkit-app-7-12".to_owned()]);
		let exited = ContainerSummaryStateEnum::EXITED;
		assert_eq!(
			wakeable(&summary("podkit-app-7-12", exited), &asleep),
			Some("podkit-app-7-12")
		);
		assert_eq!(
			wakeable(&summary("podkit-app-7-13", exited), &asleep),
			None,
			"stopped by someone: it keeps its idle label and stays stopped"
		);
		assert_eq!(
			wakeable(
				&summary("podkit-app-7-12", ContainerSummaryStateEnum::RUNNING),
				&asleep
			),
			None
		);
	}

	#[tokio::test]
	async fn sleeping_containers_are_remembered_until_they_start() {
		let dir = tempfile::tempdir().unwrap();
		tokio::fs::create_dir_all(dir.path().join("podgate"))
			.await
			.unwrap();
		assert!(sleeping(dir.path()).await.is_empty());
		let live = |names: &[&str]| {
			names
				.iter()
				.map(|n| (*n).to_owned())
				.collect::<BTreeSet<_>>()
		};
		mark_asleep(
			dir.path(),
			"podkit-app-7-",
			&live(&["podkit-app-7-12"]),
			"podkit-app-7-12",
		)
		.await;
		mark_asleep(
			dir.path(),
			"podkit-app-8-",
			&live(&["podkit-app-8-13"]),
			"podkit-app-8-13",
		)
		.await;
		assert_eq!(
			sleeping(dir.path()).await,
			BTreeSet::from(["podkit-app-7-12".to_owned(), "podkit-app-8-13".to_owned()])
		);
		// A deploy replaced 7-12 with 7-14; when 7-14 sleeps, the dead entry goes, the other app's stays.
		mark_asleep(
			dir.path(),
			"podkit-app-7-",
			&live(&["podkit-app-7-14"]),
			"podkit-app-7-14",
		)
		.await;
		assert_eq!(
			sleeping(dir.path()).await,
			BTreeSet::from(["podkit-app-7-14".to_owned(), "podkit-app-8-13".to_owned()])
		);
		forget(dir.path(), "podkit-app-7-14").await;
		forget(dir.path(), "podkit-app-7-12").await;
		assert_eq!(
			sleeping(dir.path()).await,
			BTreeSet::from(["podkit-app-8-13".to_owned()])
		);
	}

	/// A podgate stand-in on a unix socket that answers every request with `body`.
	fn serve_once(socket: &Path, status: &str, body: String) {
		let listener = tokio::net::UnixListener::bind(socket).unwrap();
		let status = status.to_owned();
		tokio::spawn(async move {
			let (mut stream, _) = listener.accept().await.unwrap();
			let mut request = [0_u8; 1024];
			let n = stream.read(&mut request).await.unwrap();
			let text = String::from_utf8_lossy(&request[..n]).into_owned();
			stream
				.write_all(
					format!(
						"HTTP/1.0 {status}\r\ncontent-type: application/json\r\n\r\n{body}\n---{}",
						text.lines().next().unwrap_or_default()
					)
					.as_bytes(),
				)
				.await
				.unwrap();
		});
	}

	/// A podgate stand-in on a unix socket that answers its one request with exactly `body`.
	fn serve_body(socket: &Path, body: String) {
		let listener = tokio::net::UnixListener::bind(socket).unwrap();
		tokio::spawn(async move {
			let (mut stream, _) = listener.accept().await.unwrap();
			let mut request = [0_u8; 1024];
			let _ = stream.read(&mut request).await.unwrap();
			stream
				.write_all(
					format!("HTTP/1.0 200 OK\r\ncontent-type: application/json\r\n\r\n{body}")
						.as_bytes(),
				)
				.await
				.unwrap();
		});
	}

	/// What one poll of a feed with `events` does: the cursor it ends at, what the agent did, and
	/// what it logged.
	async fn run_step(
		events: serde_json::Value,
		fake: &Fake,
	) -> (Result<(), StepError>, Cursor, Vec<PodgateEventRecord>) {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("admin.sock");
		serve_body(
			&socket,
			serde_json::json!({"boot_id": "b1", "events": events}).to_string(),
		);
		let log = Log::with_boot_id("b".into());
		let mut at = Some(cursor("b1", 0));
		let result = step(
			&socket,
			&dir.path().join("events.cursor"),
			&mut at,
			fake,
			&log,
		)
		.await;
		(result, at.unwrap(), log.after(0).unwrap().events)
	}

	#[tokio::test]
	async fn an_event_podman_refuses_or_nobody_can_read_does_not_stall_the_feed_behind_it() {
		let fake = Fake {
			refused: Some("app-7"),
			..Fake::default()
		};
		let (result, at, logged) = run_step(
			serde_json::json!([
				{"seq": 1, "kind": "wake_requested", "app": "podkit-app-7"},
				{"seq": 2, "kind": "app_idle"},
				{"seq": 3, "kind": "app_idle", "app": "podkit-app-8"},
			]),
			&fake,
		)
		.await;
		result.unwrap();
		assert_eq!(*fake.calls.borrow(), ["wake app-7", "sleep app-8"]);
		assert_eq!(at.seq, 3, "the position moved past both");
		assert_eq!(logged.len(), 1);
		assert_eq!(
			logged[0].event,
			PodgateEvent::AppIdle {
				app: "podkit-app-8".into()
			}
		);
	}

	#[tokio::test]
	async fn an_unreadable_event_last_in_the_poll_is_passed_so_it_is_not_asked_for_again() {
		let (result, at, logged) = run_step(
			serde_json::json!([{"seq": 1, "kind": "wake_requested"}]),
			&Fake::default(),
		)
		.await;
		result.unwrap();
		assert_eq!(at.seq, 1);
		assert!(logged.is_empty());
	}

	#[tokio::test]
	async fn an_event_that_failed_because_podman_was_unreachable_is_tried_again() {
		let fake = Fake {
			unreachable: Some("app-7"),
			..Fake::default()
		};
		let (result, at, _) = run_step(
			serde_json::json!([
				{"seq": 1, "kind": "wake_requested", "app": "podkit-app-7"},
				{"seq": 2, "kind": "app_idle", "app": "podkit-app-8"},
			]),
			&fake,
		)
		.await;
		assert!(result.is_err());
		assert_eq!(at.seq, 0, "the position stays before it");
		assert_eq!(
			*fake.calls.borrow(),
			["wake app-7"],
			"nothing behind it ran yet"
		);
	}

	#[tokio::test]
	async fn a_container_is_recorded_asleep_before_it_is_stopped_and_forgotten_when_the_stop_fails()
	{
		let dir = tempfile::tempdir().unwrap();
		tokio::fs::create_dir_all(dir.path().join("podgate"))
			.await
			.unwrap();
		let live = BTreeSet::from(["podkit-app-7-12".to_owned()]);
		put_to_sleep(
			dir.path(),
			"podkit-app-7-",
			&live,
			"podkit-app-7-12",
			async || {
				assert!(
					sleeping(dir.path()).await.contains("podkit-app-7-12"),
					"an agent that dies while the stop runs must still know it is asleep"
				);
				Ok(())
			},
		)
		.await
		.unwrap();
		assert!(sleeping(dir.path()).await.contains("podkit-app-7-12"));

		forget(dir.path(), "podkit-app-7-12").await;
		let failed = put_to_sleep(
			dir.path(),
			"podkit-app-7-",
			&live,
			"podkit-app-7-12",
			async || Err(PodmanError::Invalid("cannot stop".into())),
		)
		.await;
		assert!(failed.is_err());
		assert!(
			sleeping(dir.path()).await.is_empty(),
			"a container that did not stop is not asleep"
		);
	}

	#[test]
	fn only_answers_that_will_not_change_are_poison() {
		assert!(PodmanError::Io(io::Error::other("x")).is_transient());
		assert!(!PodmanError::Invalid("x".into()).is_transient());
		assert!(!PodmanError::Build("x".into()).is_transient());
	}

	#[tokio::test]
	async fn a_poll_asks_for_the_position_and_reads_the_answer_over_the_socket() {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("admin.sock");
		serve_once(
			&socket,
			"410 Gone",
			r#"{"error":"gone","boot_id":"b9","oldest":40}"#.to_owned(),
		);
		let (status, body) = get(&socket, "/v1/events?after=3&timeout_secs=25")
			.await
			.unwrap();
		assert_eq!(status, 410);
		assert!(String::from_utf8_lossy(&body).contains(r#""oldest":40"#));
		assert!(
			String::from_utf8_lossy(&body)
				.ends_with("---GET /v1/events?after=3&timeout_secs=25 HTTP/1.0"),
			"{}",
			String::from_utf8_lossy(&body)
		);
	}

	#[tokio::test]
	async fn a_missing_socket_is_not_found_so_the_loop_stays_quiet() {
		let dir = tempfile::tempdir().unwrap();
		let err = poll(&dir.path().join("none.sock"), 0, 0).await.unwrap_err();
		assert_eq!(err.kind(), io::ErrorKind::NotFound);
	}
}
