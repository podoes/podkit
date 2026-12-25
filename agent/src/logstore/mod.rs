//! Log retention and search on the server's own disk.
//!
//! The agent follows the logs of every podkit container (Podman's logs API with timestamps)
//! into rotating per-resource files under `<data dir>/logs/` (see [`files`]), keeps them for
//! the owning team's chosen days and bytes, answers searches over them ([`search`]) and, when
//! that team asked, forwards every line to its Loki or OTLP collector ([`export`]). One host
//! serves several teams: who owns which service is part of the settings ([`LogConfig::teams`]),
//! and a line of a service nobody claims is stored and forwarded nowhere.
//!
//! It is built to stay small: one task per running container, each holding a line buffer
//! and a Podman stream; one open file per active resource, closed when idle; searches that
//! read a file at a time and keep only `limit` lines; an export queue of a fixed length that
//! drops lines when full. Nothing runs for a server with no containers.

pub mod collector;
pub mod detect;
pub mod export;
pub mod files;
pub mod search;

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

use proto::{LogConfig, LogRecord, LogSearchRequest, LogSearchResult, LogStatus, LogTeam};

use self::export::{Counters, Exporter, Outgoing};
use self::files::Files;

/// What a server keeps until a team says otherwise.
pub const DEFAULT_RETENTION_DAYS: u32 = 7;
/// ... and this many bytes.
pub const DEFAULT_MAX_BYTES: u64 = 1 << 30;
/// The smallest cap the agent accepts: a segment is 4 MiB, and less would delete the lines
/// being written.
pub const MIN_MAX_BYTES: u64 = 16 << 20;
/// The longest retention a team may ask for.
pub const MAX_RETENTION_DAYS: u32 = 3650;

const CONFIG_FILE: &str = "config.json";
const CURSORS_FILE: &str = "cursors.json";

/// A [`LogConfig`] refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct BadConfig(pub String);

/// The log files of one agent and what goes with them.
pub struct LogStore {
	files: Files,
	config: RwLock<LogConfig>,
	/// Who owns what and where it goes. One lock: a line is never routed by the owners of one
	/// configuration to the backends of another.
	routing: Mutex<Routing>,
	/// Last line time stored per container name, so a follower that starts again does not
	/// store a line twice.
	cursors: Mutex<HashMap<String, i64>>,
	cursors_dirty: Mutex<bool>,
	following: AtomicU64,
}

#[derive(Default)]
struct Routing {
	/// The team of each service in the settings.
	owners: HashMap<String, i64>,
	/// The running forwarder of each team that has one: its own queue and task, so a slow
	/// backend delays no other team's lines.
	exporters: HashMap<i64, Exporter>,
	/// Lines dropped by team; kept when a forwarder is replaced.
	counters: BTreeMap<i64, Arc<Counters>>,
}

impl Routing {
	/// Moves from the settings `old` to `new`. A forwarder whose backend did not change stays,
	/// with its queue.
	fn apply(&mut self, old: &[LogTeam], new: &[LogTeam]) {
		self.owners = new
			.iter()
			.flat_map(|t| t.services.iter().map(|s| (s.clone(), t.id)))
			.collect();
		let export = |teams: &[LogTeam], id: i64| {
			teams
				.iter()
				.find(|t| t.id == id)
				.and_then(|t| t.export.clone())
		};
		self.exporters
			.retain(|id, _| export(new, *id) == export(old, *id));
		// Needs a Tokio runtime to forward.
		if tokio::runtime::Handle::try_current().is_err() {
			return;
		}
		for team in new {
			let Some(export) = &team.export else { continue };
			if !self.exporters.contains_key(&team.id) {
				let counters = Arc::clone(self.counters.entry(team.id).or_default());
				self.exporters
					.insert(team.id, Exporter::start(export.clone(), counters));
			}
		}
	}

	fn offer(&self, svc: &str, records: &[LogRecord]) {
		let Some(exporter) = self
			.owners
			.get(owned_as(svc))
			.and_then(|team| self.exporters.get(team))
		else {
			return;
		};
		for record in records {
			exporter.offer(Outgoing {
				svc: svc.to_owned(),
				record: record.clone(),
			});
		}
	}
}

