//! What counts against CPU and memory beyond one container per application: replicas and the
//! rollout peak, database updates, stack services and builds; and who may change limits.
//! `cargo test -p podkit-core --lib -- quotas::reserve_tests`.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;

use super::QuotaKind;
use super::defaults_tests::{app_body, bob, limit, limits_of};
use super::service;
use super::tests::{Fx, fx};
use crate::error::ServerError;
use crate::ids::{ApplicationId, ProjectId};
use crate::replicas::ReplicaConfig;
use crate::tests::{call, count, db_test, scalar};

async fn used(f: &Fx, kind: QuotaKind) -> i64 {
	service::used(&f.db, f.team(), kind, OffsetDateTime::now_utc())
		.await
		.unwrap()
}

fn message(result: Result<(), ServerError>) -> String {
	match result {
		Err(ServerError::QuotaExceeded(m)) => m,
		other => panic!("expected a quota refusal, got {other:?}"),
	}
}

async fn save_replicas(f: &Fx, app: i64, replicas: i32, surge: i32) -> Result<(), ServerError> {
	crate::replicas::service::save(
		&f.state,
		f.user,
		f.team(),
		ProjectId(f.project),
		ApplicationId(app),
		&ReplicaConfig {
			replicas,
			max_surge: surge,
			..ReplicaConfig::default()
		},
	)
	.await
}

/// bob's team (2 cores, 4 GB) with one application at the default 0.5 core and 512 MB.
async fn limited_app(f: &Fx) -> (Fx, i64) {
	let b = bob(f).await;
	let (s, body) = b.create_app("web", json!({})).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let app = body["id"].as_i64().unwrap();
	(b, app)
}

