use super::*;

fn app(id: i64) -> RequestLogApp {
	RequestLogApp {
		application_id: id,
		enabled: true,
		retention_hours: 24,
		keep_query: false,
		client_ip: ClientIpMode::Masked,
		forward: false,
		team: 0,
		team_max_bytes: 0,
	}
}

fn stores(apps: Vec<RequestLogApp>) -> (tempfile::TempDir, RequestStore, LogStore) {
	let dir = tempfile::tempdir().unwrap();
	let store = RequestStore::open(&dir.path().join("requests"));
	store
		.set_config(RequestLogConfig {
			max_bytes: MIN_MAX_BYTES,
			apps,
		})
		.unwrap();
	let logs = LogStore::open(&dir.path().join("logs"));
	(dir, store, logs)
}

/// An RFC 3339 time `ago` milliseconds in the past.
fn stamp(ago: i64) -> String {
	let ms = now() - ago;
	let (secs, millis) = (ms.div_euclid(1000), ms.rem_euclid(1000));
	let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
	let z = days + 719_468;
	let era = z.div_euclid(146_097);
	let doe = z.rem_euclid(146_097);
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let day = doy - (153 * mp + 2) / 5 + 1;
	let month = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = yoe + era * 400 + i64::from(month <= 2);
	format!(
		"{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
		rest / 3600,
		rest / 60 % 60,
		rest % 60
	)
}

fn line(router: &str, status: u16, ms: u64, path: &str, client: &str) -> String {
	serde_json::json!({
		"StartUTC": stamp(0), "RouterName": router, "RequestMethod": "GET",
		"RequestHost": "bob:hunter2@shop.test", "RequestPath": path, "DownstreamStatus": status,
		"Duration": ms * 1_000_000, "DownstreamContentSize": 12, "ClientHost": client,
	})
	.to_string()
}

fn search(store: &RequestStore, id: i64) -> RequestSearchResult {
	store.search(&RequestSearchRequest {
		application_id: id,
		limit: 100,
		..RequestSearchRequest::default()
	})
}

/// Everything under `dir`, as one string.
fn on_disk(dir: &Path) -> String {
	let mut all = String::new();
	for e in std::fs::read_dir(dir).unwrap().flatten() {
		if e.file_type().unwrap().is_dir() {
			all += &on_disk(&e.path());
		} else {
			all += &std::fs::read_to_string(e.path()).unwrap();
		}
	}
	all
}

#[test]
fn a_line_is_filed_under_its_own_application_and_only_when_that_one_logs() {
	let mut off = app(3);
	off.enabled = false;
	let (dir, store, logs) = stores(vec![app(1), app(12), off]);
	let batch = [
		line("app-1@docker", 200, 1, "/one", "10.0.0.1"),
		line("app-12-secure@docker", 200, 1, "/twelve", "10.0.0.1"),
		line("web-app-1-edge@docker", 200, 1, "/edge", "10.0.0.1"),
		line("app-3@docker", 200, 1, "/off", "10.0.0.1"),
		line("app-4@docker", 200, 1, "/never", "10.0.0.1"),
		line("app-1x@docker", 200, 1, "/lookalike", "10.0.0.1"),
		line("app-1@file", 200, 1, "/another-server", "10.0.0.1"),
		"not json, cut off".to_owned(),
	]
	.join("\n");
	store.ingest(&batch, &logs);

	let paths = |id| {
		search(&store, id)
			.entries
			.into_iter()
			.map(|e| e.path)
			.collect::<Vec<_>>()
	};
	assert_eq!(paths(1), ["/one", "/edge"]);
	assert_eq!(paths(12), ["/twelve"]);
	let disk = on_disk(&dir.path().join("requests"));
	for absent in ["/off", "/never", "/lookalike", "/another-server"] {
		assert!(!disk.contains(absent), "{absent} reached the disk");
	}
}

