//! The choke point under every container: crafted specs for each creator, with the per-path
//! checks out of the way, and a scan that fails when a new caller of the agent's launch
//! requests appears. `cargo test -p podkit-core --lib -- quotas::guard_tests`.

use axum::http::{Method, StatusCode};
use proto::{BuildOptions, CronRunRequest, CronTarget, DeploySpec, Replicas};
use serde_json::json;
use sqlx::PgPool;

use super::guard;
use super::tests::{Fx, fx};
use crate::agents::FleetError;
use crate::error::ServerError;
use crate::ids::TeamId;
use crate::tests::{call, db_test};

const MB: i64 = 1024 * 1024;

fn spec(service: &str, memory: Option<i64>, cpu: Option<f64>) -> DeploySpec {
	let mut spec: DeploySpec = serde_json::from_value(json!({
		"service": service, "instance_id": 3,
		"source": {"type": "image", "reference": "alpine:3", "pull": true},
		"env": [], "command": null, "container_port": null, "routing": null,
		"network_aliases": [], "volumes": [], "published_ports": [],
		"memory_bytes": null, "cpu_cores": null, "strategy": "rolling",
		"ingress": {"http_port": 80, "https_port": 443, "acme_email": null}
	}))
	.unwrap();
	spec.memory_bytes = memory;
	spec.cpu_cores = cpu;
	spec
}

async fn admitted(db: &PgPool, team: i64, spec: &DeploySpec) -> Result<(), String> {
	match guard::deploy(db, TeamId(team), spec).await {
		Ok(_) => Ok(()),
		Err(ServerError::QuotaExceeded(m)) => Err(m),
		Err(other) => panic!("{other:?}"),
	}
}

