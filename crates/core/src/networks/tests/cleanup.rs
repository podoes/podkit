//! The sweep of orphan environment networks and the delete paths that start it.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use super::{Connections, Setup};
use crate::ids::ServerId;
use crate::networks::cleanup::{self, Quiet};

const AT_ONCE: Quiet = Quiet {
	poll: Duration::from_millis(1),
	cap: Duration::from_millis(1),
};

async fn environment_ids(db: &PgPool) -> Vec<i64> {
	sqlx::query_scalar("SELECT id FROM environments ORDER BY id")
		.fetch_all(db)
		.await
		.unwrap()
}

impl Setup {
	async fn pass(&self, quiet: Quiet) {
		let server = crate::servers::find(&self.db, ServerId(self.server))
			.await
			.unwrap()
			.unwrap();
		cleanup::pass(&self.state, &server, quiet).await;
	}

	fn host_has(&self, names: &[&str]) {
		*self.agent.host_networks.lock().unwrap() = names.iter().map(|n| (*n).to_owned()).collect();
	}

	fn removed(&self) -> Vec<String> {
		self.agent
			.calls("DELETE")
			.into_iter()
			.map(|(p, _)| p)
			.collect()
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_pass_removes_only_networks_of_deleted_environments(db: PgPool) {
	let s = Setup::new(db).await;
	let live = environment_ids(&s.db).await[0];
	let gone = s.staging;
	sqlx::query("DELETE FROM environments WHERE id = $1")
		.bind(gone)
		.execute(&s.db)
		.await
		.unwrap();
	let (live_name, gone_name) = (format!("podkit-env-{live}"), format!("podkit-env-{gone}"));
	s.host_has(&[
		&live_name,
		&gone_name,
		"podkit-net-1",
		"podkit-stack-9",
		"podkit-env-",
		"podkit-env-12x",
		"imported",
	]);

	s.pass(AT_ONCE).await;

	assert_eq!(s.removed(), [format!("/v1/networks/{gone_name}")]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_pass_waits_while_connections_are_open_and_goes_at_the_cap(db: PgPool) {
	let s = Setup::new(db).await;
	let gone = 987_654;
	let name = format!("podkit-env-{gone}");

	s.host_has(&[&name]);
	*s.agent.connections.lock().unwrap() = Connections::Open(2);
	let quiet = Quiet {
		poll: Duration::from_millis(20),
		cap: Duration::from_millis(200),
	};
	let started = Instant::now();
	let pass = s.pass(quiet);
	tokio::pin!(pass);
	tokio::select! {
		() = &mut pass => panic!("the pass ended before the cap"),
		() = tokio::time::sleep(Duration::from_millis(100)) => {}
	}
	assert!(
		s.removed().is_empty(),
		"nothing is removed while connections are open"
	);
	pass.await;
	assert!(
		started.elapsed() >= Duration::from_millis(200),
		"{:?}",
		started.elapsed()
	);
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);
	assert!(*s.agent.connection_polls.lock().unwrap() >= 5);

	// A quiet proxy: removed on the first answer, long before the cap.
	s.host_has(&[&name]);
	*s.agent.connections.lock().unwrap() = Connections::Open(0);
	let long = Quiet {
		poll: Duration::from_secs(30),
		cap: Duration::from_secs(60),
	};
	let started = Instant::now();
	s.pass(long).await;
	assert!(started.elapsed() < Duration::from_secs(5));
	assert_eq!(s.removed().len(), 2);

	// An answer of "unknown" and an agent without the route both mean no waiting.
	for connections in [Connections::Unknown, Connections::Missing] {
		s.host_has(&[&name]);
		*s.agent.connections.lock().unwrap() = connections;
		let before = s.removed().len();
		let started = Instant::now();
		s.pass(long).await;
		assert!(started.elapsed() < Duration::from_secs(5));
		assert_eq!(s.removed().len(), before + 1);
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_network_with_containers_is_left_and_the_pass_goes_on(db: PgPool) {
	let s = Setup::new(db).await;
	s.host_has(&["podkit-env-987654", "podkit-env-987655"]);
	s.agent
		.delete_refusals
		.lock()
		.unwrap()
		.push(("podkit-env-987654".to_owned(), StatusCode::CONFLICT));

	s.pass(AT_ONCE).await;

	assert_eq!(
		s.removed(),
		[
			"/v1/networks/podkit-env-987654",
			"/v1/networks/podkit-env-987655"
		],
		"the refused one was tried, and the next one after it"
	);
	assert_eq!(
		*s.agent.host_networks.lock().unwrap(),
		["podkit-env-987654"],
		"only the one with containers is left"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_deleting_an_environment_removes_its_network_afterwards(db: PgPool) {
	let s = Setup::new(db).await;
	let live = environment_ids(&s.db).await[0];
	let web = s.app_in("web", live).await;
	let doomed = s.app_in("doomed", s.staging).await;
	s.deploy(web).await;
	s.deploy(doomed).await;
	sqlx::query("DELETE FROM applications WHERE id = $1")
		.bind(doomed)
		.execute(&s.db)
		.await
		.unwrap();
	let (live_name, doomed_name) = (
		format!("podkit-env-{live}"),
		format!("podkit-env-{}", s.staging),
	);
	s.host_has(&[&live_name, &doomed_name]);

	let (status, body) = s
		.send(
			"DELETE",
			&format!(
				"/api/v1/teams/{}/projects/{}/environments/{}",
				s.team, s.project, s.staging
			),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");

	let end = Instant::now() + Duration::from_secs(5);
	while s.removed().is_empty() && Instant::now() < end {
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(s.removed(), [format!("/v1/networks/{doomed_name}")]);
	assert_eq!(*s.agent.host_networks.lock().unwrap(), [live_name]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn environments_deleting_an_empty_project_removes_its_networks(db: PgPool) {
	let s = Setup::new(db).await;
	let web = s.app_in("web", s.staging).await;
	s.deploy(web).await;
	sqlx::query("DELETE FROM applications WHERE id = $1")
		.bind(web)
		.execute(&s.db)
		.await
		.unwrap();
	let name = format!("podkit-env-{}", s.staging);
	s.host_has(&[&name]);

	let (status, body) = s
		.send(
			"DELETE",
			&format!("/api/v1/teams/{}/projects/{}", s.team, s.project),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");

	let end = Instant::now() + Duration::from_secs(5);
	while s.removed().is_empty() && Instant::now() < end {
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);
	assert_eq!(
		json!(crate::tests::count(&s.db, "environments").await),
		json!(0)
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_refusal_of_one_network_does_not_stop_the_pass(db: PgPool) {
	let s = Setup::new(db).await;
	s.host_has(&["podkit-env-987654", "podkit-env-987655"]);
	s.agent.delete_refusals.lock().unwrap().push((
		"podkit-env-987654".to_owned(),
		StatusCode::INTERNAL_SERVER_ERROR,
	));

	s.pass(AT_ONCE).await;

	assert_eq!(
		*s.agent.host_networks.lock().unwrap(),
		["podkit-env-987654"],
		"the second network went although the first was refused with a 500"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_pass_gives_up_after_three_failures_in_a_row(db: PgPool) {
	let s = Setup::new(db).await;
	let names: Vec<String> = (987_650..987_655)
		.map(|n| format!("podkit-env-{n}"))
		.collect();
	s.host_has(&names.iter().map(String::as_str).collect::<Vec<_>>());
	for name in &names {
		s.agent
			.delete_refusals
			.lock()
			.unwrap()
			.push((name.clone(), StatusCode::INTERNAL_SERVER_ERROR));
	}

	s.pass(AT_ONCE).await;

	assert_eq!(s.removed().len(), 3, "{:?}", s.removed());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_kick_is_ignored_while_a_pass_runs_and_the_claim_ends_with_the_pass(db: PgPool) {
	let s = Setup::new(db).await;
	let server = ServerId(s.server);
	let name = "podkit-env-987654";
	s.host_has(&[name]);

	// A pass is running: a kick starts no second one.
	s.state.agents.cleaning.lock().unwrap().insert(server);
	cleanup::kick(&s.state, vec![server]);
	tokio::time::sleep(Duration::from_millis(300)).await;
	assert!(
		s.removed().is_empty(),
		"the kick ran a pass beside the running one"
	);

	// It ended: the next kick runs, and the server is free again afterwards.
	s.state.agents.cleaning.lock().unwrap().remove(&server);
	cleanup::kick(&s.state, vec![server]);
	let end = Instant::now() + Duration::from_secs(5);
	while !s.state.agents.cleaning.lock().unwrap().is_empty() || s.removed().is_empty() {
		assert!(Instant::now() < end, "the kick never finished");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);

	// A server that cannot be loaded ends its pass too.
	cleanup::kick(&s.state, vec![ServerId(987_654_321)]);
	let end = Instant::now() + Duration::from_secs(5);
	while !s.state.agents.cleaning.lock().unwrap().is_empty() {
		assert!(Instant::now() < end, "the claim of a failed pass stayed");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_the_hourly_maintenance_runs_the_sweep_without_waiting_for_it(db: PgPool) {
	let s = Setup::new(db).await;
	let name = "podkit-env-987654";
	s.host_has(&[name]);
	// A proxy that never goes quiet: the sweep waits for its cap, the tick must not.
	*s.agent.connections.lock().unwrap() = Connections::Open(5);
	let started = Instant::now();
	crate::maintenance::tick(&s.state).await;
	assert!(
		started.elapsed() < Duration::from_secs(20),
		"{:?}",
		started.elapsed()
	);
	let end = Instant::now() + Duration::from_secs(5);
	while *s.agent.connection_polls.lock().unwrap() == 0 {
		assert!(Instant::now() < end, "the tick never started the sweep");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert!(s.removed().is_empty(), "it is waiting for a quiet proxy");

	// A sweep and a pass on a server with one running do not overlap.
	assert!(
		s.state
			.agents
			.cleaning
			.lock()
			.unwrap()
			.contains(&ServerId(s.server))
	);
}
