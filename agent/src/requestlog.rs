//! The request log: one line per request to an application that asked for it.
//!
//! Traefik writes the lines of the routers that log into a tmpfs inside its own container
//! ([`crate::ingress::ACCESS_LOG_DIR`]). [`spawn`] takes them out every couple of seconds,
//! through one shell loop it keeps running in that container while anything logs,
//! drops what the application does not keep (the query string, all or part of the client's
//! address) and only then writes to the server's disk, one directory of rotating files per
//! application under `<data dir>/requests/`, as [`crate::logstore`] does for container logs.
//! Retention and the size cap are applied here, from the last configuration the control plane
//! gave, so they hold while it is away.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use bollard::container::LogOutput;
use bollard::exec::StartExecResults;
use futures_util::StreamExt as _;
use proto::requests::{
	ClientIpMode, RequestEntry, RequestLogApp, RequestLogConfig, RequestLogStatus,
	RequestSearchRequest, RequestSearchResult, RequestSummary,
};
use proto::{LogRecord, Stream};
use serde::Deserialize;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};

use crate::logstore::detect::parse_rfc3339_ms;
use crate::logstore::files::{Files, now};
use crate::logstore::{BadConfig, LogStore, write_private};
use crate::podman::Podman;

/// The longest retention an application may ask for.
pub const MAX_RETENTION_HOURS: u32 = 7 * 24;
/// The smallest size cap: a segment is 4 MiB.
pub const MIN_MAX_BYTES: u64 = 16 << 20;
/// What a server keeps until it is told otherwise.
const DEFAULT_MAX_BYTES: u64 = 256 << 20;
/// The most lines one search returns.
pub const MAX_LIMIT: usize = 2000;
/// A segment spans at most this, which bounds how late retention is.
const SEGMENT_SPAN_MS: i64 = 3_600_000;
/// A search stops after this long or this many bytes and says it is partial.
const MAX_READ: Duration = Duration::from_secs(10);
const MAX_READ_BYTES: u64 = 256 << 20;
/// Different paths a search counts for its busiest one.
const MAX_PATHS: usize = 10_000;
/// The longest path, host and method stored.
const MAX_PATH: usize = 2048;
const MAX_HOST: usize = 253;
const MAX_METHOD: usize = 32;
/// The most of one unfinished line kept while it arrives.
const MAX_LINE_BUFFER: usize = 4 << 20;
const CONFIG_FILE: &str = "config.json";

/// How often the proxy's lines are taken while some application logs, and while none does (a
/// router of a switched-off application keeps writing until its next deploy).
const DRAIN: Duration = Duration::from_secs(2);
const IDLE_DRAIN: Duration = Duration::from_secs(30);
const MAINTAIN: Duration = Duration::from_secs(60);
/// The most a failed drain waits before it tries again.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A drain loop that says nothing for this long is given up.
const DRAIN_SILENCE: Duration = Duration::from_secs(30);

/// Runs in the proxy's container. For each `take` it reads on stdin it moves the log aside, has
/// Traefik open a new one (`USR1`), prints the old (first one a killed loop left) and then a
/// line with a single `.`. It only prints when asked, so a slow reader holds it back and the
/// log fills its tmpfs and no more. It ends on anything else, on a closed stdin, or after a
/// minute without a request; a loop left by an agent that went away is killed by the next one.
const DRAIN_SCRIPT: &str = r#"cd /run/podkit-access 2>/dev/null || exit 0
old=$(cat drain.pid 2>/dev/null)
if [ -n "$old" ] && grep -q podkit-drain "/proc/$old/cmdline" 2>/dev/null; then
	pkill -P "$old"
	kill "$old"
fi
echo $$ > drain.pid
while read -r -t 60 word && [ "$word" = take ]; do
	[ -f batch ] || { [ -s access.log ] && mv access.log batch; }
	if [ -f batch ]; then
		kill -USR1 1
		sleep 0.1
		cat batch && rm -f batch
		echo
	fi
	echo .
done"#;

