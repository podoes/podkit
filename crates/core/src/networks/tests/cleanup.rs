//! The sweep of orphan environment networks and the delete paths that start it.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use super::{Connections, Setup};
use crate::agents::AgentKey;
use crate::ids::{ServerId, TeamId, UserId};
use crate::networks::cleanup::{self, Quiet, Retry};
use crate::servers::Server;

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
	async fn server(&self) -> Server {
		crate::servers::find(&self.db, ServerId(self.server))
			.await
			.unwrap()
			.unwrap()
	}

	async fn pass(&self, quiet: Quiet) {
		cleanup::pass(&self.state, &self.server().await, quiet).await;
	}

	/// How many times the agent was asked for the list of networks.
	fn network_lists(&self) -> usize {
		self.agent
			.calls("GET")
			.iter()
			.filter(|(path, _)| path == "/v1/networks")
			.count()
	}

	/// Puts `names` on the agent, as networks this database had.
	async fn host_has(&self, names: &[&str]) {
		sqlx::query(
			"INSERT INTO retired_networks (podman_name)
			SELECT n FROM UNNEST($1::TEXT[]) n WHERE n ~ '^podkit-env-[0-9]+$'
			ON CONFLICT DO NOTHING",
		)
		.bind(names)
		.execute(&self.db)
		.await
		.unwrap();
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
	])
	.await;

	s.pass(AT_ONCE).await;

	assert_eq!(s.removed(), [format!("/v1/networks/{gone_name}")]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_pass_leaves_a_network_another_control_plane_made(db: PgPool) {
	let s = Setup::new(db).await;
	// On the agent, named like this database's, and never in it.
	*s.agent.host_networks.lock().unwrap() = vec!["podkit-env-987654".to_owned()];

	s.pass(AT_ONCE).await;

	assert!(s.removed().is_empty(), "{:?}", s.removed());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_pass_waits_while_connections_are_open_and_goes_at_the_cap(db: PgPool) {
	let s = Setup::new(db).await;
	let gone = 987_654;
	let name = format!("podkit-env-{gone}");

	s.host_has(&[&name]).await;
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
	s.host_has(&[&name]).await;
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
		s.host_has(&[&name]).await;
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
	s.host_has(&["podkit-env-987654", "podkit-env-987655"])
		.await;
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
	// Set directly: the delete itself has to record the network.
	*s.agent.host_networks.lock().unwrap() = vec![live_name.clone(), doomed_name.clone()];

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
	s.host_has(&[&name]).await;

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
	s.host_has(&["podkit-env-987654", "podkit-env-987655"])
		.await;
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
	s.host_has(&names.iter().map(String::as_str).collect::<Vec<_>>())
		.await;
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

/// A pass over one network per answer: `None` is removed, `Some(status)` is refused with it.
/// Returns the networks the pass asked the agent to delete, in order, and those left.
async fn pass_answering(db: PgPool, answers: &[Option<StatusCode>]) -> (Vec<String>, Vec<String>) {
	let s = Setup::new(db).await;
	let names: Vec<String> = (0..answers.len())
		.map(|n| format!("podkit-env-{}", 987_000 + n))
		.collect();
	s.host_has(&names.iter().map(String::as_str).collect::<Vec<_>>())
		.await;
	for (name, answer) in names.iter().zip(answers) {
		if let Some(status) = answer {
			s.agent
				.delete_refusals
				.lock()
				.unwrap()
				.push((name.clone(), *status));
		}
	}
	s.pass(AT_ONCE).await;
	let tried = s
		.removed()
		.into_iter()
		.map(|p| p.trim_start_matches("/v1/networks/").to_owned())
		.collect();
	let left = s.agent.host_networks.lock().unwrap().clone();
	(tried, left)
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_conflict_does_not_count_toward_the_failures_that_end_a_pass(db: PgPool) {
	let conflict = Some(StatusCode::CONFLICT);
	let (tried, left) = pass_answering(db, &[conflict, conflict, conflict, None, None, None]).await;
	assert_eq!(tried.len(), 6, "{tried:?}");
	assert_eq!(
		left,
		[
			"podkit-env-987000",
			"podkit-env-987001",
			"podkit-env-987002"
		]
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_removal_and_a_conflict_reset_the_failures_in_a_row(db: PgPool) {
	let err = Some(StatusCode::INTERNAL_SERVER_ERROR);
	let conflict = Some(StatusCode::CONFLICT);
	let (tried, _) = pass_answering(
		db.clone(),
		&[err, err, None, err, err, conflict, err, err, None, None],
	)
	.await;
	assert_eq!(tried.len(), 10, "{tried:?}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_missing_network_resets_the_failures_in_a_row(db: PgPool) {
	let err = Some(StatusCode::INTERNAL_SERVER_ERROR);
	let (tried, _) =
		pass_answering(db, &[err, err, Some(StatusCode::NOT_FOUND), err, err, None]).await;
	assert_eq!(tried.len(), 6, "{tried:?}");
}

/// A second team has its own `local` row, which is the same agent as the first team's.
async fn two_rows_of_one_agent(s: &Setup) -> Vec<Server> {
	let (_, bob) = crate::tests::user_with_team(&s.app, "bob").await;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
		VALUES ($1, $2, 'local', 'localhost', '/run/podman.sock', TRUE, 'active')",
	)
	.bind(crate::ids::ServerId::generate().0)
	.bind(bob)
	.execute(&s.db)
	.await
	.unwrap();
	let rows: Vec<Server> = crate::servers::list_for_sync(&s.db)
		.await
		.unwrap()
		.into_iter()
		.filter(|r| r.is_local)
		.collect();
	assert_eq!(rows.len(), 2, "alice's and bob's local server");
	assert!(rows.iter().any(|r| r.team_id == TeamId(bob)));
	assert_eq!(AgentKey::of(&rows[0]), AgentKey::of(&rows[1]));
	rows
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_two_server_rows_of_one_agent_get_one_pass(db: PgPool) {
	let s = Setup::new(db).await;
	let rows = two_rows_of_one_agent(&s).await;
	let name = "podkit-env-987654";

	// The sweep.
	s.host_has(&[name]).await;
	cleanup::sweep(&s.state).await;
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);
	assert_eq!(
		s.network_lists(),
		2,
		"listed before and after the wait, once"
	);

	// A kick of both rows.
	let before = s.network_lists();
	s.host_has(&[name]).await;
	cleanup::kick(&s.state, rows);
	let end = Instant::now() + Duration::from_secs(5);
	while s.removed().len() < 2 || !s.state.agents.cleaning.lock().unwrap().is_empty() {
		assert!(Instant::now() < end, "the kick never finished");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(
		s.removed().len(),
		2,
		"one removal per kick: {:?}",
		s.removed()
	);
	assert_eq!(s.network_lists() - before, 2);
}

#[test]
fn networks_the_start_sweep_tries_three_times_twenty_seconds_apart() {
	assert_eq!(cleanup::START.attempts, 3);
	assert_eq!(cleanup::START.delay, Duration::from_secs(20));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_the_sweep_tries_again_while_no_agent_answers(db: PgPool) {
	let state = crate::tests::state(db.clone());
	let agent = std::sync::Arc::new(super::FakeAgent::default());
	let s = Setup::on(db, state, agent.clone()).await;
	let name = "podkit-env-987654";
	s.host_has(&[name]).await;
	let retry = Retry {
		attempts: 100,
		delay: Duration::from_millis(20),
	};

	// The agent's socket does not exist yet: the units started together.
	let sweep = tokio::spawn({
		let state = s.state.clone();
		async move { cleanup::sweep_with(&state, AT_ONCE, retry).await }
	});
	tokio::time::sleep(Duration::from_millis(150)).await;
	assert!(
		!sweep.is_finished(),
		"the sweep gave up on the first failure"
	);
	assert!(s.removed().is_empty());
	super::serve_fake_agent(&s.state, &agent);

	tokio::time::timeout(Duration::from_secs(10), sweep)
		.await
		.expect("the sweep never ended")
		.unwrap();
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_the_sweep_gives_up_after_its_attempts(db: PgPool) {
	let state = crate::tests::state(db.clone());
	let agent = std::sync::Arc::new(super::FakeAgent::default());
	let s = Setup::on(db, state, agent).await;
	let retry = Retry {
		attempts: 3,
		delay: Duration::from_millis(1),
	};
	tokio::time::timeout(
		Duration::from_secs(10),
		cleanup::sweep_with(&s.state, AT_ONCE, retry),
	)
	.await
	.expect("a sweep without an agent never ends");
	assert!(s.state.agents.cleaning.lock().unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_deleted_teams_own_local_server_still_gets_its_networks_cleaned(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.app_in("web", s.staging).await;
	s.deploy(app).await;
	sqlx::query("DELETE FROM applications WHERE id = $1")
		.bind(app)
		.execute(&s.db)
		.await
		.unwrap();
	let name = format!("podkit-env-{}", s.staging);
	s.host_has(&[&name]).await;
	let user = UserId(crate::tests::user_id(&s.db, "alice").await);

	crate::teams::service::delete(&s.state, user, TeamId(s.team), "alice")
		.await
		.unwrap();

	assert!(
		crate::servers::find(&s.db, ServerId(s.server))
			.await
			.unwrap()
			.is_none(),
		"the team's local server went with it"
	);
	let end = Instant::now() + Duration::from_secs(5);
	while s.removed().is_empty() && Instant::now() < end {
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);
	assert!(s.agent.host_networks.lock().unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_a_kick_is_ignored_while_a_pass_runs_and_the_claim_ends_with_the_pass(db: PgPool) {
	let s = Setup::new(db).await;
	let server = s.server().await;
	let agent = AgentKey::of(&server);
	let name = "podkit-env-987654";
	s.host_has(&[name]).await;

	// A pass is running: a kick starts no second one.
	s.state
		.agents
		.cleaning
		.lock()
		.unwrap()
		.insert(agent.clone());
	cleanup::kick(&s.state, vec![server.clone()]);
	tokio::time::sleep(Duration::from_millis(300)).await;
	assert!(
		s.removed().is_empty(),
		"the kick ran a pass beside the running one"
	);

	// It ended: the next kick runs, and the server is free again afterwards.
	s.state.agents.cleaning.lock().unwrap().remove(&agent);
	cleanup::kick(&s.state, vec![server]);
	let end = Instant::now() + Duration::from_secs(5);
	while !s.state.agents.cleaning.lock().unwrap().is_empty() || s.removed().is_empty() {
		assert!(Instant::now() < end, "the kick never finished");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(s.removed(), [format!("/v1/networks/{name}")]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn networks_the_hourly_maintenance_runs_the_sweep_without_waiting_for_it(db: PgPool) {
	let s = Setup::new(db).await;
	let name = "podkit-env-987654";
	s.host_has(&[name]).await;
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
	let agent = AgentKey::of(&s.server().await);
	assert!(s.state.agents.cleaning.lock().unwrap().contains(&agent));
}
