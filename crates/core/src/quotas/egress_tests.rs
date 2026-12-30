//! The outbound policy: who is limited, what the guard stamps, who may change it and what each
//! server says. `cargo test -p podkit-core --lib -- quotas::egress_tests`.

use crate::agents::Launch;
use axum::http::StatusCode;
use proto::{CronRunRequest, CronTarget, DeploySpec, Egress, EgressRules};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::defaults_tests::bob;
use super::guard;
use super::tests::{Fx, fx};
use crate::tests::api_tokens::{make, secret};
use crate::tests::{call, count, db_test};

const MB: i64 = 1024 * 1024;
const URL: &str = "/api/v1/instance/egress";

fn defaults() -> Egress {
	Egress {
		required: true,
		rules: EgressRules {
			blocked_ports: vec![25, 3333, 3334, 14433, 14444, 45700],
			blocked_cidrs: [
				"10.0.0.0/8",
				"100.64.0.0/10",
				"169.254.0.0/16",
				"172.16.0.0/12",
				"192.168.0.0/16",
				"fc00::/7",
				"fe80::/10",
			]
			.map(str::to_owned)
			.to_vec(),
			max_connections: 2000,
			new_per_second: 200,
		},
	}
}

fn spec(service: &str) -> DeploySpec {
	let mut spec: DeploySpec = serde_json::from_value(json!({
		"service": service, "instance_id": 3,
		"source": {"type": "image", "reference": "alpine:3", "pull": true},
		"env": [], "command": null, "container_port": null, "routing": null,
		"network_aliases": [], "volumes": [], "published_ports": [],
		"memory_bytes": null, "cpu_cores": null, "strategy": "rolling",
		"ingress": {"http_port": 80, "https_port": 443, "acme_email": null}
	}))
	.unwrap();
	spec.memory_bytes = Some(512 * MB);
	spec.cpu_cores = Some(0.5);
	spec
}

/// bob's limited team with an application, and its service name.
async fn limited(f: &Fx) -> (Fx, String) {
	let b = bob(f).await;
	let (s, body) = b.create_app("web", json!({})).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let service = format!("app-{}", body["id"].as_i64().unwrap());
	(b, service)
}