/// The name a service is owned under: its own, or `stack-3` for `stack-3-web`.
fn owned_as(svc: &str) -> &str {
	match svc.strip_prefix("stack-").and_then(|rest| rest.find('-')) {
		Some(end) => &svc[.."stack-".len() + end],
		None => svc,
	}
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<LogStore>>> {
	static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<LogStore>>>> = OnceLock::new();
	REGISTRY.get_or_init(Mutex::default)
}

/// The store of an agent data directory: the same one for the collector and the routes.
#[must_use]
pub fn for_dir(data_dir: &Path) -> Arc<LogStore> {
	let mut all = registry().lock().unwrap_or_else(PoisonError::into_inner);
	Arc::clone(
		all.entry(data_dir.to_path_buf())
			.or_insert_with(|| Arc::new(LogStore::open(&data_dir.join("logs")))),
	)
}

fn default_config() -> LogConfig {
	LogConfig {
		retention_days: DEFAULT_RETENTION_DAYS,
		max_bytes: DEFAULT_MAX_BYTES,
		export: None,
		teams: Vec::new(),
	}
}

/// The ranges [`LogStore::set_config`] accepts, for one team's settings or the unclaimed rest.
fn check(retention_days: u32, max_bytes: u64) -> Result<(), BadConfig> {
	if !(1..=MAX_RETENTION_DAYS).contains(&retention_days) {
		return Err(BadConfig(format!(
			"retention must be between 1 and {MAX_RETENTION_DAYS} days"
		)));
	}
	if max_bytes < MIN_MAX_BYTES {
		return Err(BadConfig("the size cap must be at least 16 MiB".to_owned()));
	}
	Ok(())
}

/// Writes `bytes` to `path` readable by the agent's user only (the config holds a secret).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
	let tmp = path.with_extension("tmp");
	let mut file = std::fs::OpenOptions::new()
		.write(true)
		.create(true)
		.truncate(true)
		.mode(0o600)
		.open(&tmp)?;
	file.write_all(bytes)?;
	file.sync_all()?;
	std::fs::rename(tmp, path)
}

impl LogStore {
	#[must_use]
	/// Opens (or creates) the log directory and reads its saved settings.
	pub fn open(dir: &Path) -> Self {
		Self::with_files(Files::new(dir.to_path_buf()))
	}

	#[must_use]
	/// [`Self::open`] over a chosen [`Files`].
	pub fn with_files(files: Files) -> Self {
		let dir = files.dir().to_path_buf();
		let _ = std::fs::create_dir_all(&dir);
		let config = std::fs::read(dir.join(CONFIG_FILE))
			.ok()
			.and_then(|b| serde_json::from_slice::<LogConfig>(&b).ok())
			.unwrap_or_else(default_config);
		let cursors = std::fs::read(dir.join(CURSORS_FILE))
			.ok()
			.and_then(|b| serde_json::from_slice::<HashMap<String, i64>>(&b).ok())
			.unwrap_or_default();
		let mut routing = Routing::default();
		routing.apply(&[], &config.teams);
		Self {
			files,
			config: RwLock::new(config),
			routing: Mutex::new(routing),
			cursors: Mutex::new(cursors),
			cursors_dirty: Mutex::new(false),
			following: AtomicU64::new(0),
		}
	}

	#[must_use]
	/// The log files.
	pub fn files(&self) -> &Files {
		&self.files
	}

	fn dir(&self) -> &Path {
		self.files.dir()
	}

	#[must_use]
	/// The current retention and forwarding settings.
	pub fn config(&self) -> LogConfig {
		self.config
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()
	}