/// bob's limited team (2 cores, 4 GB) with an application at 512 MB and 0.5 core.
async fn limited(f: &Fx) -> (Fx, String) {
	let b = super::defaults_tests::bob(f).await;
	let (s, body) = b.create_app("web", json!({})).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let service = format!("app-{}", body["id"].as_i64().unwrap());
	(b, service)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_refuses_every_bad_limit_of_an_application_container(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	// What the accounting charged: 512 MB and 0.5 core.
	admitted(&b.db, b.team, &spec(&service, Some(512 * MB), Some(0.5)))
		.await
		.unwrap();
	for (what, memory, cpu, want) in [
		("no memory", None, Some(0.5), "needs a memory limit"),
		("no cpu", Some(512 * MB), None, "needs a CPU limit"),
		("zero memory", Some(0), Some(0.5), "more than 0 bytes"),
		("negative memory", Some(-1), Some(0.5), "more than 0 bytes"),
		("zero cpu", Some(512 * MB), Some(0.0), "positive number"),
		(
			"negative cpu",
			Some(512 * MB),
			Some(-1.0),
			"positive number",
		),
		("nan cpu", Some(512 * MB), Some(f64::NAN), "positive number"),
		(
			"infinite cpu",
			Some(512 * MB),
			Some(f64::INFINITY),
			"positive number",
		),
		(
			"more than the team has",
			Some(5000 * MB),
			Some(0.5),
			"team's limit is 4096 MB",
		),
		(
			"more cpu than the team has",
			Some(512 * MB),
			Some(64.0),
			"team's limit is 2000",
		),
		(
			"more than was charged",
			Some(1024 * MB),
			Some(0.5),
			"not what the team's usage counts",
		),
		(
			"more cpu than was charged",
			Some(512 * MB),
			Some(1.0),
			"CPU limit is not what",
		),
	] {
		let refused = admitted(&b.db, b.team, &spec(&service, memory, cpu))
			.await
			.expect_err(what);
		assert!(refused.contains(want), "{what}: {refused}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_bounds_replicas_and_refuses_what_the_team_is_not_charged_for(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	let with = |count, surge| {
		let mut s = spec(&service, Some(512 * MB), Some(0.5));
		s.replicas = Some(Replicas {
			count,
			max_surge: surge,
			max_unavailable: 0,
			sticky: false,
		});
		s
	};
	for (count, surge, want) in [
		(0, 1, "between 1 and 10"),
		(11, 1, "between 1 and 10"),
		(1, 11, "between 1 and 10"),
		(3, 1, "the team is charged for 1"),
	] {
		let refused = admitted(&b.db, b.team, &with(count, surge))
			.await
			.unwrap_err();
		assert!(refused.contains(want), "{count}/{surge}: {refused}");
	}
	admitted(&b.db, b.team, &with(1, 1)).await.unwrap();
	// Five copies of 512 MB would be fine for memory, but not for 2 cores at 0.5 each.
	sqlx::query("INSERT INTO application_replicas (application_id, replicas) VALUES ($1, 5)")
		.bind(service.trim_start_matches("app-").parse::<i64>().unwrap())
		.execute(&b.db)
		.await
		.unwrap();
	let refused = admitted(&b.db, b.team, &with(5, 1)).await.unwrap_err();
	assert!(refused.contains("more than the team's 2000"), "{refused}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_refuses_a_container_the_accounting_does_not_know(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	// Alice's application is not bob's: the accounting of bob's team does not cover it.
	let (_, theirs) = f.create_app("theirs", json!({})).await;
	let theirs = format!("app-{}", theirs["id"].as_i64().unwrap());
	for service in [
		theirs,
		"app-999999".to_owned(),
		"mystery-1".to_owned(),
		"db-4242".to_owned(),
	] {
		let refused = admitted(&b.db, b.team, &spec(&service, Some(512 * MB), Some(0.5)))
			.await
			.unwrap_err();
		assert!(
			refused.contains("not a resource of this team"),
			"{service}: {refused}"
		);
	}
	// A limit set straight in the database, past every validator, is refused when it runs.
	let id: i64 = service.trim_start_matches("app-").parse().unwrap();
	for (memory, cpu) in [(0, 0.5), (-5, 0.5), (512, 0.0), (512, -1.0)] {
		sqlx::query("UPDATE applications SET memory_limit_mb = $2, cpu_limit = $3 WHERE id = $1")
			.bind(id)
			.bind(memory)
			.bind(cpu)
			.execute(&b.db)
			.await
			.unwrap();
		let refused = admitted(
			&b.db,
			b.team,
			&spec(&service, Some(i64::from(memory) * MB), Some(cpu)),
		)
		.await
		.unwrap_err();
		assert!(refused.contains("limit"), "{memory}/{cpu}: {refused}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_covers_databases_stacks_models_and_the_tailscale_node(db: PgPool) {
	let f = fx(db).await;
	let b = super::defaults_tests::bob(&f).await;
	// A database.
	let (s, body) = call(
		&b.app,
		"POST",
		&format!("{}/projects/{}/databases", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": "orders", "engine": "postgres", "server_id": b.server })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	let database = format!("db-{}", body["id"].as_i64().unwrap());
	admitted(&b.db, b.team, &spec(&database, Some(512 * MB), Some(0.5)))
		.await
		.unwrap();
	assert!(
		admitted(&b.db, b.team, &spec(&database, Some(0), Some(0.5)))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&database, Some(512 * MB), None))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&database, Some(9000 * MB), Some(0.5)))
			.await
			.is_err()
	);

	// A stack service.
	let (s, body) = call(
		&b.app,
		"POST",
		&format!("{}/projects/{}/stacks", b.base(), b.project),
		Some(&b.token),
		Some(json!({
			"name": "shop", "env": {}, "server_id": b.server,
			"compose_yaml": "services:\n  web:\n    image: busybox:1\n",
		})),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{body}");
	let stack = format!("stack-{}-web", body["id"].as_i64().unwrap());
	admitted(&b.db, b.team, &spec(&stack, Some(512 * MB), Some(0.5)))
		.await
		.unwrap();
	assert!(
		admitted(&b.db, b.team, &spec(&stack, Some(-1), Some(0.5)))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&stack, None, None))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&stack, Some(4096 * MB), Some(0.5)))
			.await
			.is_err()
	);

	// A model: memory is required and counted, its CPU is not.
	let (_, model) = crate::tests::seed_model(&b.db, b.team, b.project, "m", "stopped", None).await;
	sqlx::query("UPDATE models SET memory_limit_mb = 1024 WHERE id = $1")
		.bind(model)
		.execute(&b.db)
		.await
		.unwrap();
	let model = format!("model-{model}");
	admitted(&b.db, b.team, &spec(&model, Some(1024 * MB), None))
		.await
		.unwrap();
	assert!(
		admitted(&b.db, b.team, &spec(&model, None, None))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&model, Some(1024 * MB), Some(0.0)))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&model, Some(2048 * MB), None))
			.await
			.is_err()
	);

	// The Tailscale node is a helper with a small fixed bound.
	let node = format!("{}app-1", proto::TAILSCALE_SERVICE_PREFIX);
	admitted(&b.db, b.team, &spec(&node, Some(128 * MB), Some(0.25)))
		.await
		.unwrap();
	assert!(
		admitted(&b.db, b.team, &spec(&node, None, None))
			.await
			.is_err()
	);
	assert!(
		admitted(&b.db, b.team, &spec(&node, Some(1024 * MB), Some(0.25)))
			.await
			.is_err()
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_gives_a_team_without_limits_the_sanity_checks_only(db: PgPool) {
	let f = fx(db).await;
	let (_, app) = f.create_app("free", json!({})).await;
	let service = format!("app-{}", app["id"].as_i64().unwrap());
	// No limits at all is the homelab's normal case.
	admitted(&f.db, f.team, &spec(&service, None, None))
		.await
		.unwrap();
	admitted(&f.db, f.team, &spec(&service, Some(64 * MB), Some(1.0)))
		.await
		.unwrap();
	for (memory, cpu) in [
		(Some(0), None),
		(Some(-1), None),
		(None, Some(0.0)),
		(None, Some(f64::NAN)),
	] {
		assert!(
			admitted(&f.db, f.team, &spec(&service, memory, cpu))
				.await
				.is_err()
		);
	}
}

fn container(memory: Option<i64>, cpu: Option<f64>) -> CronRunRequest {
	CronRunRequest {
		run_id: 7,
		target: CronTarget::Container {
			image: "busybox".to_owned(),
			auth: None,
			command: "date".to_owned(),
			env: Vec::new(),
			attach: Vec::new(),
			memory_bytes: memory,
			cpu_cores: cpu,
			volumes: Vec::new(),
			egress: None,
		},
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_covers_scheduled_containers_and_builds(db: PgPool) {
	let f = fx(db).await;
	let b = super::defaults_tests::bob(&f).await;
	let team = TeamId(b.team);
	guard::cron_run(&b.db, team, &container(Some(512 * MB), Some(0.5)))
		.await
		.unwrap();
	for (memory, cpu) in [
		(None, Some(0.5)),
		(Some(512 * MB), None),
		(Some(0), Some(0.5)),
		(Some(-1), Some(0.5)),
		(Some(512 * MB), Some(0.0)),
		(Some(512 * MB), Some(f64::NAN)),
		(Some(9000 * MB), Some(0.5)),
		(Some(512 * MB), Some(64.0)),
	] {
		assert!(
			guard::cron_run(&b.db, team, &container(memory, cpu))
				.await
				.is_err(),
			"{memory:?} {cpu:?}"
		);
	}
	// A command in a container that runs already makes nothing new.
	let exec = CronRunRequest {
		run_id: 8,
		target: CronTarget::Exec {
			container: "c".to_owned(),
			command: "ls".to_owned(),
		},
	};
	guard::cron_run(&b.db, team, &exec).await.unwrap();

	let request = |options: BuildOptions| proto::BuildRequest {
		service: "app-1".to_owned(),
		repo_url: "https://example.com/r.git".to_owned(),
		git_ref: "main".to_owned(),
		commit: None,
		auth: proto::GitAuth::None,
		build: proto::Build::Dockerfile {
			path: "Dockerfile".to_owned(),
		},
		options,
		upload: None,
	};
	let build = |memory, cpu| BuildOptions {
		cpu_cores: cpu,
		memory_bytes: memory,
		..BuildOptions::default()
	};
	guard::build(&b.db, team, &request(build(Some(4096 * MB), Some(2.0))))
		.await
		.unwrap();
	for (memory, cpu) in [
		(None, None),
		(Some(0), Some(1.0)),
		(Some(1024 * MB), Some(-1.0)),
		(Some(8192 * MB), Some(2.0)),
		(Some(4096 * MB), Some(8.0)),
	] {
		assert!(
			guard::build(&b.db, team, &request(build(memory, cpu)))
				.await
				.is_err(),
			"{memory:?} {cpu:?}"
		);
	}
	// Without limits, a build with no caps is the usual case; a zero cap never is.
	guard::build(&f.db, f.team(), &request(build(None, None)))
		.await
		.unwrap();
	assert!(
		guard::build(&f.db, f.team(), &request(build(Some(0), None)))
			.await
			.is_err()
	);
}

#[test]
fn the_client_refuses_launch_requests_that_skip_the_guard() {
	let rt = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	rt.block_on(async {
		let client = crate::agents::AgentClient::local("/nonexistent/agent.sock".into());
		let body = spec("app-1", Some(512 * MB), Some(0.5));
		for path in [
			"/v1/deploy",
			"/v1/cron/run",
			"/v1/build",
			"/v1/deploy/",
			"/v1/deploy?x=1",
			"/v1/cron/run/",
			"/v1/build?a=b#c",
			"/v1/deploy/?",
		] {
			let streamed = client.stream(Method::POST, path, Some(&body)).await;
			assert!(matches!(streamed, Err(FleetError::Internal)), "{path}");
			let sent = client.send_json(Method::POST, path, &body).await;
			assert!(matches!(sent, Err(FleetError::Internal)), "{path}");
			let json: Result<serde_json::Value, _> =
				client.json(Method::POST, path, Some(&body)).await;
			assert!(matches!(json, Err(FleetError::Internal)), "{path}");
		}
	});
}

/// Every source file under `crates/core/src` that is not a test.
fn sources() -> Vec<(String, String)> {
	fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
		for entry in std::fs::read_dir(dir).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				walk(&path, out);
			} else if path.extension().is_some_and(|e| e == "rs") {
				let name = path.to_string_lossy().into_owned();
				let test = name.contains("/tests/")
					|| ["tests.rs", "test.rs", "live.rs"]
						.iter()
						.any(|t| name.ends_with(t));
				if !test {
					out.push((name, std::fs::read_to_string(&path).unwrap()));
				}
			}
		}
	}
	let mut out = Vec::new();
	walk(
		&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
		&mut out,
	);
	out
}