/// Removes the whole lines at the front of `buffer` and returns them, and whether the last was
/// the end of a batch. A line cut by the stream stays for the next chunk.
fn whole_lines(buffer: &mut Vec<u8>) -> (Vec<u8>, bool) {
	let Some(end) = buffer.iter().rposition(|b| *b == b'\n') else {
		return (Vec::new(), false);
	};
	let mut lines: Vec<u8> = buffer.drain(..=end).collect();
	let done = lines == b".\n" || lines.ends_with(b"\n.\n");
	if done {
		lines.truncate(lines.len() - 2);
	}
	(lines, done)
}

/// A running [`DRAIN_SCRIPT`].
struct Session {
	input: Pin<Box<dyn AsyncWrite + Send>>,
	output:
		Pin<Box<dyn futures_util::Stream<Item = Result<LogOutput, bollard::errors::Error>> + Send>>,
}

impl Session {
	async fn open(podman: &Podman, proxy: &str) -> Result<Self, String> {
		let started = podman
			.exec_duplex(proxy, &["sh", "-c", DRAIN_SCRIPT, "podkit-drain"])
			.await
			.map_err(|e| e.to_string())?;
		match started {
			StartExecResults::Attached { output, input } => Ok(Self { input, output }),
			StartExecResults::Detached => Err("the drain started detached".to_owned()),
		}
	}

	async fn say(&mut self, word: &str) -> Result<(), String> {
		let write = async {
			self.input.write_all(word.as_bytes()).await?;
			self.input.flush().await
		};
		tokio::time::timeout(DRAIN_SILENCE, write)
			.await
			.map_err(|_| "the drain does not take its input".to_owned())?
			.map_err(|e| e.to_string())
	}

	/// Takes one batch and stores it as it arrives.
	async fn take(
		&mut self,
		store: &Arc<RequestStore>,
		logs: &Arc<LogStore>,
	) -> Result<(), String> {
		self.say("take\n").await?;
		let mut buffer = Vec::new();
		loop {
			let chunk = tokio::time::timeout(DRAIN_SILENCE, self.output.next())
				.await
				.map_err(|_| "the drain went silent".to_owned())?
				.ok_or_else(|| "the drain ended".to_owned())?
				.map_err(|e| e.to_string())?;
			let LogOutput::StdOut { message } = chunk else {
				continue;
			};
			buffer.extend_from_slice(&message);
			let (lines, done) = whole_lines(&mut buffer);
			if !lines.is_empty() {
				let (store, logs) = (Arc::clone(store), Arc::clone(logs));
				tokio::task::spawn_blocking(move || {
					store.ingest(&String::from_utf8_lossy(&lines), &logs);
				})
				.await
				.map_err(|e| e.to_string())?;
			}
			if done {
				return Ok(());
			}
			// No line of Traefik's is this long; what is left of it will not parse.
			if buffer.len() > MAX_LINE_BUFFER {
				buffer.clear();
			}
		}
	}

	/// Ends the loop and waits until it is gone.
	async fn close(mut self) {
		if self.say("quit\n").await.is_ok() {
			let _ = tokio::time::timeout(DRAIN_SILENCE, async {
				while self.output.next().await.is_some() {}
			})
			.await;
		}
	}
}

/// Takes the proxy's lines: keeps a [`Session`] open while something logs.
pub struct Drainer {
	proxy: String,
	session: Option<Session>,
	backoff: Duration,
	retry_at: Option<Instant>,
	idle_at: Option<Instant>,
}

impl Drainer {
	/// For the proxy container named `proxy`.
	#[must_use]
	pub fn new(proxy: &str) -> Self {
		Self {
			proxy: proxy.to_owned(),
			session: None,
			backoff: DRAIN,
			retry_at: None,
			idle_at: None,
		}
	}