	fn routing(&self) -> MutexGuard<'_, Routing> {
		self.routing.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Replaces the retention and forwarding settings, keeps them across restarts and applies
	/// the retention at once.
	///
	/// # Errors
	/// The numbers are out of range, or the settings cannot be written.
	pub fn set_config(&self, config: LogConfig) -> Result<(), BadConfig> {
		check(config.retention_days, config.max_bytes)?;
		for team in &config.teams {
			check(team.retention_days, team.max_bytes)?;
			if let Some(export) = &team.export
				&& !(export.url.starts_with("http://") || export.url.starts_with("https://"))
			{
				return Err(BadConfig(
					"the export address must start with http:// or https://".to_owned(),
				));
			}
		}
		// A control plane from before per-team settings: whose line is whose is unknown here,
		// so nothing is forwarded rather than one team's lines to another's backend.
		if config.export.is_some() && config.teams.is_empty() {
			tracing::warn!(
				"the control plane is older than this agent: logs are not forwarded until it is updated"
			);
		}
		let json = serde_json::to_vec(&config).map_err(|e| BadConfig(e.to_string()))?;
		{
			let mut routing = self.routing();
			write_private(&self.dir().join(CONFIG_FILE), &json)
				.map_err(|e| BadConfig(format!("could not save the log settings: {e}")))?;
			let mut current = self.config.write().unwrap_or_else(PoisonError::into_inner);
			routing.apply(&current.teams, &config.teams);
			*current = config;
		}
		self.maintain();
		Ok(())
	}

	/// Stores lines of one resource and offers them to the export.
	///
	/// # Errors
	/// The disk refuses the write.
	pub fn append(&self, svc: &str, records: &[LogRecord]) -> std::io::Result<()> {
		self.files.append(svc, records)?;
		self.forward(svc, records);
		Ok(())
	}

	/// Offers lines, stored here or elsewhere, to the forwarding of the team that owns `svc`.
	pub(crate) fn forward(&self, svc: &str, records: &[LogRecord]) {
		self.routing().offer(svc, records);
	}

	/// Runs a search on a blocking thread: it reads files.
	///
	/// # Errors
	/// The query is not valid (a bad regular expression).
	pub async fn search(
		self: &Arc<Self>,
		request: LogSearchRequest,
	) -> Result<LogSearchResult, search::BadQuery> {
		let store = Arc::clone(self);
		tokio::task::spawn_blocking(move || search::run(&store.files, &request))
			.await
			.unwrap_or_else(|_| Err(search::BadQuery("the search stopped unexpectedly".into())))
	}

	#[must_use]
	/// What the logs take and how forwarding is doing.
	pub fn status(&self) -> LogStatus {
		let (bytes, files, oldest) = self.files.usage();
		let dropped_by_team: BTreeMap<i64, u64> = self
			.routing()
			.counters
			.iter()
			.map(|(team, c)| (*team, c.dropped.load(Ordering::Relaxed)))
			.collect();
		LogStatus {
			bytes,
			files,
			following: self.following.load(Ordering::Relaxed),
			export_dropped: dropped_by_team.values().sum(),
			oldest,
			dropped_by_team,
		}
	}

	pub(crate) fn set_following(&self, n: usize) {
		self.following.store(n as u64, Ordering::Relaxed);
	}

	/// Retention, idle writers and the cursor file; once a minute.
	pub fn maintain(&self) {
		let config = self.config();
		let teams: HashMap<&str, &LogTeam> = config
			.teams
			.iter()
			.flat_map(|t| t.services.iter().map(move |s| (s.as_str(), t)))
			.collect();
		let now = files::now();
		let removed = self.files.enforce_groups(|svc| {
			// Team ids are positive: 0 is the group of everything unclaimed.
			let (group, days, max_bytes) = teams
				.get(owned_as(svc))
				.map_or((0, config.retention_days, config.max_bytes), |t| {
					(t.id, t.retention_days, t.max_bytes)
				});
			(now - i64::from(days) * 86_400_000, group, max_bytes)
		});
		if removed.files > 0 {
			tracing::info!(
				files = removed.files,
				bytes = removed.bytes,
				"old log files removed"
			);
		}
		self.files.close_idle();
		self.flush_cursors();
	}

	#[must_use]
	/// The last line time stored for a container, if any.
	pub fn cursor(&self, container: &str) -> Option<i64> {
		self.cursors
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(container)
			.copied()
	}