/// Where the agent's launch requests are made, and which guard each one passes. A new caller
/// has to be added here with the check it goes through, or this test fails. (Nothing else can
/// make one: the client's other methods refuse the launch paths, and the launch methods take
/// what only the guard makes.)
const CALLERS: [(&str, &str, &str); 11] = [
	(
		"buckets/run.rs",
		".deploy(admitted)",
		"guard::deploy, with the bucket's row and its fixed reservation",
	),
	(
		"deployments/run.rs",
		".deploy(admitted)",
		"guard::deploy, with the application's row",
	),
	(
		"databases/run.rs",
		".deploy(admitted)",
		"guard::deploy, with the database's row",
	),
	(
		"databases/pooler.rs",
		".deploy(admitted)",
		"guard::deploy, with the pooler's row and its fixed reservation",
	),
	(
		"models/run.rs",
		".deploy(admitted)",
		"guard::deploy, with the model's row (memory only)",
	),
	(
		"stacks/run.rs",
		".deploy(admitted)",
		"guard::deploy, with the stack service's reserved limits",
	),
	(
		"tailscale/run.rs",
		".deploy(admitted)",
		"guard::deploy, as a helper bounded at 256 MB and 0.5 core",
	),
	("cron/run.rs", ".cron_run(admitted)", "guard::cron_run"),
	(
		"previews/run.rs",
		".cron_run(admitted)",
		"guard::cron_run (a command in a running container)",
	),
	(
		"sandboxes/service.rs",
		".create_sandbox(admitted)",
		"guard::sandbox; its limits are counted when the record is made",
	),
	(
		"builds/delivery.rs",
		".build(request)",
		"takes an Admitted<BuildRequest>; deployments/run.rs asks guard::build",
	),
];

