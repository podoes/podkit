//! The state machine against the database: a clock that moves by hand, the audit log, the
//! guard, the alert and the settings.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use super::health::{self, Change, Probed, State};
use crate::error::ServerError;
use crate::ids::{ServerId, TeamId, UserId};
use crate::state::AppState;
use crate::tests::{call, seed_key, server_id, state, user_id, user_with_team};

struct World {
	state: AppState,
	app: axum::Router,
	token: String,
	user: UserId,
	team: TeamId,
	/// The team's own server.
	local: ServerId,
	t0: OffsetDateTime,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		Self {
			local: ServerId(server_id(&db, team).await),
			user: UserId(user_id(&db, "alice").await),
			team: TeamId(team),
			t0: OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
			state,
			app,
			token,
		}
	}

	/// A remote server of `team` that answered once at `seen`.
	async fn remote(
		&self,
		team: TeamId,
		name: &str,
		state: Option<State>,
		seen: OffsetDateTime,
	) -> ServerId {
		let id = ServerId(crypto::generate_id());
		let key = seed_key(&self.state.db, team.0, &format!("{name} key")).await;
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
				is_local, status, agent_version, health, health_since, last_seen_at)
			VALUES ($1, $2, $3, '203.0.113.7', 'root', $4, '/run/podman.sock', FALSE, 'active', '0.0.9', $5, $6, $6)",
		)
		.bind(id)
		.bind(team)
		.bind(name)
		.bind(key)
		.bind(state.map(State::as_str))
		.bind(seen)
		.execute(&self.state.db)
		.await
		.unwrap();
		id
	}

	fn probed(&self, server: ServerId, reached: bool) -> Probed {
		Probed {
			server,
			team: self.team,
			name: format!("server-{}", server.0 % 1000),
			reached,
		}
	}

	async fn record(&self, checks: &[Probed], at: OffsetDateTime) -> Vec<Change> {
		health::record(&self.state, checks, at).await
	}

	async fn availability(&self, id: ServerId) -> health::Availability {
		health::get(&self.state.db, id).await.unwrap().unwrap()
	}

	/// How many alerts about servers out of reach together the team has had.
	async fn alerts(&self) -> i64 {
		sqlx::query_scalar(
			"SELECT COALESCE(SUM(count), 0)::BIGINT FROM notification_events WHERE kind = 'server_health_held'",
		)
		.fetch_one(&self.state.db)
		.await
		.unwrap()
	}
}