	/// One turn, every [`DRAIN`].
	pub async fn tick(&mut self, podman: &Podman, store: &Arc<RequestStore>, logs: &Arc<LogStore>) {
		let logging = store.any_enabled();
		if logging {
			if self.retry_at.is_some_and(|at| Instant::now() < at) {
				return;
			}
		} else {
			if let Some(session) = self.session.take() {
				session.close().await;
			}
			// A server nothing was ever recorded on is left alone.
			if store.config().apps.is_empty()
				|| self.idle_at.is_some_and(|at| at.elapsed() < IDLE_DRAIN)
			{
				return;
			}
			self.idle_at = Some(Instant::now());
		}
		let taken = async {
			let mut session = match self.session.take() {
				Some(session) => session,
				None => Session::open(podman, &self.proxy).await?,
			};
			session.take(store, logs).await?;
			Ok::<_, String>(session)
		}
		.await;
		match taken {
			Ok(session) if logging => {
				self.session = Some(session);
				self.backoff = DRAIN;
				self.retry_at = None;
			}
			Ok(session) => session.close().await,
			// No Traefik on this server, or it is being replaced.
			Err(e) => {
				tracing::debug!(error = %e, "no access log to take");
				self.retry_at = Some(Instant::now() + self.backoff);
				self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
			}
		}
	}
}

/// The request log of one agent.
pub struct RequestStore {
	files: Files,
	/// Held for reading while lines are written, so that a removed application's lines are not
	/// written back.
	config: RwLock<RequestLogConfig>,
}

/// The store of an agent data directory: the same one for the collector and the routes.
#[must_use]
pub fn for_dir(data_dir: &Path) -> Arc<RequestStore> {
	static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RequestStore>>>> = OnceLock::new();
	let mut all = REGISTRY
		.get_or_init(Mutex::default)
		.lock()
		.unwrap_or_else(PoisonError::into_inner);
	Arc::clone(
		all.entry(data_dir.to_path_buf())
			.or_insert_with(|| Arc::new(RequestStore::open(&data_dir.join("requests")))),
	)
}

fn service(application: i64) -> String {
	format!("app-{application}")
}

/// The application a router of podkit belongs to: `app-7`, `app-7-secure`, ... from the Docker
/// provider, with the entrypoint in front when Traefik split one router over several.
fn application_of(router: &str) -> Option<i64> {
	let name = router.strip_suffix("@docker")?;
	let name = ["web-", "websecure-", "private-", "tunnel-"]
		.iter()
		.find_map(|e| name.strip_prefix(e))
		.unwrap_or(name);
	let rest = name.strip_prefix("app-")?;
	let digits = rest
		.find(|c: char| !c.is_ascii_digit())
		.unwrap_or(rest.len());
	if !matches!(rest.as_bytes().get(digits), None | Some(b'-')) {
		return None;
	}
	rest[..digits].parse().ok()
}

/// A line of Traefik's JSON access log, the fields podkit asks for.
#[derive(Deserialize)]
struct Raw {
	#[serde(rename = "StartUTC")]
	start: String,
	#[serde(rename = "RequestMethod", default)]
	method: String,
	#[serde(rename = "RequestHost", default)]
	host: String,
	#[serde(rename = "RequestPath", default)]
	path: String,
	#[serde(rename = "DownstreamStatus", default)]
	status: u16,
	/// Nanoseconds.
	#[serde(rename = "Duration", default)]
	duration: u64,
	#[serde(rename = "DownstreamContentSize", default)]
	bytes: u64,
	#[serde(rename = "ClientHost", default)]
	client: String,
	#[serde(rename = "RouterName")]
	router: String,
}

/// `text` cut to `max` bytes, with control characters and the ones that reorder text on a
/// screen percent-encoded: a stored line cannot drive a terminal or disguise itself.
fn clean(text: &str, max: usize) -> String {
	let mut out = String::with_capacity(text.len().min(max));
	for c in text.chars() {
		let hostile = c.is_control()
			|| matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
		if out.len()
			+ if hostile {
				3 * c.len_utf8()
			} else {
				c.len_utf8()
			}
			> max
		{
			break;
		}
		if hostile {
			for byte in c.encode_utf8(&mut [0; 4]).bytes() {
				let _ = write!(out, "%{byte:02X}");
			}
		} else {
			out.push(c);
		}
	}
	out
}