#[test]
fn every_caller_of_the_agents_launch_requests_goes_through_the_guard() {
	let all = sources();
	// 1. The request paths themselves appear only in the client, which refuses them without an
	// `Admitted`.
	for path in [
		"\"/v1/deploy\"",
		"\"/v1/cron/run\"",
		"\"/v1/build\"",
		"\"/v1/sandboxes\"",
	] {
		for (file, text) in &all {
			if file.ends_with("quotas/guard.rs") {
				continue;
			}
			assert!(
				!text.contains(path),
				"{file} names {path}: use the guarded client method"
			);
		}
	}
	// 2. The guarded methods are called only from the listed files.
	for method in [
		".deploy(admitted)",
		".cron_run(admitted)",
		".build(request)",
		".create_sandbox(admitted)",
	] {
		for (file, text) in &all {
			if text.contains(method) {
				assert!(
					CALLERS
						.iter()
						.any(|(f, m, _)| file.ends_with(f) && *m == method),
					"{file} calls the agent's {method} but is not in CALLERS: say which check it passes"
				);
			}
		}
	}
	// 3. Each listed caller still calls it, and asks the guard (or takes what it admitted).
	for (file, method, check) in CALLERS {
		let (_, text) = all
			.iter()
			.find(|(f, _)| f.ends_with(file))
			.unwrap_or_else(|| panic!("{file} is gone: update CALLERS"));
		assert!(
			text.contains(method),
			"{file} no longer calls {method}: update CALLERS"
		);
		assert!(
			text.contains("quotas::guard::") || text.contains("Admitted<"),
			"{file} must ask the guard first ({check})"
		);
	}
}