fn at(w: &World, seconds: i64) -> OffsetDateTime {
	w.t0 + Duration::seconds(seconds)
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_a_server_goes_suspect_then_down_then_recovers_and_every_step_is_audited(
	db: PgPool,
) {
	let w = World::new(db).await;
	let id = w.local;
	let up = || [w.probed(id, true)];
	let miss = || [w.probed(id, false)];
	let step = |from, to| {
		vec![Change {
			server: id,
			from,
			to,
		}]
	};

	assert_eq!(w.record(&up(), at(&w, 0)).await, step(None, State::Healthy));
	assert_eq!(
		w.record(&up(), at(&w, 30)).await,
		vec![],
		"no change, no row"
	);
	assert_eq!(
		w.record(&miss(), at(&w, 60)).await,
		step(Some(State::Healthy), State::Suspect)
	);
	assert_eq!(
		w.record(&miss(), at(&w, 200)).await,
		vec![],
		"170 s of silence is under the grace"
	);
	assert_eq!(w.availability(id).await.state, Some(State::Suspect));
	// 180 s counted from the last answer at +30 s.
	assert_eq!(w.record(&miss(), at(&w, 209)).await, vec![]);
	assert_eq!(
		w.record(&miss(), at(&w, 210)).await,
		step(Some(State::Suspect), State::Down)
	);
	assert_eq!(
		w.record(&up(), at(&w, 300)).await,
		step(Some(State::Down), State::Recovering)
	);
	assert_eq!(
		w.record(&up(), at(&w, 330)).await,
		step(Some(State::Recovering), State::Healthy)
	);

	let after = w.availability(id).await;
	assert_eq!(after.state, Some(State::Healthy));
	assert_eq!(after.since, Some(at(&w, 330)));
	assert_eq!(after.last_seen_at, Some(at(&w, 330)));

	let history = health::history(&w.state.db, w.team, id, 10).await.unwrap();
	let seen: Vec<(&str, &str)> = history
		.iter()
		.map(|t| (t.from.as_str(), t.to.as_str()))
		.collect();
	assert_eq!(
		seen,
		[
			("recovering", "healthy"),
			("down", "recovering"),
			("suspect", "down"),
			("healthy", "suspect"),
			("unknown", "healthy"),
		]
	);
	let actors: Vec<String> = sqlx::query_scalar(
		"SELECT DISTINCT actor_kind FROM audit_events WHERE action = 'server.health'",
	)
	.fetch_all(&w.state.db)
	.await
	.unwrap();
	assert_eq!(actors, ["system"]);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_a_recovering_server_that_misses_again_is_down_at_once(db: PgPool) {
	let w = World::new(db).await;
	let id = w
		.remote(w.team, "node-2", Some(State::Down), at(&w, -3600))
		.await;
	assert_eq!(
		w.record(&[w.probed(id, true)], at(&w, 0)).await,
		vec![Change {
			server: id,
			from: Some(State::Down),
			to: State::Recovering
		}]
	);
	assert_eq!(
		w.record(&[w.probed(id, false)], at(&w, 30)).await,
		vec![Change {
			server: id,
			from: Some(State::Recovering),
			to: State::Down
		}]
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_a_server_that_never_answered_has_no_state(db: PgPool) {
	let w = World::new(db).await;
	let id = w.local;
	assert_eq!(w.record(&[w.probed(id, false)], at(&w, 0)).await, vec![]);
	assert_eq!(w.availability(id).await.state, None);
	assert_eq!(
		health::history(&w.state.db, w.team, id, 5).await.unwrap(),
		vec![]
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_three_of_four_missing_at_once_marks_no_one_down_and_alerts_once(db: PgPool) {
	let w = World::new(db).await;
	let old = at(&w, -3600);
	let a = w.remote(w.team, "a", Some(State::Suspect), old).await;
	let b = w.remote(w.team, "b", Some(State::Suspect), old).await;
	let c = w.remote(w.team, "c", Some(State::Suspect), old).await;
	let d = w
		.remote(w.team, "d", Some(State::Healthy), at(&w, -10))
		.await;
	let sweep = |reached_d: bool| {
		vec![
			w.probed(a, false),
			w.probed(b, false),
			w.probed(c, false),
			w.probed(d, reached_d),
		]
	};

	// a, b and c have been silent for an hour: past any grace, but 3 of 4 is a fault of ours.
	assert_eq!(w.record(&sweep(true), at(&w, 0)).await, vec![]);
	for id in [a, b, c] {
		let held = w.availability(id).await;
		assert_eq!(held.state, Some(State::Suspect));
		assert_eq!(held.held_since, Some(at(&w, 0)));
	}
	assert_eq!(w.alerts().await, 1);
	assert_eq!(
		w.record(&sweep(true), at(&w, 30)).await,
		vec![],
		"still held"
	);
	assert_eq!(w.alerts().await, 1, "one alert, not one per sweep");
	assert_eq!(w.availability(a).await.held_since, Some(at(&w, 0)));

	// d now misses too: 4 of 4, and d only goes suspect.
	let changes = w.record(&sweep(false), at(&w, 60)).await;
	assert_eq!(
		changes,
		vec![Change {
			server: d,
			from: Some(State::Healthy),
			to: State::Suspect
		}]
	);

	// Two of the four answer: the rest are a real outage and go down, and the hold ends.
	let two_out = [
		w.probed(a, false),
		w.probed(b, false),
		w.probed(c, true),
		w.probed(d, true),
	];
	let mut changes = w.record(&two_out, at(&w, 90)).await;
	changes.sort_by_key(|c| c.server.0);
	let mut expected = vec![
		Change {
			server: a,
			from: Some(State::Suspect),
			to: State::Down,
		},
		Change {
			server: b,
			from: Some(State::Suspect),
			to: State::Down,
		},
		Change {
			server: c,
			from: Some(State::Suspect),
			to: State::Healthy,
		},
		Change {
			server: d,
			from: Some(State::Suspect),
			to: State::Healthy,
		},
	];
	expected.sort_by_key(|c| c.server.0);
	assert_eq!(changes, expected);
	assert_eq!(w.availability(a).await.held_since, None);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_a_lone_server_has_nobody_to_compare_with_and_goes_down(db: PgPool) {
	let w = World::new(db).await;
	let id = w.local;
	w.record(&[w.probed(id, true)], at(&w, 0)).await;
	w.record(&[w.probed(id, false)], at(&w, 30)).await;
	let down = w.record(&[w.probed(id, false)], at(&w, 181)).await;
	assert_eq!(
		down,
		vec![Change {
			server: id,
			from: Some(State::Suspect),
			to: State::Down
		}]
	);
	assert_eq!(w.alerts().await, 0);
}

/// What the migration leaves for a server that was unreachable: suspect since the upgrade,
/// with no last answer to count the grace window from.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_a_suspect_server_with_no_last_answer_counts_from_when_it_became_suspect(
	db: PgPool,
) {
	let w = World::new(db).await;
	let id = w
		.remote(w.team, "node-2", Some(State::Suspect), at(&w, 0))
		.await;
	sqlx::query("UPDATE servers SET last_seen_at = NULL WHERE id = $1")
		.bind(id)
		.execute(&w.state.db)
		.await
		.unwrap();
	assert_eq!(w.record(&[w.probed(id, false)], at(&w, 179)).await, vec![]);
	assert_eq!(
		w.record(&[w.probed(id, false)], at(&w, 180)).await,
		vec![Change {
			server: id,
			from: Some(State::Suspect),
			to: State::Down
		}]
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_the_grace_window_is_per_server(db: PgPool) {
	let w = World::new(db).await;
	let id = w.local;
	health::save_settings(&w.state.db, id, None, 600)
		.await
		.unwrap();
	w.record(&[w.probed(id, true)], at(&w, 0)).await;
	w.record(&[w.probed(id, false)], at(&w, 30)).await;
	assert_eq!(w.record(&[w.probed(id, false)], at(&w, 599)).await, vec![]);
	assert_eq!(w.availability(id).await.state, Some(State::Suspect));
	assert_eq!(w.record(&[w.probed(id, false)], at(&w, 600)).await.len(), 1);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_settings_are_validated_audited_and_private_to_the_team(db: PgPool) {
	let w = World::new(db).await;
	let save = |address: Option<&'static str>, grace: Option<i32>| {
		let (state, user, team, id) = (w.state.clone(), w.user, w.team, w.local);
		async move { super::service::set_availability(&state, user, team, id, address, grace).await }
	};

	let saved = save(Some(" 10.0.0.12 "), Some(300)).await.unwrap();
	assert_eq!(saved.private_address, Some("10.0.0.12".parse().unwrap()));
	assert_eq!(saved.grace_s, 300);
	// A value left out is kept.
	let kept = save(None, Some(120)).await.unwrap();
	assert_eq!(kept.private_address, Some("10.0.0.12".parse().unwrap()));
	assert_eq!(kept.grace_s, 120);
	assert_eq!(save(Some(""), None).await.unwrap().private_address, None);

	for bad in ["node-2.lan", "0.0.0.0", "10.0.0.0/24"] {
		assert!(
			matches!(save(Some(bad), None).await, Err(ServerError::Validation(_))),
			"{bad}"
		);
	}
	for bad in [0, 59, 1801] {
		assert!(
			matches!(save(None, Some(bad)).await, Err(ServerError::Validation(_))),
			"{bad}"
		);
	}
	assert_eq!(
		w.availability(w.local).await.grace_s,
		120,
		"a refusal changes nothing"
	);

	let audited: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE action = 'server.availability' AND target_id = $1",
	)
	.bind(w.local)
	.fetch_one(&w.state.db)
	.await
	.unwrap();
	assert_eq!(
		audited, 3,
		"the three that were saved, and none of the refusals"
	);

	// Another team's member gets a 404, and the address of one team can be used by another.
	let (_, bob_team) = user_with_team(&w.app, "bob").await;
	let bob_server = ServerId(server_id(&w.state.db, bob_team).await);
	let bob = UserId(user_id(&w.state.db, "bob").await);
	let theirs =
		super::service::set_availability(&w.state, bob, w.team, w.local, Some("10.9.9.9"), None)
			.await;
	assert!(matches!(theirs, Err(ServerError::NotFound)), "{theirs:?}");
	save(Some("10.0.0.12"), None).await.unwrap();
	super::service::set_availability(
		&w.state,
		bob,
		TeamId(bob_team),
		bob_server,
		Some("10.0.0.12"),
		None,
	)
	.await
	.unwrap();

	// Two servers of one team cannot share an address.
	let second = w.remote(w.team, "node-2", None, at(&w, 0)).await;
	let clash =
		super::service::set_availability(&w.state, w.user, w.team, second, Some("10.0.0.12"), None)
			.await;
	assert!(matches!(clash, Err(ServerError::Conflict(_))), "{clash:?}");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_the_api_returns_the_state_and_changes_the_settings(db: PgPool) {
	let w = World::new(db).await;
	w.record(&[w.probed(w.local, true)], at(&w, 0)).await;
	let base = format!("/api/v1/teams/{}/servers", w.team.0);
	let t = Some(w.token.as_str());

	let (s, put) = call(
		&w.app,
		"PUT",
		&format!("{base}/{}/availability", w.local.0),
		t,
		Some(json!({ "private_address": "192.168.1.20", "failover_grace_s": 240 })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{put}");
	assert_eq!(put["private_address"], "192.168.1.20");

	let (s, list) = call(&w.app, "GET", &base, t, None).await;
	assert_eq!(s, StatusCode::OK);
	let server = &list[0];
	assert_eq!(server["health"], "healthy", "{server}");
	assert_eq!(server["failover_grace_s"], 240);
	assert_eq!(server["private_address"], "192.168.1.20");
	assert!(server["last_seen_at"].is_string() && server["health_since"].is_string());

	let (s, bad) = call(
		&w.app,
		"PUT",
		&format!("{base}/{}/availability", w.local.0),
		t,
		Some(json!({ "private_address": "node.example" })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
}

/// An agent that answers `/v1/health` and nothing else, listening on `socket`.
fn answer_health(socket: &std::path::Path) {
	let app = axum::Router::new().route(
		"/v1/health",
		axum::routing::get(|| async {
			axum::Json(json!({ "version": "0.0.9", "podman_version": "5" }))
		}),
	);
	let listener = tokio::net::UnixListener::bind(socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn health_the_sweep_asks_every_agent_then_records_and_keeps_the_status_as_before(db: PgPool) {
	let w = World::new(db).await;
	answer_health(&w.state.config.local_agent_socket);
	let remote = w
		.remote(
			w.team,
			"node-2",
			Some(State::Healthy),
			OffsetDateTime::now_utc(),
		)
		.await;
	let socket = tempfile::tempdir().unwrap().keep().join("agent.sock");
	w.state.agents.route_to(remote, socket.clone());
	let status = |id| {
		let db = w.state.db.clone();
		async move { super::find(&db, id).await.unwrap().unwrap().status }
	};

	// The remote agent is not up: it is suspect and unreachable, the local one is healthy.
	super::sync::sweep(&w.state).await;
	assert_eq!(w.availability(w.local).await.state, Some(State::Healthy));
	assert_eq!(w.availability(remote).await.state, Some(State::Suspect));
	assert_eq!(status(w.local).await, super::ServerStatus::Active);
	assert_eq!(status(remote).await, super::ServerStatus::Unreachable);

	// It comes up: healthy and active again, with both changes in its history.
	answer_health(&socket);
	super::sync::sweep(&w.state).await;
	assert_eq!(w.availability(remote).await.state, Some(State::Healthy));
	assert_eq!(status(remote).await, super::ServerStatus::Active);
	let history = health::history(&w.state.db, w.team, remote, 5)
		.await
		.unwrap();
	let seen: Vec<(&str, &str)> = history
		.iter()
		.map(|t| (t.from.as_str(), t.to.as_str()))
		.collect();
	assert_eq!(seen, [("suspect", "healthy"), ("healthy", "suspect")]);
}