#[test]
fn nothing_unkept_reaches_the_disk() {
	let mut full = app(2);
	full.client_ip = ClientIpMode::Full;
	full.keep_query = true;
	let mut none = app(3);
	none.client_ip = ClientIpMode::None;
	let (dir, store, logs) = stores(vec![app(1), full, none]);
	let batch = [
		line(
			"app-1@docker",
			200,
			1,
			"/a?token=SECRET#frag",
			"203.0.113.77",
		),
		line(
			"app-1@docker",
			200,
			1,
			"/b",
			"6.6.6.6, 2001:db8:abcd:12:3::9",
		),
		line("app-1@docker", 200, 1, "/c", "::ffff:198.51.100.200"),
		line("app-2@docker", 200, 1, "/d?page=2", "203.0.113.77"),
		line("app-3@docker", 200, 1, "/e", "203.0.113.77"),
	]
	.join("\n");
	store.ingest(&batch, &logs);

	let seen = |id| {
		search(&store, id)
			.entries
			.into_iter()
			.map(|e| (e.host, e.path, e.client))
			.collect::<Vec<_>>()
	};
	let row =
		|path: &str, client: &str| ("shop.test".to_owned(), path.to_owned(), client.to_owned());
	assert_eq!(
		seen(1),
		[
			row("/a", "203.0.113.0"),
			row("/b", "2001:db8:abcd::"),
			row("/c", "198.51.100.0"),
		]
	);
	assert_eq!(seen(2), [row("/d?page=2", "203.0.113.77")]);
	assert_eq!(seen(3), [row("/e", "")]);
	let disk = on_disk(&dir.path().join("requests").join("app-1"));
	for secret in [
		"SECRET",
		"203.0.113.77",
		"6.6.6.6",
		"hunter2",
		"198.51.100.200",
	] {
		assert!(!disk.contains(secret), "{secret} reached the disk");
	}
}

#[test]
fn hostile_paths_cannot_drive_a_terminal_or_forge_a_line() {
	let (dir, store, logs) = stores(vec![app(1)]);
	store.ingest(
		&line(
			"app-1@docker",
			200,
			1,
			"/\u{1b}[2J\n{\"status\":1}\u{202e}<b>",
			"10.0.0.1",
		),
		&logs,
	);
	assert_eq!(
		search(&store, 1).entries[0].path,
		"/%1B[2J%0A{\"status\":1}%E2%80%AE<b>"
	);
	let disk = on_disk(&dir.path().join("requests").join("app-1"));
	assert_eq!(disk.lines().count(), 1, "{disk}");
	assert!(!disk.contains('\u{1b}'));
}

#[test]
fn filters_hold_together_and_the_figures_count_every_match() {
	let (_dir, store, logs) = stores(vec![app(1)]);
	let batch = [
		line("app-1@docker", 200, 10, "/v1/me", "10.0.0.1"),
		line("app-1@docker", 502, 900, "/v1/me", "10.0.0.1"),
		line("app-1@docker", 503, 20, "/v1/pay", "10.0.0.1"),
		line("app-1@docker", 404, 5000, "/other", "10.0.0.1"),
	]
	.join("\n");
	store.ingest(&batch, &logs);
	let ask = |change: fn(&mut RequestSearchRequest)| {
		let mut req = RequestSearchRequest {
			application_id: 1,
			limit: 100,
			..RequestSearchRequest::default()
		};
		change(&mut req);
		let found = store.search(&req);
		(
			found.entries.iter().map(|e| e.status).collect::<Vec<_>>(),
			found.summary,
			found.truncated,
		)
	};

	assert_eq!(ask(|r| r.status_class = Some(5)).0, [502, 503]);
	assert_eq!(ask(|r| r.min_duration_ms = Some(500.0)).0, [502, 404]);
	assert_eq!(
		ask(|r| {
			r.status_class = Some(5);
			r.path_prefix = Some("/v1/m".to_owned());
		})
		.0,
		[502]
	);
	assert_eq!(ask(|r| r.text = Some("PAY".to_owned())).0, [503]);
	assert_eq!(ask(|r| r.method = Some("post".to_owned())).0, [0u16; 0]);

	let (statuses, summary, truncated) = ask(|r| r.limit = 1);
	assert_eq!(statuses, [404], "the newest one");
	assert!(truncated);
	assert_eq!(summary.matched, 4);
	assert_eq!(summary.errors_5xx, 2);
	assert_eq!(summary.p50_ms, Some(20.0));
	assert_eq!(summary.p95_ms, Some(5000.0));
	assert_eq!(summary.busiest_path, Some(("/v1/me".to_owned(), 2)));
}

fn record(ts: i64, path: &str) -> LogRecord {
	let entry = RequestEntry {
		ts,
		path: path.to_owned(),
		status: 200,
		..RequestEntry::default()
	};
	LogRecord {
		ts,
		stream: Stream::Request,
		dep: None,
		level: None,
		line: serde_json::to_string(&entry).unwrap(),
		svc: String::new(),
	}
}