/// The agent client's crate starts containers without a quota. Only `agents` may reach it, and
/// only `agents/launch.rs` the trait that does so.
#[test]
fn only_agents_reaches_the_client_crate_and_only_launch_its_unguarded_requests() {
	fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
		for entry in std::fs::read_dir(dir).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				walk(&path, out);
			} else if path.extension().is_some_and(|e| e == "rs") {
				out.push(path);
			}
		}
	}
	let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
	let mut files = Vec::new();
	for root in ["src", "../ui/src", "../../server/src"] {
		walk(&core.join(root), &mut files);
	}
	let agents = core.join("src/agents");
	let launch = agents.join("launch.rs");
	for path in files {
		if path.ends_with("quotas/guard_tests.rs") {
			continue;
		}
		let text = std::fs::read_to_string(&path).unwrap();
		assert!(
			path.starts_with(&agents) || !text.contains("podkit_fleet"),
			"{}: reach the agent client through crate::agents",
			path.display()
		);
		assert!(
			path == launch || !text.contains("LaunchUnguarded"),
			"{}: launch through crate::agents::Launch",
			path.display()
		);
	}
}

// --- the one conversion of bytes to megabytes -------------------------------------------------

const PIB: i64 = 1 << 50;

/// Every edge of the helper. The function must not panic or wrap with overflow checks on or off
/// (`CARGO_PROFILE_DEV_OVERFLOW_CHECKS=false`, which is how a release build behaves), accept
/// exactly 1 byte to 1 PiB, and round up.
#[test]
fn megabytes_of_accepts_only_what_is_a_limit_and_rounds_up() {
	let inputs = [
		i64::MAX,
		i64::MAX - 1,
		i64::MAX - 1000,
		i64::MIN,
		i64::MIN + 1,
		0,
		-1,
		1,
		MB - 1,
		MB,
		MB + 1,
		2 * MB,
		PIB - 1,
		PIB,
		PIB + 1,
		// The compose parser saturates a size it cannot hold at i64::MAX ("8388608t" is 2^63).
		1 << 62,
	];
	for bytes in inputs {
		let got = guard::megabytes_of("test", bytes, None);
		if (1..=PIB).contains(&bytes) {
			let mb = got.unwrap_or_else(|e| panic!("{bytes}: {e:?}"));
			assert!(
				mb >= 1 && mb * MB >= bytes && (mb - 1) * MB < bytes,
				"{bytes} -> {mb}"
			);
		} else {
			assert!(
				matches!(got, Err(ServerError::QuotaExceeded(_))),
				"{bytes}: {got:?}"
			);
		}
		// And above the team's whole limit it is refused before it is used.
		let within = guard::megabytes_of("test", bytes, Some(4096));
		if (1..=4096 * MB).contains(&bytes) {
			assert!(within.is_ok(), "{bytes}");
		} else {
			assert!(within.is_err(), "{bytes}");
		}
	}
	assert_eq!(guard::megabytes_of("t", 1, None).unwrap(), 1);
	assert_eq!(guard::megabytes_of("t", MB, None).unwrap(), 1);
	assert_eq!(guard::megabytes_of("t", MB + 1, None).unwrap(), 2);
	assert_eq!(guard::megabytes_of("t", PIB, None).unwrap(), PIB / MB);
}