	/// Remembers that `container` was stored up to `ts`; never moves back.
	pub fn set_cursor(&self, container: &str, ts: i64) {
		let mut cursors = self.cursors.lock().unwrap_or_else(PoisonError::into_inner);
		let slot = cursors.entry(container.to_owned()).or_insert(i64::MIN);
		if ts > *slot {
			*slot = ts;
			*self
				.cursors_dirty
				.lock()
				.unwrap_or_else(PoisonError::into_inner) = true;
		}
	}

	/// Forgets the cursors of containers that no longer exist.
	pub fn keep_cursors(&self, existing: &[String]) {
		let mut cursors = self.cursors.lock().unwrap_or_else(PoisonError::into_inner);
		let before = cursors.len();
		cursors.retain(|name, _| existing.contains(name));
		if cursors.len() != before {
			*self
				.cursors_dirty
				.lock()
				.unwrap_or_else(PoisonError::into_inner) = true;
		}
	}

	fn flush_cursors(&self) {
		let dirty = std::mem::take(
			&mut *self
				.cursors_dirty
				.lock()
				.unwrap_or_else(PoisonError::into_inner),
		);
		if !dirty {
			return;
		}
		let json = {
			let cursors = self.cursors.lock().unwrap_or_else(PoisonError::into_inner);
			serde_json::to_vec(&*cursors).unwrap_or_default()
		};
		if let Err(e) = write_private(&self.dir().join(CURSORS_FILE), &json) {
			tracing::warn!(error = %e, "saving the log cursors failed");
		}
	}
}

#[cfg(test)]
mod tests {
	use proto::Stream;

	use super::*;

	fn record(ts: i64, line: &str) -> LogRecord {
		LogRecord {
			ts,
			stream: Stream::Stdout,
			dep: None,
			level: None,
			line: line.to_owned(),
			svc: String::new(),
		}
	}

	fn config(days: u32, max: u64) -> LogConfig {
		LogConfig {
			retention_days: days,
			max_bytes: max,
			export: None,
			teams: Vec::new(),
		}
	}

	#[test]
	fn logstore_defaults_are_seven_days_and_one_gigabyte() {
		let dir = tempfile::tempdir().unwrap();
		let store = LogStore::open(&dir.path().join("logs"));
		assert_eq!(store.config(), config(7, 1 << 30));
	}

	#[test]
	fn logstore_settings_survive_a_restart_and_are_private() {
		use std::os::unix::fs::PermissionsExt;

		let dir = tempfile::tempdir().unwrap();
		let logs = dir.path().join("logs");
		let store = LogStore::open(&logs);
		store.set_config(config(3, 64 << 20)).unwrap();
		drop(store);
		assert_eq!(LogStore::open(&logs).config(), config(3, 64 << 20));
		let mode = std::fs::metadata(logs.join("config.json"))
			.unwrap()
			.permissions()
			.mode();
		assert_eq!(mode & 0o077, 0, "{mode:o}");
	}

	#[test]
	fn logstore_nonsense_settings_are_refused() {
		let dir = tempfile::tempdir().unwrap();
		let store = LogStore::open(&dir.path().join("logs"));
		assert!(store.set_config(config(0, 1 << 30)).is_err());
		assert!(store.set_config(config(10_000, 1 << 30)).is_err());
		assert!(store.set_config(config(7, 1024)).is_err());
		let mut bad = config(7, 1 << 30);
		bad.teams = vec![LogTeam {
			id: 1,
			retention_days: 7,
			max_bytes: 1 << 30,
			export: Some(export("ftp://x")),
			services: Vec::new(),
		}];
		assert!(store.set_config(bad).is_err());
		assert_eq!(
			store.config(),
			config(7, 1 << 30),
			"a refusal changes nothing"
		);
	}

	fn export(url: &str) -> proto::LogExport {
		proto::LogExport {
			kind: proto::LogExportKind::Loki,
			url: url.into(),
			authorization: None,
			tenant: None,
			labels: Vec::new(),
			allow_private: false,
		}
	}

	fn team(id: i64, url: Option<&str>, services: &[&str]) -> LogTeam {
		LogTeam {
			id,
			retention_days: 7,
			max_bytes: MIN_MAX_BYTES,
			export: url.map(export),
			services: services.iter().map(|s| (*s).to_owned()).collect(),
		}
	}