#[test]
fn retention_hides_old_lines_and_the_size_cap_deletes_the_oldest_files() {
	let mut short = app(1);
	short.retention_hours = 1;
	let (_dir, store, _logs) = stores(vec![short, app(2)]);
	let hour = 3_600_000;
	store
		.files
		.append("app-1", &[record(now() - 2 * hour, "/expired")])
		.unwrap();
	// A newer line goes to its own file: a file spans an hour at most.
	store
		.files
		.append("app-1", &[record(now(), "/fresh")])
		.unwrap();
	assert_eq!(store.files.segments("app-1").len(), 2);
	assert_eq!(
		search(&store, 1)
			.entries
			.iter()
			.map(|e| e.path.as_str())
			.collect::<Vec<_>>(),
		["/fresh"]
	);
	// Retention deletes by a file's last write.
	let old = std::time::SystemTime::now() - Duration::from_hours(2);
	std::fs::File::options()
		.append(true)
		.open(&store.files.segments("app-1")[0].path)
		.unwrap()
		.set_modified(old)
		.unwrap();
	store.maintain();
	assert_eq!(store.files.segments("app-1").len(), 1);

	// 20 MiB of lines under a 16 MiB cap: the oldest files go, whoever's they are.
	let filler = "x".repeat(4000);
	let start = now() - 3 * hour;
	for i in 0..5000 {
		let id = if i < 2500 { "app-2" } else { "app-1" };
		store
			.files
			.append(id, &[record(start + i, &filler)])
			.unwrap();
	}
	store.maintain();
	let size = |id: &str| store.files.segments(id).iter().map(|s| s.size).sum::<u64>();
	assert!(size("app-1") + size("app-2") <= MIN_MAX_BYTES);
	assert!(
		size("app-1") > size("app-2"),
		"the older application's lines went first"
	);
}

#[test]
fn switching_off_keeps_the_lines_and_removing_the_application_deletes_them() {
	let (dir, store, logs) = stores(vec![app(1), app(2)]);
	let batch = [
		line("app-1@docker", 200, 1, "/kept", "10.0.0.1"),
		line("app-2@docker", 200, 1, "/gone", "10.0.0.1"),
	]
	.join("\n");
	store.ingest(&batch, &logs);
	let mut off = app(1);
	off.enabled = false;
	let config = RequestLogConfig {
		max_bytes: MIN_MAX_BYTES,
		apps: vec![off],
	};
	let status = store.set_config(config).unwrap();
	assert_eq!(status.bytes.len(), 1);
	assert_eq!(status.bytes[0].0, 1);
	assert!(!dir.path().join("requests/app-2").exists());
	store.ingest(&line("app-1@docker", 200, 1, "/after", "10.0.0.1"), &logs);
	assert_eq!(search(&store, 1).entries.len(), 1);
	assert_eq!(search(&store, 1).entries[0].path, "/kept");

	// The settings outlive a restart, so retention holds while the control plane is away, and
	// only the agent's user can read them and the lines' directory.
	let reopened = RequestStore::open(&dir.path().join("requests"));
	assert_eq!(search(&reopened, 1).entries.len(), 1);
	let mode = std::fs::metadata(dir.path().join("requests/config.json"))
		.unwrap()
		.permissions()
		.mode();
	assert_eq!(mode & 0o077, 0);
}

#[test]
fn a_line_cut_by_the_stream_is_not_read_until_it_is_whole() {
	let stream = b"{\"a\":1}\n{\"b\":\".\"}\n\n.\n";
	for size in 1..=stream.len() {
		let mut buffer = Vec::new();
		let mut got = Vec::new();
		let mut ends = 0;
		for chunk in stream.chunks(size) {
			buffer.extend_from_slice(chunk);
			let (lines, done) = whole_lines(&mut buffer);
			assert!(lines.is_empty() || lines.ends_with(b"\n"), "size {size}");
			got.extend(lines);
			ends += u32::from(done);
		}
		assert_eq!(got, b"{\"a\":1}\n{\"b\":\".\"}\n\n", "size {size}");
		assert_eq!((ends, buffer.len()), (1, 0), "size {size}");
	}
}

mod live;