/// The converter for CPU, edge by edge: the exact result or the refusal.
#[test]
fn cpu_millis_of_has_one_answer_for_every_edge() {
	let table: [(f64, Option<i64>); 26] = [
		(0.0, None),
		(-0.0, None),
		(-1.0, None),
		(1e-300, None),
		(1e-30, None),
		(1e-9, None),
		(1e-6, None),
		(0.0004, None),
		(0.0005, None),
		(0.0009, None),
		(0.001, None),
		(0.0099, None),
		(0.009_999, None),
		(0.01, Some(10)),
		(f64::from(0.01_f32), Some(10)),
		(0.0101, Some(11)),
		(0.5, Some(500)),
		(f64::from(0.6_f32), Some(600)),
		(f64::from(0.1_f32), Some(100)),
		(1.0, Some(1000)),
		(65_536.0, Some(65_536_000)),
		(65_536.000_1, None),
		(1e30, None),
		(f64::NAN, None),
		(f64::INFINITY, None),
		(f64::NEG_INFINITY, None),
	];
	for (cores, want) in table {
		let got = guard::cpu_millis_of("t", cores);
		match want {
			Some(millis) => assert_eq!(got.unwrap(), millis, "{cores}"),
			None => assert!(
				matches!(got, Err(ServerError::QuotaExceeded(_))),
				"{cores}: {got:?}"
			),
		}
	}
}