// --- replicas and the rollout peak -----------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_replicas_count_each_copy_and_saving_too_many_is_refused(db: PgPool) {
	let f = fx(db).await;
	let (b, app) = limited_app(&f).await;
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 500);

	// 10 replicas with a surge of 10 would be 20 copies of 0.5 core against 2.
	let refused = save_replicas(&b, app, 10, 10).await.unwrap_err();
	assert!(
		matches!(&refused, ServerError::QuotaExceeded(m) if m.starts_with("CPU limit reached: 500m")
			|| m.starts_with("CPU limit reached: 0.5 cores in use, 2 cores allowed")),
		"{refused:?}"
	);
	assert_eq!(count(&b.db, "application_replicas").await, 0);

	// 3 replicas peak at 4 copies = 2 cores, which fits; 4 peak at 5 copies, which does not.
	save_replicas(&b, app, 3, 1).await.unwrap();
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 1500);
	assert_eq!(used(&b, QuotaKind::MemoryMb).await, 1536);
	let refused = save_replicas(&b, app, 4, 1).await.unwrap_err();
	assert!(
		matches!(refused, ServerError::QuotaExceeded(_)),
		"{refused:?}"
	);
	assert_eq!(
		used(&b, QuotaKind::CpuMillis).await,
		1500,
		"nothing was stored"
	);

	// Fewer replicas is never refused, even when the team is over.
	limit(&f, &b, &[(QuotaKind::CpuMillis, Some(500))]).await;
	save_replicas(&b, app, 2, 1).await.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_deploy_needs_room_for_the_surge_and_for_a_canary(db: PgPool) {
	let f = fx(db).await;
	let (b, app) = limited_app(&f).await;
	save_replicas(&b, app, 2, 1).await.unwrap();
	let application = crate::applications::find_by_id(&b.db, ApplicationId(app))
		.await
		.unwrap()
		.unwrap();
	// 2 copies in use (1 core), a surge of 1 more: 1.5 cores fits in 2.
	service::check_deploy_app(&b.state, &application, "application", true)
		.await
		.unwrap();
	// The limit is lowered to 1.2 cores: the steady state fits, the rollout does not.
	limit(&f, &b, &[(QuotaKind::CpuMillis, Some(1_200))]).await;
	let m = message(service::check_deploy_app(&b.state, &application, "application", true).await);
	assert!(
		m.contains("CPU limit reached: 1 core in use, 1.2 cores allowed"),
		"{m}"
	);

	// A canary runs the new release beside all of them: two more copies, not one.
	limit(&f, &b, &[(QuotaKind::CpuMillis, Some(1_900))]).await;
	service::check_deploy_app(&b.state, &application, "application", true)
		.await
		.unwrap();
	sqlx::query("UPDATE applications SET canary = $2 WHERE id = $1")
		.bind(app)
		.bind(json!({ "step_percent": 20, "interval_secs": 30, "max_error_permille": 20 }))
		.execute(&b.db)
		.await
		.unwrap();
	let m = message(service::check_deploy_app(&b.state, &application, "application", true).await);
	assert!(m.contains("CPU limit reached"), "{m}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_raising_an_applications_limit_counts_every_replica(db: PgPool) {
	let f = fx(db).await;
	let (b, app) = limited_app(&f).await;
	save_replicas(&b, app, 3, 1).await.unwrap();
	let path = format!("{}/projects/{}/applications/{app}", b.base(), b.project);
	let patch = |cpu: f64| {
		call(
			&f.app,
			"PATCH",
			&path,
			Some(&b.token),
			Some(json!({
				"name": "web", "slug": "web", "repo_url": "https://github.com/traefik/whoami",
				"git_ref": "master", "container_port": 80, "memory_limit_mb": 512, "cpu_limit": cpu,
			})),
		)
	};
	// 3 copies at 0.6 core is 1.8 cores, which fits; at 0.7 it is 2.1, which does not.
	let (s, body) = patch(0.6).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let (s, body) = patch(0.7).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert_eq!(
		limits_of(&b, app, "applications").await,
		(Some(512), Some(0.6))
	);
}

// --- databases ------------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_database_update_cannot_grow_past_the_limit(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("{}/projects/{}/databases", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": "orders", "engine": "postgres", "server_id": b.server })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	let id = body["id"].as_i64().unwrap();
	let settings = format!(
		"{}/projects/{}/databases/{id}/settings",
		b.base(),
		b.project
	);
	let (s, body) = call(
		&f.app,
		"PUT",
		&settings,
		Some(&b.token),
		Some(json!({ "memory_limit_mb": 1_000_000, "cpu_limit": 64 })),
	)
	.await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(
		body["error"].as_str().unwrap().contains("limit reached"),
		"{body}"
	);
	assert_eq!(limits_of(&b, id, "databases").await, (Some(512), Some(0.5)));
	assert_eq!(used(&b, QuotaKind::MemoryMb).await, 512);
	// A change that fits is allowed, and lowering is allowed.
	for (mem, cpu) in [(2048, 1.5), (1024, 1.0)] {
		let (s, body) = call(
			&f.app,
			"PUT",
			&settings,
			Some(&b.token),
			Some(json!({ "memory_limit_mb": mem, "cpu_limit": cpu })),
		)
		.await;
		assert!(s.is_success(), "{body}");
	}
}

// --- stack services -------------------------------------------------------------------------

fn compose(services: usize, memory: &str, cpus: &str) -> String {
	let one = |i: usize| {
		format!(
			"  s{i}:\n    image: busybox:1\n    deploy:\n      resources:\n        limits:\n          memory: {memory}\n          cpus: \"{cpus}\"\n"
		)
	};
	(0..services).fold(String::from("services:\n"), |yaml, i| yaml + &one(i))
}