	/// Which teams' queues one line too many of `svc` overflows: on a current-thread runtime no
	/// exporter runs while the test holds the thread, so the drop is counted against its team.
	fn overflowed(store: &LogStore, svc: &str) -> BTreeMap<i64, u64> {
		let before = store.status().dropped_by_team;
		let lines: Vec<LogRecord> = (0..=export::QUEUE)
			.map(|i| record(files::now() + i64::try_from(i).unwrap(), "x"))
			.collect();
		store.append(svc, &lines).unwrap();
		store
			.status()
			.dropped_by_team
			.into_iter()
			.map(|(id, n)| (id, n - before[&id]))
			.filter(|(_, n)| *n > 0)
			.collect()
	}

	#[tokio::test]
	async fn logstore_a_line_goes_only_to_the_team_that_owns_its_service() {
		let dir = tempfile::tempdir().unwrap();
		let logs = dir.path().join("logs");
		let store = LogStore::open(&logs);
		let mut shared = config(7, MIN_MAX_BYTES);
		// The host-wide target is for agents without per-team settings; it must not count here.
		shared.export = Some(export("http://127.0.0.1:1/everything"));
		shared.teams = vec![
			team(1, Some("http://127.0.0.1:1/a"), &["app-1", "stack-4"]),
			team(2, Some("http://127.0.0.1:1/b"), &["app-2"]),
			team(3, None, &["app-3"]),
		];
		store.set_config(shared).unwrap();
		for (svc, owner) in [("app-1", 1), ("stack-4-web", 1), ("app-2", 2)] {
			let lost = overflowed(&store, svc);
			assert_eq!(lost.keys().copied().collect::<Vec<_>>(), [owner], "{svc}");
		}
		// A team without forwarding, a service not yet told of, and a near miss of a stack.
		for svc in ["app-3", "app-9", "stack-40-web", "app-10"] {
			assert_eq!(overflowed(&store, svc), BTreeMap::new(), "{svc}");
		}
		assert_eq!(
			store.status().export_dropped,
			store.status().dropped_by_team.values().sum::<u64>()
		);
		// Saved with each team's settings, so a restarted agent keeps them apart.
		drop(store);
		let again = LogStore::open(&logs);
		assert_eq!(again.config().teams.len(), 3);
	}

	#[tokio::test]
	async fn logstore_settings_of_an_older_control_plane_forward_nothing() {
		let dir = tempfile::tempdir().unwrap();
		let store = LogStore::open(&dir.path().join("logs"));
		// What a control plane without per-team settings sends: one target for the host.
		let old: LogConfig = serde_json::from_value(serde_json::json!({
			"retention_days": 7, "max_bytes": MIN_MAX_BYTES,
			"export": { "kind": "loki", "url": "http://127.0.0.1:1", "labels": [["team", "a"]] },
		}))
		.unwrap();
		store.set_config(old).unwrap();
		let lines: Vec<LogRecord> = (0..=export::QUEUE)
			.map(|_| record(files::now(), "x"))
			.collect();
		store.append("app-1", &lines).unwrap();
		assert_eq!(store.status().export_dropped, 0, "nothing was queued");
		assert!(store.routing().exporters.is_empty());
	}

	#[test]
	fn logstore_a_noisy_team_evicts_only_its_own_lines() {
		let dir = tempfile::tempdir().unwrap();
		let store = LogStore::open(&dir.path().join("logs"));
		let mut shared = config(7, 1 << 30);
		shared.teams = vec![team(1, None, &["app-1"]), team(2, None, &["app-2"])];
		let now = files::now();
		store
			.append("app-2", &[record(now - 60_000, "quiet")])
			.unwrap();
		let line = "x".repeat(4096);
		for i in 0..6000 {
			store.append("app-1", &[record(now + i, &line)]).unwrap();
		}
		assert!(store.files().usage().0 > MIN_MAX_BYTES);
		store.set_config(shared).unwrap();
		let size = |svc: &str| -> u64 { store.files().segments(svc).iter().map(|s| s.size).sum() };
		assert!(size("app-1") <= MIN_MAX_BYTES, "{}", size("app-1"));
		assert_eq!(store.files().segments("app-2").len(), 1, "older, and kept");
	}