/// Every place that converts a CPU or memory limit goes through `megabytes_of` or
/// `cpu_millis_of`. This scans the source for the arithmetic that converts one and fails when it
/// appears outside the two functions, unless the line is listed here with why it only sees a
/// value that something validated already.
#[test]
fn no_limit_is_converted_outside_the_two_converters() {
	const WORDS: [&str; 4] = ["cpu", "memory", "cores", "nano"];
	const PATTERNS: [&str; 9] = [
		"* 1000.0",
		"* 1_000_000_000",
		"* 1e9",
		"* 1024 * 1024",
		"MB - 1",
		"1024 * 1024 - 1",
		"as f32",
		"ceil()",
		"round()",
	];
	const ALLOWED: [(&str, &str); 21] = [
		("buckets/mod.rs", "i64::from(MEMORY_MB) * 1024 * 1024"), // the bucket's fixed 256 MB
		("buckets/mod.rs", "bucket.size_limit_mb.unsigned_abs()"), // disk, not memory: the engine's quota
		("applications/service.rs", "m) * 1024 * 1024 > "), // an i32 MB count, checked just above
		("applications/service.rs", "cpu.map(|c| c as f32)"), // narrowing after validate_limits
		("databases/service.rs", "cpu.map(|c| c as f32)"),  // narrowing after validate_limits
		("builds/mod.rs", "memory_bytes: team.memory_limit_mb"), // i32 MB, 256 to 1 TiB, builds::service
		("models/run.rs", "memory_bytes: model.memory_limit_mb"), // i32 MB, 256 to 4 TiB, models::service
		("quotas/required.rs", "*memory_bytes = Some(i64::from(mb)"), // the instance's default, 64 MB to 4 TB
		("agent/src/build.rs", "assert_eq!(q.memory"),                // a unit test's expectation
		("quotas/required.rs", "self.cpu_cores.map(|c| c as f32)"), // the instance's default, 1 to 256000 millicores
		("quotas/service.rs", "x.cpu * 1000.0"), // the SQL mirror of cpu_millis_of, clamped to 65536 cores per row
		(
			"agent/src/podman/containers.rs",
			"(cores * 1_000_000_000.0).ceil()",
		), // after check_limits, in the agent
		("agent/src/podman/containers.rs", ".map(|cores|"), // the line that follows
		("cron/run.rs", "app.memory_limit_mb.map(|mb|"), // the application's i32 MB, validate_limits
		("iac/objects.rs", "let narrow = cpu as f32"), // compares a file's value with the stored REAL only
		(
			"proto/src/deploy.rs",
			"cores as f32 >= MIN_CPU_CORES as f32",
		), // the floor's comparison, not a conversion
		("agent/src/podman/images.rs", "c * BUILD_CPU_PERIOD"), // a build cap from guard::build, at least 1000 of 100000
		("models/run.rs", "assert_eq!(spec.memory_bytes"),      // a unit test's expectation
		("quadlet.rs", "s.memory_bytes = Some(512"),            // a unit test's fixture
		("databases/pooler.rs", "i64::from(MEMORY_MB) * 1024 * 1024"), // the pooler's fixed 64 MB
		("agent/src/runtimes.rs", "(cores * CPU_PERIOD as f64)"), // after check_limits, in the agent
	];
	let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
	let mut hits = Vec::new();
	for dir in [
		"crates/core/src",
		"crates/ui/src",
		"crates/proto/src",
		"crates/fleet/src",
		"agent/src",
		"server/src",
		"cli/src",
	] {
		let mut files = Vec::new();
		collect(&root.join(dir), &mut files);
		for (name, text) in files {
			if name.ends_with("quotas/guard.rs") {
				continue;
			}
			for line in text.lines() {
				let lower = line.to_lowercase();
				let converts = PATTERNS.iter().any(|p| line.contains(p));
				if converts
					&& WORDS.iter().any(|w| lower.contains(w))
					&& !ALLOWED
						.iter()
						.any(|(f, l)| name.ends_with(f) && line.contains(l))
				{
					hits.push(format!("{name}: {}", line.trim()));
				}
			}
		}
	}
	assert!(
		hits.is_empty(),
		"a limit is converted outside guard::megabytes_of and guard::cpu_millis_of:\n{}",
		hits.join("\n")
	);
}