async fn make_stack(b: &Fx, name: &str, yaml: &str) -> (StatusCode, serde_json::Value) {
	call(
		&b.app,
		"POST",
		&format!("{}/projects/{}/stacks", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": name, "compose_yaml": yaml, "env": {}, "server_id": b.server })),
	)
	.await
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_stack_services_count_and_a_stack_past_the_limit_is_refused(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (s, body) = make_stack(&b, "huge", &compose(6, "100g", "64")).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(
		body["error"].as_str().unwrap().contains("limit reached"),
		"{body}"
	);
	assert_eq!(count(&b.db, "stacks").await, 0);

	// 3 services of 0.5 core and 512 MB reserve 1.5 cores and 1.5 GB, and show in the usage.
	let (s, body) = make_stack(&b, "small", &compose(3, "512m", "0.5")).await;
	assert_eq!(s, StatusCode::CREATED, "{body}");
	let id = body["id"].as_i64().unwrap();
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 1500);
	assert_eq!(used(&b, QuotaKind::MemoryMb).await, 1536);

	// Growing it past the quota through an update is refused and keeps what was reserved.
	let (s, body) = call(
		&b.app,
		"PATCH",
		&format!("{}/projects/{}/stacks/{id}", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "compose_yaml": compose(3, "512m", "2") })),
	)
	.await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 1500);

	// A service that names no limit is given the default and counts.
	let (s, body) = make_stack(&b, "plain", "services:\n  a:\n    image: busybox:1\n").await;
	assert_eq!(s, StatusCode::CREATED, "{body}");
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 2000);
	let (s, body) = make_stack(&b, "one-more", "services:\n  a:\n    image: busybox:1\n").await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");

	// A team without a CPU or memory limit reserves nothing to refuse.
	let (s, _) = make_stack(&f, "free", &compose(6, "100g", "64")).await;
	assert_eq!(s, StatusCode::CREATED);
}

// --- builds ---------------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_limited_teams_builds_are_capped_and_cannot_raise_the_cap(db: PgPool) {
	let f = fx(db).await;
	let (b, app) = limited_app(&f).await;
	let server = crate::ids::ServerId(b.server);
	let plan = crate::builds::plan_for(&b.db, b.team(), ApplicationId(app), server)
		.await
		.unwrap();
	assert_eq!(plan.cpu_cores, Some(2.0));
	assert_eq!(plan.memory_bytes, Some(4096 * 1024 * 1024));

	// The team may lower the cap but not raise it past the instance's.
	let user = b.user;
	let input = |cpu: &str, memory: &str| crate::builds::service::TeamInput {
		build_server: String::new(),
		cpu: cpu.to_owned(),
		memory_mb: memory.to_owned(),
	};
	let err = crate::builds::service::save_team(&b.state, user, b.team(), &input("8", "")).await;
	assert!(matches!(err, Err(ServerError::Validation(m)) if m.contains("at most 2 cores")));
	let err = crate::builds::service::save_team(&b.state, user, b.team(), &input("", "8192")).await;
	assert!(matches!(err, Err(ServerError::Validation(m)) if m.contains("at most 4096 MB")));
	crate::builds::service::save_team(&b.state, user, b.team(), &input("1", "1024"))
		.await
		.unwrap();
	let plan = crate::builds::plan_for(&b.db, b.team(), ApplicationId(app), server)
		.await
		.unwrap();
	assert_eq!(
		(plan.cpu_cores, plan.memory_bytes),
		(Some(1.0), Some(1024 * 1024 * 1024))
	);

	// A stored cap above the instance's (the instance's was lowered later) is lowered too.
	sqlx::query("UPDATE build_settings SET cpu_limit = 16 WHERE team_id = $1")
		.bind(b.team)
		.execute(&b.db)
		.await
		.unwrap();
	let plan = crate::builds::plan_for(&b.db, b.team(), ApplicationId(app), server)
		.await
		.unwrap();
	assert_eq!(plan.cpu_cores, Some(2.0));

	// The administrator's own team builds as it always did.
	let plan = crate::builds::plan_for(&f.db, f.team(), ApplicationId(app), server)
		.await
		.unwrap();
	assert_eq!(plan.cpu_cores, None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_limited_team_may_have_two_builds_at_once(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let mut apps = Vec::new();
	for slug in ["a", "b", "c"] {
		let (s, body) = b.create_app(slug, json!({})).await;
		assert_eq!(s, StatusCode::OK, "{body}");
		apps.push(body["id"].as_i64().unwrap());
	}
	let deploy = |app: i64| {
		let path = format!(
			"{}/projects/{}/applications/{app}/deployments",
			b.base(),
			b.project
		);
		let (router, token) = (f.app.clone(), b.token.clone());
		async move { call(&router, "POST", &path, Some(&token), None).await }
	};
	for &app in &apps[..2] {
		let (s, body) = deploy(app).await;
		assert!(s.is_success(), "{s} {body}");
	}
	let (s, body) = deploy(apps[2]).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("Build limit reached"),
		"{body}"
	);
	assert_eq!(
		scalar(&b.db, "SELECT COUNT(*) FROM deployments", None).await,
		2
	);
	// The administrator's team has no such cap.
	let (_, body) = f.create_app("free", json!({})).await;
	let app = body["id"].as_i64().unwrap();
	let (s, body) = call(
		&f.app,
		"POST",
		&format!(
			"{}/projects/{}/applications/{app}/deployments",
			f.base(),
			f.project
		),
		Some(&f.token),
		None,
	)
	.await;
	assert!(s.is_success(), "{s} {body}");
}