	#[test]
	fn logstore_cursors_only_move_forward_and_are_saved_by_the_sweep() {
		let dir = tempfile::tempdir().unwrap();
		let logs = dir.path().join("logs");
		let store = LogStore::open(&logs);
		store.set_cursor("podkit-app-1-2", 500);
		store.set_cursor("podkit-app-1-2", 300);
		assert_eq!(store.cursor("podkit-app-1-2"), Some(500));
		store.maintain();
		drop(store);
		assert_eq!(LogStore::open(&logs).cursor("podkit-app-1-2"), Some(500));
	}

	#[test]
	fn logstore_the_sweep_applies_the_retention_of_the_settings() {
		let dir = tempfile::tempdir().unwrap();
		let store = LogStore::open(&dir.path().join("logs"));
		store.append("app-1", &[record(1, "x")]).unwrap();
		let (bytes, files, _) = store.files().usage();
		assert!(bytes > 0 && files == 1);
		// 16 MiB is the smallest cap, so nothing is deleted for size here.
		store.set_config(config(7, MIN_MAX_BYTES)).unwrap();
		assert_eq!(store.status().files, 1);
		assert_eq!(store.status().export_dropped, 0);
	}

	/// Resident set size of this process in KB (`VmRSS`).
	fn rss_kb() -> u64 {
		std::fs::read_to_string("/proc/self/status")
			.unwrap()
			.lines()
			.find_map(|l| l.strip_prefix("VmRSS:"))
			.and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
			.unwrap()
	}

	/// The A1 budget (`scripts/footprint.budget`): the agent stays under 25 MB idle. A burst of
	/// 10k lines, stored and then searched, must cost a small part of that: writes are
	/// per-batch and a search keeps `limit` lines, so nothing grows with the burst.
	#[tokio::test]
	async fn logstore_a_ten_thousand_line_burst_stays_inside_the_memory_budget() {
		let dir = tempfile::tempdir().unwrap();
		let store = Arc::new(LogStore::open(&dir.path().join("logs")));
		let text = "x".repeat(160);
		// Warm up the allocator and the files so the figure is the burst's own.
		store.append("app-1", &[record(1, &text)]).unwrap();
		let before = rss_kb();
		for batch in 0..100_usize {
			let records: Vec<LogRecord> = (0..100_i64)
				.map(|i| {
					record(
						1_000 + i64::try_from(batch * 100).unwrap() + i,
						&format!("{text} {batch}/{i}"),
					)
				})
				.collect();
			store
				.append(["app-1", "app-2", "app-3"][batch % 3], &records)
				.unwrap();
		}
		let result = store
			.search(LogSearchRequest {
				services: Vec::new(),
				since: None,
				until: None,
				text: Some("x{150}".into()),
				regex: true,
				levels: Vec::new(),
				deployment: None,
				limit: 500,
				newest: true,
			})
			.await
			.unwrap();
		assert_eq!(result.records.len(), 500);
		assert!(result.truncated);
		let grown = rss_kb().saturating_sub(before);
		assert!(
			grown < 10 * 1024,
			"the burst grew the process by {grown} KB"
		);
	}

	#[tokio::test]
	async fn logstore_search_runs_through_the_store() {
		let dir = tempfile::tempdir().unwrap();
		let store = Arc::new(LogStore::open(&dir.path().join("logs")));
		store
			.append("app-1", &[record(10, "alpha"), record(20, "beta")])
			.unwrap();
		let result = store
			.search(LogSearchRequest {
				services: vec!["app-1".into()],
				since: None,
				until: None,
				text: Some("BET".into()),
				regex: false,
				levels: Vec::new(),
				deployment: None,
				limit: 10,
				newest: true,
			})
			.await
			.unwrap();
		assert_eq!(result.records.len(), 1);
		assert_eq!(result.records[0].line, "beta");
	}
}