fn collect(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries {
		let path = entry.unwrap().path();
		if path.is_dir() {
			collect(&path, out);
		} else if path.extension().is_some_and(|e| e == "rs") {
			let name = path.to_string_lossy().into_owned();
			let test = name.contains("/tests/")
				|| ["tests.rs", "test.rs", "live.rs"]
					.iter()
					.any(|t| name.ends_with(t));
			if !test {
				out.push((name, std::fs::read_to_string(&path).unwrap()));
			}
		}
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_refuses_a_huge_memory_limit_in_every_container_it_checks(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	for bytes in [i64::MAX, i64::MAX - 1, i64::MAX - 1000, PIB + 1, PIB] {
		let refused = admitted(&b.db, b.team, &spec(&service, Some(bytes), Some(0.5)))
			.await
			.unwrap_err();
		assert!(refused.contains("memory"), "{bytes}: {refused}");
		assert!(
			guard::cron_run(&b.db, TeamId(b.team), &container(Some(bytes), Some(0.5)))
				.await
				.is_err(),
			"cron {bytes}"
		);
	}
}

/// A suspended team launches nothing, by any of the three requests the agent client takes, with
/// or without limits; lifting the suspension admits them again.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn guard_refuses_every_launch_of_a_suspended_team(db: PgPool) {
	let f = fx(db).await;
	let (_, app) = f.create_app("free", json!({})).await;
	let service = format!("app-{}", app["id"].as_i64().unwrap());
	let team = f.team();
	let request = proto::BuildRequest {
		service: service.clone(),
		repo_url: "https://example.com/r.git".to_owned(),
		git_ref: "main".to_owned(),
		commit: None,
		auth: proto::GitAuth::None,
		build: proto::Build::Dockerfile {
			path: "Dockerfile".to_owned(),
		},
		options: BuildOptions::default(),
		upload: None,
	};
	let launches = |team| {
		let (db, spec, run, build) = (
			f.db.clone(),
			spec(&service, None, None),
			container(None, None),
			request.clone(),
		);
		async move {
			(
				guard::deploy(&db, team, &spec).await.map(|_| ()),
				guard::cron_run(&db, team, &run).await.map(|_| ()),
				guard::build(&db, team, &build).await.map(|_| ()),
			)
		}
	};
	let (a, b, c) = launches(team).await;
	assert!(a.is_ok() && b.is_ok() && c.is_ok(), "{a:?} {b:?} {c:?}");

	sqlx::query("UPDATE teams SET suspended_at = NOW() WHERE id = $1")
		.bind(team.0)
		.execute(&f.db)
		.await
		.unwrap();
	let (a, b, c) = launches(team).await;
	for (what, got) in [("deploy", a), ("cron run", b), ("build", c)] {
		assert!(
			matches!(got, Err(ServerError::TeamSuspended)),
			"{what}: {got:?}"
		);
	}

	sqlx::query("UPDATE teams SET suspended_at = NULL WHERE id = $1")
		.bind(team.0)
		.execute(&f.db)
		.await
		.unwrap();
	let (a, b, c) = launches(team).await;
	assert!(a.is_ok() && b.is_ok() && c.is_ok(), "{a:?} {b:?} {c:?}");
}

/// Each function that makes an `Admitted` starts with the suspension check, so a launch added
/// tomorrow through a new function of the guard would have to leave it out on purpose.
#[test]
fn every_function_that_admits_a_launch_checks_the_suspension_first() {
	let source = include_str!("guard.rs");
	for name in ["deploy", "rerun", "app", "cron_run", "build", "rebuild"] {
		let start = source
			.find(&format!("pub async fn {name}<'a>("))
			.unwrap_or_else(|| panic!("guard::{name} moved"));
		let body = &source[start..];
		let open = body.find("{\n").expect("a body");
		let first = body[open + 2..].lines().next().unwrap_or_default().trim();
		assert_eq!(first, "active(db, team).await?;", "guard::{name}");
	}
}