// --- who may change limits ------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_the_administrator_lowers_the_limits_of_a_team_they_are_not_in(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let member: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND user_id = $2")
			.bind(b.team)
			.bind(f.user.0)
			.fetch_one(&f.db)
			.await
			.unwrap();
	assert_eq!(member, 0, "the administrator is not in bob's team");
	let path = format!("{}/usage/limits", b.base());
	let (s, body) = call(
		&f.app,
		"PUT",
		&path,
		Some(&f.token),
		Some(json!({ "limits": { "applications": 1 } })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let apps = body["quotas"]
		.as_array()
		.unwrap()
		.iter()
		.find(|q| q["kind"] == "applications")
		.unwrap();
	assert_eq!(
		(&apps["limit"], &apps["source"]),
		(&json!(1), &json!("admin"))
	);

	let diff: serde_json::Value = sqlx::query_scalar(
		"SELECT diff FROM audit_events WHERE action = 'quota.update' AND team_id = $1",
	)
	.bind(b.team)
	.fetch_one(&f.db)
	.await
	.unwrap();
	assert_eq!(diff["administrator_not_member"], true, "{diff}");

	// Its own owner still may not, and a stranger still finds nothing.
	let (s, _) = call(
		&f.app,
		"PUT",
		&path,
		Some(&b.token),
		Some(json!({ "limits": { "applications": 99 } })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, _) = call(
		&f.app,
		"PUT",
		&format!("{}/usage/limits", "/api/v1/teams/999999"),
		Some(&f.token),
		Some(json!({ "limits": {} })),
	)
	.await;
	assert_eq!(s, StatusCode::NOT_FOUND);
}

// --- limits that mean "none" ----------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_database_limit_of_zero_or_below_is_refused_on_create_and_update(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let create = |memory: i64, cpu: f64| {
		let path = format!("{}/projects/{}/databases", b.base(), b.project);
		let (router, token, server) = (f.app.clone(), b.token.clone(), b.server);
		async move {
			call(
				&router,
				"POST",
				&path,
				Some(&token),
				Some(json!({
					"name": "orders", "engine": "postgres", "server_id": server,
					"memory_limit_mb": memory, "cpu_limit": cpu,
				})),
			)
			.await
		}
	};
	for (memory, cpu) in [
		(0, 0.0),
		(0, 0.5),
		(512, 0.0),
		(-2_000_000_000, -1000.0),
		(-1, 0.5),
	] {
		let (s, body) = create(memory, cpu).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{memory}/{cpu}: {body}");
	}
	assert_eq!(count(&b.db, "databases").await, 0);

	let (_, body) = call(
		&f.app,
		"POST",
		&format!("{}/projects/{}/databases", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": "orders", "engine": "postgres", "server_id": b.server })),
	)
	.await;
	let id = body["id"].as_i64().unwrap();
	let settings = format!(
		"{}/projects/{}/databases/{id}/settings",
		b.base(),
		b.project
	);
	for (memory, cpu) in [(0, 0.5), (512, 0.0), (-2_000_000_000, -1000.0)] {
		let (s, body) = call(
			&f.app,
			"PUT",
			&settings,
			Some(&b.token),
			Some(json!({ "memory_limit_mb": memory, "cpu_limit": cpu })),
		)
		.await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{memory}/{cpu}: {body}");
	}
	assert_eq!(limits_of(&b, id, "databases").await, (Some(512), Some(0.5)));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_usage_never_goes_below_zero_even_for_a_row_written_around_the_checks(db: PgPool) {
	let f = fx(db).await;
	let (b, app) = limited_app(&f).await;
	sqlx::query(
		"UPDATE applications SET memory_limit_mb = -2000000000, cpu_limit = -1000 WHERE id = $1",
	)
	.bind(app)
	.execute(&b.db)
	.await
	.unwrap();
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 0);
	assert_eq!(used(&b, QuotaKind::MemoryMb).await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_stack_limit_that_means_none_is_refused_in_every_spelling(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	for (what, service) in [
		("mem_limit: 0", "    mem_limit: 0\n"),
		("mem_limit: \"0\"", "    mem_limit: \"0\"\n"),
		("mem_limit: 0m", "    mem_limit: 0m\n"),
		("cpus: 0", "    cpus: 0\n"),
		("cpus: \"0\"", "    cpus: \"0\"\n"),
		(
			"deploy memory 0",
			"    deploy:\n      resources:\n        limits:\n          memory: 0\n",
		),
		(
			"deploy cpus 0",
			"    deploy:\n      resources:\n        limits:\n          cpus: \"0\"\n",
		),
		("negative cpus", "    cpus: -1\n"),
	] {
		let yaml = format!("services:\n  web:\n    image: busybox:1\n{service}");
		let (s, body) = make_stack(&b, "zero", &yaml).await;
		assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {body}");
	}
	assert_eq!(count(&b.db, "stacks").await, 0);
}

#[test]
fn quotas_a_container_limit_of_zero_or_less_is_filled_with_the_default() {
	let required = crate::quotas::required::Required {
		cpu_cores: Some(0.5),
		memory_mb: Some(512),
	};
	for (memory, cpu) in [
		(Some(0), Some(0.0)),
		(Some(-4), Some(-1.0)),
		(None, Some(f64::NAN)),
	] {
		let (mut m, mut c) = (memory, cpu);
		required.fill_container(&mut m, &mut c);
		assert_eq!(
			(m, c),
			(Some(512 * 1024 * 1024), Some(0.5)),
			"{memory:?} {cpu:?}"
		);
	}
	let (mut m, mut c) = (Some(64 * 1024 * 1024), Some(2.0));
	required.fill_container(&mut m, &mut c);
	assert_eq!(
		(m, c),
		(Some(64 * 1024 * 1024), Some(2.0)),
		"a real limit is kept"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_stack_memory_that_overflows_is_refused_and_counts_for_nothing_else(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	// Sizes that saturate or exceed i64: they used to wrap into a small or negative count.
	for (what, memory) in [
		("i64::MAX", "9223372036854775807"),
		("i64::MAX - 1000", "9223372036854774807"),
		("8388608t", "8388608t"),
		("1 PiB + 1", "1125899906842625"),
		("u64::MAX", "18446744073709551615"),
		("i64::MAX + 1", "9223372036854775808"),
	] {
		let yaml = format!("services:\n  web:\n    image: busybox:1\n    mem_limit: {memory}\n");
		for team in [&b, &f] {
			let (s, body) = make_stack(team, "huge", &yaml).await;
			assert!(
				s == StatusCode::PAYMENT_REQUIRED || s == StatusCode::UNPROCESSABLE_ENTITY,
				"{what}: {s} {body}"
			);
		}
	}
	assert_eq!(count(&b.db, "stacks").await, 0);
	assert_eq!(used(&b, QuotaKind::MemoryMb).await, 0);
}

// --- the CPU floor and bound ------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_cpu_limit_outside_one_thousandth_to_65536_cores_is_refused_everywhere(
	db: PgPool,
) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (_, web) = b.create_app("web", json!({})).await;
	let web = web["id"].as_i64().unwrap();
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("{}/projects/{}/databases", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": "orders", "engine": "postgres", "server_id": b.server })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	let database = body["id"].as_i64().unwrap();
	for team in [&b, &f] {
		for cpu in [1e-30, 1e-6, 0.0004, 0.0009, 1e30, 65_536.5] {
			let (s, body) = team.create_app("tiny", json!({ "cpu_limit": cpu })).await;
			assert_eq!(s, StatusCode::BAD_REQUEST, "app {cpu}: {body}");
			let (s, body) = call(
				&f.app,
				"POST",
				&format!("{}/projects/{}/databases", team.base(), team.project),
				Some(&team.token),
				Some(json!({
					"name": "tiny", "engine": "postgres", "server_id": team.server,
					"cpu_limit": cpu, "memory_limit_mb": 512,
				})),
			)
			.await;
			assert_eq!(s, StatusCode::BAD_REQUEST, "database {cpu}: {body}");
			let yaml = format!("services:\n  web:\n    image: busybox:1\n    cpus: \"{cpu}\"\n");
			let (s, body) = make_stack(team, "tiny", &yaml).await;
			assert!(
				s == StatusCode::UNPROCESSABLE_ENTITY || s == StatusCode::PAYMENT_REQUIRED,
				"stack {cpu}: {s} {body}"
			);
		}
	}
	// An update cannot slip one in either.
	for cpu in [0.0004, 1e30] {
		let (s, body) = call(
			&f.app,
			"PATCH",
			&format!("{}/projects/{}/applications/{web}", b.base(), b.project),
			Some(&b.token),
			Some(app_body(
				&json!({ "memory_limit_mb": 512, "cpu_limit": cpu }),
			)),
		)
		.await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "update {cpu}: {body}");
		let (s, body) = call(
			&f.app,
			"PUT",
			&format!(
				"{}/projects/{}/databases/{database}/settings",
				b.base(),
				b.project
			),
			Some(&b.token),
			Some(json!({ "memory_limit_mb": 512, "cpu_limit": cpu })),
		)
		.await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "database update {cpu}: {body}");
	}
	// Memory above 1 PiB is refused the same way.
	let (s, body) = b
		.create_app("huge", json!({ "memory_limit_mb": 2_000_000_000 }))
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		limits_of(&b, web, "applications").await,
		(Some(512), Some(0.5))
	);

	// The smallest limit there is counts as ten millicores, in an application and a stack.
	let (s, body) = b.create_app("small", json!({ "cpu_limit": 0.01 })).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 500 + 500 + 10);
	let yaml = "services:\n  web:\n    image: busybox:1\n    cpus: \"0.01\"\n";
	let (s, body) = make_stack(&b, "small", yaml).await;
	assert_eq!(s, StatusCode::CREATED, "{body}");
	assert_eq!(used(&b, QuotaKind::CpuMillis).await, 500 + 500 + 10 + 10);
	let (s, body) = b.create_app("tiny", json!({ "cpu_limit": 0.0099 })).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_usage_survives_a_row_with_an_absurd_cpu_limit(db: PgPool) {
	let f = fx(db).await;
	let (_, app) = f.create_app("odd", json!({})).await;
	let app = app["id"].as_i64().unwrap();
	// Written around the checks, as an older version could: 1e30 cores, and one that is far below a
	// millicore.
	sqlx::query("UPDATE applications SET cpu_limit = 1e30, memory_limit_mb = 512 WHERE id = $1")
		.bind(app)
		.execute(&f.db)
		.await
		.unwrap();
	f.limit(&[(QuotaKind::CpuMillis, Some(1_000_000_000))])
		.await;
	assert_eq!(used(&f, QuotaKind::CpuMillis).await, 65_536_000);
	sqlx::query("UPDATE applications SET cpu_limit = 0.0001 WHERE id = $1")
		.bind(app)
		.execute(&f.db)
		.await
		.unwrap();
	assert_eq!(used(&f, QuotaKind::CpuMillis).await, 1);
	let (s, _) = f
		.create_app("next", json!({ "cpu_limit": 0.5, "memory_limit_mb": 64 }))
		.await;
	assert_eq!(s, StatusCode::OK, "the quota checks still work");
}