async fn stamped(f: &Fx, team: i64, spec: &DeploySpec) -> Option<Egress> {
	guard::deploy(&f.db, crate::ids::TeamId(team), spec)
		.await
		.unwrap()
		.get()
		.egress
		.clone()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_a_limited_teams_deploy_carries_the_default_policy_and_nothing_else_does(
	db: PgPool,
) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	assert_eq!(stamped(&b, b.team, &spec(&service)).await, Some(defaults()));

	// The administrator's team has no limits: nothing is stamped, and the request that is
	// admitted is the very one that was sent.
	let plain = spec("app-1");
	assert_eq!(stamped(&f, f.team, &plain).await, None);
	let admitted = guard::deploy(&f.db, f.team(), &plain).await.unwrap();
	assert!(
		std::ptr::eq(admitted.get(), std::ptr::addr_of!(plain)),
		"no copy, no change"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_every_sandbox_with_a_network_of_a_limited_team_is_stamped(db: PgPool) {
	let f = fx(db).await;
	let (b, _) = limited(&f).await;
	for (network, stamp) in [
		("none", None),
		("allowlist", Some(defaults())),
		("open", Some(defaults())),
	] {
		let sandbox: proto::sandbox::SandboxSpec = serde_json::from_value(json!({
			"name": "podkit-sbx-1", "image": "alpine:3", "runtime": "crun",
			"memory_bytes": 64 * MB, "cpu_cores": 0.5, "pids_limit": 64, "lifetime_s": 60,
			"network": network,
		}))
		.unwrap();
		let admitted = guard::sandbox(&f.db, crate::ids::TeamId(b.team), &sandbox)
			.await
			.unwrap();
		assert_eq!(admitted.get().egress, stamp, "{network}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_a_forged_stamp_is_replaced_by_the_guard(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	let mut lenient = spec(&service);
	lenient.egress = Some(Egress {
		required: false,
		rules: EgressRules::default(),
	});
	assert_eq!(stamped(&b, b.team, &lenient).await, Some(defaults()));

	let mut forged_for_free = spec("app-1");
	forged_for_free.egress = Some(defaults());
	assert_eq!(
		stamped(&f, f.team, &forged_for_free).await,
		None,
		"an unlimited team's request does not keep a stamp it was given"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_a_one_shot_container_is_stamped_and_an_exec_is_not(db: PgPool) {
	let f = fx(db).await;
	let (b, _) = limited(&f).await;
	let container = |egress| CronRunRequest {
		run_id: 1,
		target: CronTarget::Container {
			image: "alpine:3".to_owned(),
			auth: None,
			command: "true".to_owned(),
			env: Vec::new(),
			attach: Vec::new(),
			memory_bytes: Some(512 * MB),
			cpu_cores: Some(0.5),
			volumes: Vec::new(),
			egress,
		},
	};
	let request = container(None);
	let admitted = guard::cron_run(&b.db, b.team(), &request).await.unwrap();
	let CronTarget::Container { egress, .. } = &admitted.get().target else {
		panic!("a container");
	};
	assert_eq!(egress.as_deref(), Some(&defaults()));
	let request = container(None);
	let admitted = guard::cron_run(&f.db, f.team(), &request).await.unwrap();
	let CronTarget::Container { egress, .. } = &admitted.get().target else {
		panic!("a container");
	};
	assert_eq!(egress.as_deref(), None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_a_limited_team_may_not_add_capabilities_that_change_its_address(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	for cap in ["NET_ADMIN", "cap_net_raw", "ALL"] {
		let mut s = spec(&service);
		s.options.cap_add = vec![cap.to_owned()];
		let refused = guard::deploy(&b.db, b.team(), &s).await.unwrap_err();
		assert!(
			refused.to_string().contains("pick its own address"),
			"{cap}: {refused}"
		);
	}
	let mut fine = spec(&service);
	fine.options.cap_add = vec!["CHOWN".to_owned()];
	guard::deploy(&b.db, b.team(), &fine).await.unwrap();

	b.team_exempt(&f, true).await;
	let mut s = spec(&service);
	s.options.cap_add = vec!["NET_ADMIN".to_owned()];
	guard::deploy(&b.db, b.team(), &s)
		.await
		.expect("an exempt team is not limited, and may");
}

impl Fx {
	async fn team_exempt(&self, admin: &Fx, exempt: bool) {
		crate::egress::set_exempt(&admin.state, admin.user, self.team(), exempt)
			.await
			.unwrap();
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_exempting_a_team_or_turning_the_policy_off_removes_the_stamp(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	b.team_exempt(&f, true).await;
	assert_eq!(stamped(&b, b.team, &spec(&service)).await, None);
	b.team_exempt(&f, false).await;
	assert_eq!(stamped(&b, b.team, &spec(&service)).await, Some(defaults()));

	let (s, body) = call(
		&f.app,
		"PUT",
		URL,
		Some(&f.token),
		Some(json!({ "enabled": false })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["enabled"], false);
	assert_eq!(stamped(&b, b.team, &spec(&service)).await, None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_the_policy_reads_as_the_factory_values_and_changes_stick(db: PgPool) {
	let f = fx(db).await;
	let (s, body) = call(&f.app, "GET", URL, Some(&f.token), None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["enabled"], true);
	assert_eq!(body["enforcement"], "required");
	assert_eq!(
		body["blocked_ports"],
		json!([25, 3333, 3334, 14433, 14444, 45700])
	);
	assert_eq!(body["max_connections"], 2000);
	assert_eq!(body["new_per_second"], 200);
	assert_eq!(body["exempt_teams"], json!([]));

	let (s, body) = call(
		&f.app,
		"PUT",
		URL,
		Some(&f.token),
		Some(json!({
			"enforcement": "best_effort", "blocked_ports": [465, 25, 25],
			"blocked_cidrs": ["10.1.2.3/8"], "max_connections": 0,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["blocked_ports"], json!([25, 465]));
	assert_eq!(body["blocked_cidrs"], json!(["10.0.0.0/8"]));
	assert_eq!(body["new_per_second"], 200, "what was left out stays");
	let (_, again) = call(&f.app, "GET", URL, Some(&f.token), None).await;
	assert_eq!(again["enforcement"], "best_effort");
	assert_eq!(again["max_connections"], 0);
	let changes: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'egress.settings'")
			.fetch_one(&f.db)
			.await
			.unwrap();
	assert_eq!(changes, 1, "audited");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_the_api_refuses_nonsense_and_stores_nothing(db: PgPool) {
	let f = fx(db).await;
	for body in [
		json!({ "blocked_ports": [0] }),
		json!({ "blocked_ports": [70000] }),
		json!({ "blocked_ports": [-1] }),
		json!({ "blocked_cidrs": ["not a range"] }),
		json!({ "blocked_cidrs": ["10.0.0.0/33"] }),
		json!({ "blocked_cidrs": ["::/129"] }),
		json!({ "blocked_cidrs": [""] }),
		json!({ "max_connections": 1_000_001 }),
		json!({ "new_per_second": -1 }),
		json!({ "enforcement": "sometimes" }),
		json!({ "enabled": "yes" }),
		json!({ "blocked_port": [25] }),
		json!({ "blocked_ports": (1..=65).collect::<Vec<u32>>() }),
	] {
		let (s, response) = call(&f.app, "PUT", URL, Some(&f.token), Some(body.clone())).await;
		assert!(s.is_client_error(), "{body}: {s} {response}");
	}
	assert_eq!(count(&f.db, "instance_settings").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_only_the_administrator_with_a_session_reaches_it(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let team_path = format!("{URL}/teams/{}", b.team);
	let created = make(
		&f.app,
		&f.token,
		f.team,
		json!({ "scopes": ["read", "write", "root"] }),
	)
	.await;
	for (method, path, body) in [
		("GET", URL.to_owned(), None),
		("PUT", URL.to_owned(), Some(json!({ "enabled": false }))),
		("PUT", team_path.clone(), Some(json!({ "exempt": true }))),
	] {
		let (s, _) = call(&f.app, method, &path, Some(&b.token), body.clone()).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "bob {method} {path}");
		let (s, _) = call(&f.app, method, &path, None, body.clone()).await;
		assert!(
			s.is_client_error() && s != StatusCode::OK,
			"anonymous {method} {path}: {s}"
		);
		// The administrator's own API token, even with every scope, is not a session.
		let (s, _) = call(&f.app, method, &path, Some(secret(&created)), body.clone()).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "token {method} {path}");
	}
	let (_, now) = call(&f.app, "GET", URL, Some(&f.token), None).await;
	assert_eq!(now["enabled"], true);
	assert_eq!(count(&f.db, "egress_exempt_teams").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_exempting_a_team_is_audited_and_listed(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let path = format!("{URL}/teams/{}", b.team);
	let (s, body) = call(
		&f.app,
		"PUT",
		&path,
		Some(&f.token),
		Some(json!({ "exempt": true })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(
		body["exempt_teams"],
		json!([{ "id": b.team, "name": "bob" }])
	);
	let (_, body) = call(
		&f.app,
		"PUT",
		&path,
		Some(&f.token),
		Some(json!({ "exempt": false })),
	)
	.await;
	assert_eq!(body["exempt_teams"], json!([]));
	let events: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'egress.exempt'")
			.fetch_one(&f.db)
			.await
			.unwrap();
	assert_eq!(events, 2);
	let (s, _) = call(
		&f.app,
		"PUT",
		&format!("{URL}/teams/999999"),
		Some(&f.token),
		Some(json!({ "exempt": true })),
	)
	.await;
	assert_eq!(s, StatusCode::NOT_FOUND);
}

async fn state_of(f: &Fx, server: i64) -> Value {
	let (_, body) = call(&f.app, "GET", URL, Some(&f.token), None).await;
	body["servers"]
		.as_array()
		.unwrap()
		.iter()
		.find(|s| s["id"] == server)
		.unwrap()
		.clone()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_a_server_is_unknown_until_its_agent_says_and_again_when_the_news_is_old(
	db: PgPool,
) {
	let f = fx(db).await;
	let server = state_of(&f, f.server).await;
	assert_eq!(server["state"], "unknown", "{server}");
	assert!(server["reason"].as_str().unwrap().contains("too old"));

	let report = |state: &str, reason: Option<&str>| json!({ "state": state, "backend": "rootless nft", "reason": reason, "containers": ["podkit-app-1-2"] });
	for (state, reason, want) in [
		("enforced", None, "enforced"),
		("not_enforced", Some("nft is not installed"), "not_enforced"),
		("idle", None, "idle"),
	] {
		sqlx::query(
			"INSERT INTO server_egress (server_id, status) VALUES ($1, $2)
			ON CONFLICT (server_id) DO UPDATE SET status = $2, seen_at = NOW()",
		)
		.bind(f.server)
		.bind(report(state, reason))
		.execute(&f.db)
		.await
		.unwrap();
		let server = state_of(&f, f.server).await;
		assert_eq!(server["state"], want);
		assert_eq!(server["reason"], json!(reason));
		assert_eq!(server["backend"], "rootless nft");
		assert_eq!(server["builds"], false, "builds are never covered");
	}

	sqlx::query(
		"UPDATE server_egress SET seen_at = NOW() - INTERVAL '1 hour' WHERE server_id = $1",
	)
	.bind(f.server)
	.execute(&f.db)
	.await
	.unwrap();
	assert_eq!(
		state_of(&f, f.server).await["state"],
		"unknown",
		"stale news is no news"
	);
}

/// An agent that answers `GET /v1/health` with `features` and nothing else.
fn agent_with(
	features: &'static [&'static str],
) -> (tempfile::TempDir, crate::agents::AgentClient) {
	let dir = tempfile::tempdir().unwrap();
	let socket = dir.path().join("agent.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().route(
		"/v1/health",
		axum::routing::get(move || async move {
			axum::Json(proto::Health {
				version: "0.1.2".to_owned(),
				podman_version: "6".to_owned(),
				features: features.iter().map(|f| (*f).to_owned()).collect(),
				rootless: None,
				egress: None,
				runtimes: Vec::new(),
				default_runtime: None,
				unfiltered_routes: Vec::new(),
			})
		}),
	);
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(dir, crate::agents::AgentClient::local(socket))
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn egress_an_agent_that_would_ignore_a_required_policy_is_not_sent_the_container(db: PgPool) {
	let f = fx(db).await;
	let (b, service) = limited(&f).await;
	let request = spec(&service);
	let (_dir, old) = agent_with(&["canary"]);
	let admitted = guard::deploy(&b.db, b.team(), &request).await.unwrap();
	let refused = old.deploy(admitted).await.err().expect("refused");
	assert!(
		refused
			.to_string()
			.contains("too old to apply the outbound limits"),
		"{refused}"
	);

	// Best effort starts it anyway; that server then shows as not enforced.
	call(
		&f.app,
		"PUT",
		URL,
		Some(&f.token),
		Some(json!({ "enforcement": "best_effort" })),
	)
	.await;
	let admitted = guard::deploy(&b.db, b.team(), &request).await.unwrap();
	assert_eq!(
		admitted.get().egress.as_ref().map(|e| e.required),
		Some(false)
	);
	let error = old.deploy(admitted).await.err().map(|e| e.to_string());
	assert!(
		!error.unwrap_or_default().contains("too old"),
		"the request went to the agent"
	);

	// An unlimited team's container is never held back by the agent's age.
	let plain = spec("app-1");
	let admitted = guard::deploy(&f.db, f.team(), &plain).await.unwrap();
	let error = old.deploy(admitted).await.err().map(|e| e.to_string());
	assert!(!error.unwrap_or_default().contains("too old"));
}