/// The client's address as `mode` keeps it. Behind another proxy the value is its
/// `X-Forwarded-For`, whose last entry is the one that proxy added.
fn client_address(value: &str, mode: ClientIpMode) -> String {
	if mode == ClientIpMode::None {
		return String::new();
	}
	let last = value.rsplit(',').next().unwrap_or_default().trim();
	let Ok(address) = last.parse::<IpAddr>() else {
		return String::new();
	};
	let address = address.to_canonical();
	if mode == ClientIpMode::Full {
		return address.to_string();
	}
	match address {
		IpAddr::V4(v4) => Ipv4Addr::from(u32::from(v4) & 0xffff_ff00).to_string(),
		IpAddr::V6(v6) => Ipv6Addr::from(u128::from(v6) & (u128::MAX << 80)).to_string(),
	}
}

fn entry(raw: &Raw, app: &RequestLogApp) -> Option<RequestEntry> {
	let ts = parse_rfc3339_ms(&raw.start)?;
	let path = raw.path.split('#').next().unwrap_or_default();
	let path = if app.keep_query {
		path
	} else {
		path.split('?').next().unwrap_or_default()
	};
	let host = raw.host.rsplit('@').next().unwrap_or_default();
	#[allow(clippy::cast_precision_loss, reason = "a duration in milliseconds")]
	let duration_ms = (raw.duration / 1000) as f64 / 1000.0;
	Some(RequestEntry {
		ts,
		method: clean(&raw.method, MAX_METHOD),
		host: clean(host, MAX_HOST),
		path: clean(path, MAX_PATH),
		status: raw.status,
		duration_ms,
		bytes: raw.bytes,
		client: client_address(&raw.client, app.client_ip),
		router: clean(&raw.router, MAX_HOST),
	})
}

fn matches(e: &RequestEntry, req: &RequestSearchRequest, text: Option<&str>) -> bool {
	req.status_class
		.is_none_or(|class| e.status / 100 == u16::from(class))
		&& req
			.method
			.as_deref()
			.is_none_or(|m| e.method.eq_ignore_ascii_case(m))
		&& req
			.path_prefix
			.as_deref()
			.is_none_or(|p| e.path.starts_with(p))
		&& req.min_duration_ms.is_none_or(|min| e.duration_ms >= min)
		&& text.is_none_or(|needle| {
			format!(
				"{} {} {} {} {}",
				e.method, e.host, e.path, e.status, e.client
			)
			.to_lowercase()
			.contains(needle)
		})
}

/// The `q` quantile of `sorted`, by the nearest rank.
fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
	#[allow(
		clippy::cast_precision_loss,
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a rank within the slice"
	)]
	let rank = (q * sorted.len() as f64).ceil() as usize;
	sorted.get(rank.saturating_sub(1)).copied()
}

impl RequestStore {
	/// Opens (or creates) the store and reads its saved settings.
	#[must_use]
	pub fn open(dir: &Path) -> Self {
		let _ = std::fs::create_dir_all(dir);
		// Paths and addresses: nobody but the agent's user reads them.
		let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
		let config = std::fs::read(dir.join(CONFIG_FILE))
			.ok()
			.and_then(|b| serde_json::from_slice(&b).ok())
			.unwrap_or(RequestLogConfig {
				max_bytes: DEFAULT_MAX_BYTES,
				apps: Vec::new(),
			});
		Self {
			files: Files::with_segment_span(dir.to_path_buf(), SEGMENT_SPAN_MS),
			config: RwLock::new(config),
		}
	}

	fn config(&self) -> std::sync::RwLockReadGuard<'_, RequestLogConfig> {
		self.config.read().unwrap_or_else(PoisonError::into_inner)
	}

	fn any_enabled(&self) -> bool {
		self.config().apps.iter().any(|a| a.enabled)
	}

	/// Replaces the settings, deletes the lines of applications no longer listed and applies
	/// retention at once.
	///
	/// # Errors
	/// A number is out of range, or the disk refuses.
	pub fn set_config(&self, config: RequestLogConfig) -> Result<RequestLogStatus, BadConfig> {
		if config.max_bytes < MIN_MAX_BYTES {
			return Err(BadConfig("the size cap must be at least 16 MiB".to_owned()));
		}
		if config
			.apps
			.iter()
			.any(|a| a.team_max_bytes != 0 && a.team_max_bytes < MIN_MAX_BYTES)
		{
			return Err(BadConfig("the size cap must be at least 16 MiB".to_owned()));
		}
		if config
			.apps
			.iter()
			.any(|a| !(1..=MAX_RETENTION_HOURS).contains(&a.retention_hours))
		{
			return Err(BadConfig(format!(
				"retention must be between 1 and {MAX_RETENTION_HOURS} hours"
			)));
		}
		let save =
			|e: std::io::Error| BadConfig(format!("could not save the request log settings: {e}"));
		let json = serde_json::to_vec(&config).map_err(|e| BadConfig(e.to_string()))?;
		{
			let mut current = self.config.write().unwrap_or_else(PoisonError::into_inner);
			if *current != config {
				write_private(&self.files.dir().join(CONFIG_FILE), &json).map_err(save)?;
				*current = config;
			}
			for svc in self.files.services() {
				if !current
					.apps
					.iter()
					.any(|a| service(a.application_id) == svc)
				{
					self.files.remove_service(&svc).map_err(save)?;
				}
			}
		}
		self.maintain();
		Ok(RequestLogStatus {
			bytes: self
				.config()
				.apps
				.iter()
				.filter_map(|a| {
					let bytes: u64 = self
						.files
						.segments(&service(a.application_id))
						.iter()
						.map(|s| s.size)
						.sum();
					(bytes > 0).then_some((a.application_id, bytes))
				})
				.collect(),
		})
	}

	/// Retention, the size cap and idle files.
	pub fn maintain(&self) {
		let config = self.config();
		let now = now();
		let rules: HashMap<String, (i64, i64, u64)> = config
			.apps
			.iter()
			.map(|a| {
				let cutoff = now - i64::from(a.retention_hours) * 3_600_000;
				// A control plane that names no teams' caps leaves one group for all.
				let group = match a.team_max_bytes {
					0 => (cutoff, 0, config.max_bytes),
					cap => (cutoff, a.team, cap),
				};
				(service(a.application_id), group)
			})
			.collect();
		self.files.enforce_groups(|svc| {
			rules
				.get(svc)
				.copied()
				.unwrap_or((i64::MAX, 0, config.max_bytes))
		});
		self.files.close_idle();
	}

	/// Stores a batch of Traefik's access log lines and offers them to `forward`. A line of a
	/// router that is not an application's, or of one whose log is off, is dropped.
	pub fn ingest(&self, batch: &str, forward: &LogStore) {
		let config = self.config();
		let apps: HashMap<i64, &RequestLogApp> = config
			.apps
			.iter()
			.filter(|a| a.enabled)
			.map(|a| (a.application_id, a))
			.collect();
		let mut records: HashMap<i64, Vec<LogRecord>> = HashMap::new();
		for line in batch.lines() {
			let Ok(raw) = serde_json::from_str::<Raw>(line) else {
				continue;
			};
			let Some(app) = application_of(&raw.router).and_then(|id| apps.get(&id)) else {
				continue;
			};
			let Some(entry) = entry(&raw, app) else {
				continue;
			};
			let Ok(line) = serde_json::to_string(&entry) else {
				continue;
			};
			records
				.entry(app.application_id)
				.or_default()
				.push(LogRecord {
					ts: entry.ts,
					stream: Stream::Request,
					dep: None,
					level: None,
					line,
					svc: String::new(),
				});
		}
		for (id, records) in records {
			let svc = service(id);
			if let Err(e) = self.files.append(&svc, &records) {
				tracing::warn!(error = %e, "storing request log lines failed");
				continue;
			}
			if apps.get(&id).is_some_and(|a| a.forward) {
				forward.forward(&svc, &records);
			}
		}
	}

	/// The newest matching lines of one application, within its retention, and figures over all
	/// that matched. Reads the newest files first and stops at its time or byte budget.
	#[must_use]
	#[allow(clippy::too_many_lines, reason = "one pass over the files")]
	pub fn search(&self, req: &RequestSearchRequest) -> RequestSearchResult {
		let Some(retention) = self
			.config()
			.apps
			.iter()
			.find(|a| a.application_id == req.application_id)
			.map(|a| a.retention_hours)
		else {
			return RequestSearchResult::default();
		};
		let since = req.since.max(now() - i64::from(retention) * 3_600_000);
		let until = req.until.unwrap_or(i64::MAX);
		let limit = usize::try_from(req.limit)
			.unwrap_or(MAX_LIMIT)
			.clamp(1, MAX_LIMIT);
		let text = req
			.text
			.as_deref()
			.filter(|t| !t.is_empty())
			.map(str::to_lowercase);
		let svc = service(req.application_id);

		let started = Instant::now();
		let mut read = 0u64;
		let mut summary = RequestSummary::default();
		let mut durations: Vec<f64> = Vec::new();
		let mut paths: HashMap<String, u64> = HashMap::new();
		// The top is the oldest kept line: the next to go.
		let mut heap: BinaryHeap<Reverse<(i64, u64, String)>> = BinaryHeap::new();
		let mut partial = false;
		let mut order = 0u64;
		let mut buf = String::new();
		'scan: for segment in self.files.segments(&svc).iter().rev() {
			if segment.first_ts >= until {
				continue;
			}
			if segment.modified < since {
				break;
			}
			let Ok(file) = std::fs::File::open(&segment.path) else {
				continue;
			};
			let mut reader = BufReader::with_capacity(64 * 1024, file.take(segment.size));
			loop {
				buf.clear();
				match reader.read_line(&mut buf) {
					Ok(0) | Err(_) => break,
					Ok(n) => read += n as u64,
				}
				if read > MAX_READ_BYTES
					|| (order.is_multiple_of(1024) && started.elapsed() > MAX_READ)
				{
					partial = true;
					break 'scan;
				}
				order += 1;
				let Ok(record) = serde_json::from_str::<LogRecord>(buf.trim_end()) else {
					continue;
				};
				if record.ts < since || record.ts >= until {
					continue;
				}
				let Ok(mut e) = serde_json::from_str::<RequestEntry>(&record.line) else {
					continue;
				};
				if req.redact_query
					&& let Some(at) = e.path.find('?')
				{
					e.path.truncate(at);
				}
				if !matches(&e, req, text.as_deref()) {
					continue;
				}
				summary.matched += 1;
				summary.errors_5xx += u64::from(e.status >= 500);
				durations.push(e.duration_ms);
				let path = e.path.split('?').next().unwrap_or_default();
				if let Some(n) = paths.get_mut(path) {
					*n += 1;
				} else if paths.len() < MAX_PATHS {
					paths.insert(path.to_owned(), 1);
				}
				let line = if req.redact_query {
					serde_json::to_string(&e).unwrap_or_default()
				} else {
					record.line
				};
				heap.push(Reverse((record.ts, order, line)));
				if heap.len() > limit {
					heap.pop();
				}
			}
		}
		durations.sort_by(f64::total_cmp);
		summary.p50_ms = quantile(&durations, 0.5);
		summary.p95_ms = quantile(&durations, 0.95);
		summary.busiest_path = paths
			.into_iter()
			.max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)));
		let truncated = summary.matched > heap.len() as u64;
		// Ascending `Reverse` is newest first.
		let entries = heap
			.into_sorted_vec()
			.into_iter()
			.rev()
			.filter_map(|Reverse((_, _, line))| serde_json::from_str(&line).ok())
			.collect();
		RequestSearchResult {
			entries,
			summary,
			partial,
			truncated,
		}
	}
}

/// Takes the lines out of the proxy and keeps the store to its limits, for as long as the agent
/// runs.
pub fn spawn(podman: Podman, store: Arc<RequestStore>) -> tokio::task::JoinHandle<()> {
	let logs = crate::logstore::for_dir(
		store
			.files
			.dir()
			.parent()
			.unwrap_or_else(|| store.files.dir()),
	);
	tokio::spawn(async move {
		let mut drainer = Drainer::new(crate::ingress::TRAEFIK_CONTAINER_NAME);
		let mut maintained: Option<Instant> = None;
		loop {
			tokio::time::sleep(DRAIN).await;
			drainer.tick(&podman, &store, &logs).await;
			if maintained.is_none_or(|t| t.elapsed() >= MAINTAIN) {
				maintained = Some(Instant::now());
				let store = Arc::clone(&store);
				let _ = tokio::task::spawn_blocking(move || store.maintain()).await;
			}
		}
	})
}

#[cfg(test)]
mod tests;
