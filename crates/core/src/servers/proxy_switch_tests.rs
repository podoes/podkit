//! A proxy switch is not left half done: it outlives the request that asked for it, one runs per
//! agent at a time, and the status sync finishes one that did not end.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;

use super::service::{ProxySwitch, set_ingress_proxy};
use crate::agents::FleetError;
use crate::agents::{AgentPool, Claim};
use crate::error::ServerError;
use crate::ids::{ServerId, TeamId, UserId};
use crate::state::AppState;
use crate::tests::{call, server_id, state, user_with_team};

/// What the agent says when the proxy cannot be set up.
const FAILURE: &str = "ingress setup failed: Permission denied";

/// A host's agent with a proxy container. `POST /v1/ingress/ensure` removes the old proxy and
/// creates the new one, which the fake models as one step that may be held, or made to fail.
#[derive(Clone, Default)]
struct Agent {
	/// The bodies of the ensure calls that reached the end.
	created: Arc<std::sync::Mutex<Vec<Value>>>,
	/// Ensure calls that have started.
	started: Arc<AtomicUsize>,
	running: Arc<AtomicUsize>,
	most_at_once: Arc<AtomicUsize>,
	/// Whether a proxy container exists.
	proxy: Arc<AtomicBool>,
	hold: Arc<AtomicBool>,
	fail: Arc<AtomicBool>,
	/// The agent is still running a setup: a call that asks for `if_idle` is answered `409`.
	busy: Arc<AtomicBool>,
	/// `PUT /v1/ingress/remote-routes` never answers: an edge whose agent is stuck in a pull.
	hang_routes: Arc<AtomicBool>,
	routes_puts: Arc<AtomicUsize>,
	/// The query of each ensure call that reached the agent.
	queries: Arc<std::sync::Mutex<Vec<String>>>,
	entered: Arc<Notify>,
	release: Arc<Notify>,
}

impl Agent {
	fn serve(proxy_present: bool, socket: &std::path::Path) -> Self {
		let agent = Self::default();
		agent.proxy.store(proxy_present, Ordering::SeqCst);
		let (a, b, c) = (agent.clone(), agent.clone(), agent.clone());
		let app = axum::Router::new()
			.route(
				"/v1/health",
				axum::routing::get(|| async {
					axum::Json(json!({
						"version": "0.1.7", "podman_version": "5",
						"features": [proto::FEATURE_DETACHED_PROXY_SWITCH],
					}))
				}),
			)
			.route(
				"/v1/containers",
				axum::routing::get(move || {
					let present = a.proxy.load(Ordering::SeqCst);
					async move {
						axum::Json(if present {
							json!([{
								"id": "abc", "name": proto::TRAEFIK_CONTAINER, "state": "running",
								"exit_code": null, "gave_up": false,
							}])
						} else {
							json!([])
						})
					}
				}),
			)
			.route(
				"/v1/ingress/remote-routes",
				axum::routing::put(move || {
					let agent = c.clone();
					async move {
						agent.routes_puts.fetch_add(1, Ordering::SeqCst);
						if agent.hang_routes.load(Ordering::SeqCst) {
							std::future::pending::<()>().await;
						}
						StatusCode::NO_CONTENT
					}
				}),
			)
			.route(
				"/v1/ingress/ensure",
				axum::routing::post(
					move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
						let agent = b.clone();
						async move {
							let query = uri.query().unwrap_or_default().to_owned();
							agent.queries.lock().unwrap().push(query.clone());
							if query == "if_idle=true" && agent.busy.load(Ordering::SeqCst) {
								return (
									StatusCode::CONFLICT,
									axum::Json(json!({ "error": proto::INGRESS_SETUP_BUSY })),
								)
									.into_response();
							}
							agent.ensure(body).await.into_response()
						}
					},
				),
			);
		let listener = tokio::net::UnixListener::bind(socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		agent
	}

	async fn ensure(&self, body: Value) -> axum::response::Response {
		self.started.fetch_add(1, Ordering::SeqCst);
		let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
		self.most_at_once.fetch_max(now, Ordering::SeqCst);
		// The old proxy is gone from here until the new one is created below.
		self.proxy.store(false, Ordering::SeqCst);
		if self.hold.load(Ordering::SeqCst) {
			self.entered.notify_one();
			self.release.notified().await;
		}
		let failed = self.fail.load(Ordering::SeqCst);
		if !failed {
			self.created.lock().unwrap().push(body);
			self.proxy.store(true, Ordering::SeqCst);
		}
		self.running.fetch_sub(1, Ordering::SeqCst);
		if failed {
			// What the real agent answers (`ApiError::podman`).
			(
				StatusCode::INTERNAL_SERVER_ERROR,
				axum::Json(json!({ "error": FAILURE })),
			)
				.into_response()
		} else {
			StatusCode::NO_CONTENT.into_response()
		}
	}

	fn created(&self) -> Vec<String> {
		self.created
			.lock()
			.unwrap()
			.iter()
			.map(|b| b["proxy"].as_str().unwrap_or("traefik").to_owned())
			.collect()
	}
}

struct World {
	s: AppState,
	user: UserId,
	team: TeamId,
	server: ServerId,
	agent: Agent,
	token: String,
}

impl World {
	async fn new(db: PgPool, proxy_present: bool) -> Self {
		let s = state(db.clone());
		let app = crate::routes::routes(s.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let server = server_id(&db, team).await;
		let user = UserId(crate::tests::user_id(&db, "alice").await);
		let agent = Agent::serve(proxy_present, &s.config.local_agent_socket);
		Self {
			s,
			user,
			team: TeamId(team),
			server: ServerId(server),
			agent,
			token,
		}
	}

	fn switch(
		&self,
		proxy: proto::Proxy,
	) -> impl Future<Output = crate::error::AppResult<ProxySwitch>> + use<> {
		let (s, user, team, server) = (self.s.clone(), self.user, self.team, self.server);
		async move { set_ingress_proxy(&s, user, team, server, Some(proxy)).await }
	}

	async fn pending(&self) -> bool {
		super::proxy_pending(&self.s.db, self.server).await.unwrap()
	}

	async fn stored(&self) -> Option<String> {
		sqlx::query_scalar("SELECT ingress_proxy FROM servers WHERE id = $1")
			.bind(self.server)
			.fetch_one(&self.s.db)
			.await
			.unwrap()
	}

	/// The control plane after a restart: the same database and agent, none of the memory.
	/// One status sync after the attempt of the last one has let go of the server. The retry runs on
	/// its own task and keeps the server's claim a moment after it records its failure; a sweep
	/// that meets the claim does nothing, so a test that sweeps on the record alone can wait for an
	/// attempt that was never made.
	async fn sweep_when_idle(&self) {
		let server = super::find(&self.s.db, self.server).await.unwrap().unwrap();
		until("the last attempt to let go of the server", || async {
			Claim::new(&self.s, |a| &a.switching, &server).is_some()
		})
		.await;
		super::sync::sweep(&self.s).await;
	}

	fn restarted(&self) -> AppState {
		let mut s = self.s.clone();
		s.agents = Arc::new(AgentPool::new(self.s.config.local_agent_socket.clone()));
		s
	}
}

/// Waits for `ready`, which is the end of a task the test does not hold.
async fn until<F: Future<Output = bool>>(what: &str, mut ready: impl FnMut() -> F) {
	for _ in 0..200 {
		if ready().await {
			return;
		}
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	panic!("timed out waiting for {what}");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_switch_whose_request_is_dropped_after_the_old_proxy_went_still_creates_the_new_one(
	db: PgPool,
) {
	let w = World::new(db, true).await;
	w.agent.hold.store(true, Ordering::SeqCst);

	let request = tokio::spawn(w.switch(proto::Proxy::Podgate));
	w.agent.entered.notified().await;
	assert!(
		!w.agent.proxy.load(Ordering::SeqCst),
		"the old proxy is gone"
	);
	assert!(w.pending().await);
	// The client of a dashboard behind the old proxy goes away with it.
	request.abort();
	let _ = request.await;
	w.agent.release.notify_one();

	until("the new proxy", || async {
		w.agent.proxy.load(Ordering::SeqCst)
	})
	.await;
	until("the mark to clear", || async { !w.pending().await }).await;
	assert_eq!(w.agent.created(), ["podgate"]);
	assert_eq!(w.stored().await.as_deref(), Some("podgate"));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_sync_finishes_a_server_stuck_without_a_proxy_and_leaves_a_healthy_one_alone(
	db: PgPool,
) {
	let w = World::new(db, false).await;
	// A healthy server: nothing marked, nothing to do.
	super::sync::sweep(&w.s).await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(w.agent.started.load(Ordering::SeqCst), 0);
	assert!(
		!w.agent.proxy.load(Ordering::SeqCst),
		"a sweep does not start a proxy by itself"
	);

	// A switch that stopped after it stored the choice: marked, and no proxy runs.
	super::set_ingress_proxy(&w.s.db, w.server, Some(proto::Proxy::Podgate), true)
		.await
		.unwrap();
	super::sync::sweep(&w.s).await;
	until("the mark to clear", || async { !w.pending().await }).await;
	assert_eq!(w.agent.created(), ["podgate"]);
	assert!(w.agent.proxy.load(Ordering::SeqCst));

	// Done once: the next sweep asks nothing of the agent.
	super::sync::sweep(&w.s).await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(w.agent.started.load(Ordering::SeqCst), 1);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn overlapping_switches_of_one_server_do_not_interleave(db: PgPool) {
	let w = World::new(db, true).await;
	w.agent.hold.store(true, Ordering::SeqCst);

	let first = tokio::spawn(w.switch(proto::Proxy::Podgate));
	w.agent.entered.notified().await;

	// Another request, and the status sync, while the first one holds the host.
	let second = w.switch(proto::Proxy::Traefik).await;
	assert!(
		matches!(&second, Err(ServerError::Conflict(m)) if m
			== "A proxy switch is already running on this host. Servers that share a host share its proxy."),
		"{second:?}"
	);
	super::sync::sweep(&w.s).await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(w.agent.started.load(Ordering::SeqCst), 1);
	assert_eq!(
		w.stored().await.as_deref(),
		Some("podgate"),
		"the refused request changed nothing"
	);

	w.agent.release.notify_one();
	assert_eq!(first.await.unwrap().unwrap(), ProxySwitch::Switched);
	assert_eq!(w.agent.most_at_once.load(Ordering::SeqCst), 1);
	assert_eq!(w.agent.created(), ["podgate"]);

	// The claim is gone with the switch: the next one runs.
	w.agent.hold.store(false, Ordering::SeqCst);
	assert_eq!(
		w.switch(proto::Proxy::Traefik).await.unwrap(),
		ProxySwitch::Switched
	);
	assert_eq!(w.agent.created(), ["podgate", "traefik"]);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_sync_does_not_queue_a_setup_behind_one_the_agent_is_still_running(db: PgPool) {
	let w = World::new(db, false).await;
	super::set_ingress_proxy(&w.s.db, w.server, Some(proto::Proxy::Podgate), true)
		.await
		.unwrap();
	w.agent.busy.store(true, Ordering::SeqCst);

	super::sync::sweep(&w.s).await;
	until("the sweep to ask", || async {
		!w.agent.queries.lock().unwrap().is_empty()
	})
	.await;
	until("the sweep to end", || async {
		w.s.agents.switching.lock().unwrap().is_empty()
	})
	.await;
	assert_eq!(*w.agent.queries.lock().unwrap(), ["if_idle=true"]);
	assert_eq!(
		w.agent.started.load(Ordering::SeqCst),
		0,
		"the busy agent was not asked to start another setup"
	);
	assert!(w.pending().await, "the mark stays until a setup ends");

	// The setup ended: the next sweep does its work.
	w.agent.busy.store(false, Ordering::SeqCst);
	super::sync::sweep(&w.s).await;
	until("the mark to clear", || async { !w.pending().await }).await;
	assert_eq!(w.agent.created(), ["podgate"]);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_requested_switch_does_not_ask_for_if_idle(db: PgPool) {
	let w = World::new(db, true).await;
	w.agent.busy.store(true, Ordering::SeqCst);
	assert_eq!(
		w.switch(proto::Proxy::Podgate).await.unwrap(),
		ProxySwitch::Switched
	);
	assert_eq!(
		*w.agent.queries.lock().unwrap(),
		[""],
		"a person's switch waits its turn instead of being skipped"
	);
}

/// An edge whose agent sits in a first-time pull must cost the status sync one ordinary
/// agent timeout (30 s, here 10), not the 11 minutes a person's switch may wait: the sweep runs the edges
/// one after the other and then the failover sweep, so everything behind it waits too.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_stuck_edge_agent_costs_the_status_sync_one_ordinary_timeout(db: PgPool) {
	let w = World::new(db, true).await;
	w.agent.hang_routes.store(true, Ordering::SeqCst);
	sqlx::query("UPDATE servers SET remote_routes_pushed = TRUE WHERE id = $1")
		.bind(w.server)
		.execute(&w.s.db)
		.await
		.unwrap();

	let started = std::time::Instant::now();
	// The failover sweep is the last thing `sweep` awaits, after the edge sweep.
	tokio::time::timeout(Duration::from_secs(45), super::sync::sweep(&w.s))
		.await
		.expect("the sweep, and the failover sweep after it, finished within 45 s");
	assert_eq!(
		w.agent.routes_puts.load(Ordering::SeqCst),
		1,
		"the edge was asked, and the sweep stopped waiting for it"
	);
	assert!(
		started.elapsed() >= Duration::from_secs(8),
		"{:?}",
		started.elapsed()
	);
}

#[test]
fn only_an_answered_health_check_without_the_feature_earns_the_attached_switch_warning() {
	let health = |features: &[&str]| proto::Health {
		version: "0.1.6".to_owned(),
		podman_version: "5".to_owned(),
		features: features.iter().map(|f| (*f).to_owned()).collect(),
		rootless: None,
		egress: None,
		runtimes: Vec::new(),
		default_runtime: None,
		unfiltered_routes: Vec::new(),
	};
	assert!(super::service::attached_switch(&Ok(health(&["tunnel"]))));
	assert!(!super::service::attached_switch(&Ok(health(&[
		proto::FEATURE_DETACHED_PROXY_SWITCH
	]))));
	assert!(
		!super::service::attached_switch(&Err(FleetError::Unavailable)),
		"an agent that did not answer says nothing about its features"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_restarted_control_plane_finishes_the_switch_it_left_marked(db: PgPool) {
	let w = World::new(db, true).await;
	// The agent fails halfway: the old proxy is gone, the new one is not there.
	w.agent.fail.store(true, Ordering::SeqCst);
	assert_eq!(
		w.switch(proto::Proxy::Podgate).await.unwrap(),
		ProxySwitch::Switching
	);
	assert!(w.pending().await);
	assert!(!w.agent.proxy.load(Ordering::SeqCst));

	// The host comes back and the control plane starts again: its first sweep finishes it.
	w.agent.fail.store(false, Ordering::SeqCst);
	let restarted = w.restarted();
	super::sync::sweep(&restarted).await;
	until("the mark to clear", || async { !w.pending().await }).await;
	assert_eq!(w.agent.created(), ["podgate"]);
	assert!(w.agent.proxy.load(Ordering::SeqCst));
	assert_eq!(w.stored().await.as_deref(), Some("podgate"));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_api_answers_202_while_a_switch_has_not_ended_and_200_once_it_has(db: PgPool) {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (token, team) = user_with_team(&app, "alice").await;
	let server = server_id(&db, team).await;
	let agent = Agent::serve(true, &s.config.local_agent_socket);
	let path = format!("/api/v1/teams/{team}/servers/{server}/proxy");

	agent.fail.store(true, Ordering::SeqCst);
	let (status, body) = call(
		&app,
		"PUT",
		&path,
		Some(&token),
		Some(json!({ "proxy": "podgate" })),
	)
	.await;
	assert_eq!(status, StatusCode::ACCEPTED, "{body}");
	let failed_at = body["failed_at"].as_str().unwrap();
	assert!(
		time::OffsetDateTime::parse(failed_at, &time::format_description::well_known::Rfc3339)
			.is_ok(),
		"{failed_at}"
	);
	assert_eq!(
		(&body["error"], &body["switching"], &body["gave_up"]),
		(&json!(FAILURE), &json!(true), &Value::Null)
	);

	agent.fail.store(false, Ordering::SeqCst);
	let (status, body) = call(
		&app,
		"PUT",
		&path,
		Some(&token),
		Some(json!({ "proxy": "podgate" })),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		body,
		json!({ "proxy": "podgate", "switched": true, "switching": false })
	);
	assert_eq!(agent.created(), ["podgate"]);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_switch_that_fails_keeps_the_reason_and_the_sync_stops_after_the_last_allowed_failure(
	db: PgPool,
) {
	let w = World::new(db, true).await;
	w.agent.fail.store(true, Ordering::SeqCst);
	assert_eq!(
		w.switch(proto::Proxy::Podgate).await.unwrap(),
		ProxySwitch::Switching
	);
	let state = super::proxy_switch(&w.s.db, w.server)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(state.failures, 1);
	assert!(state.failed_at.is_some());
	assert_eq!(state.error.as_deref(), Some(FAILURE));

	// The checks after it record the next failures in a row, up to the last one allowed.
	let last = usize::try_from(super::MAX_PROXY_FAILURES).unwrap();
	for attempts in 2..=last {
		w.sweep_when_idle().await;
		until("the sync's attempt", || async {
			w.agent.started.load(Ordering::SeqCst) == attempts
		})
		.await;
		until("its failure to be recorded", || async {
			super::proxy_switch(&w.s.db, w.server)
				.await
				.unwrap()
				.unwrap()
				.failures
				== i32::try_from(attempts).unwrap()
		})
		.await;
		let state = super::proxy_switch(&w.s.db, w.server)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(
			state.gave_up(),
			attempts == last,
			"{} failures",
			state.failures
		);
	}

	// The server list says it, with the agent's own words.
	let app = crate::routes::routes(w.s.clone()).await.unwrap();
	let (status, list) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{}/servers", w.team),
		Some(&w.token),
		None,
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{list}");
	assert_eq!(list[0]["proxy_switch"]["error"], FAILURE);
	assert_eq!(
		list[0]["proxy_switch"]["failures"],
		super::MAX_PROXY_FAILURES
	);
	assert_eq!(list[0]["proxy_switch"]["gave_up"], true);

	// It does not try again, though the agent would answer now.
	w.agent.fail.store(false, Ordering::SeqCst);
	w.sweep_when_idle().await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(w.agent.started.load(Ordering::SeqCst), last);
	assert!(
		w.pending().await,
		"the switch stays marked, with its reason"
	);

	// Choosing again does: the count starts over and the switch ends.
	assert_eq!(
		w.switch(proto::Proxy::Podgate).await.unwrap(),
		ProxySwitch::Switched
	);
	assert!(
		super::proxy_switch(&w.s.db, w.server)
			.await
			.unwrap()
			.is_none()
	);
	let (error, failures): (Option<String>, i32) = sqlx::query_as(
		"SELECT ingress_proxy_error, ingress_proxy_failures FROM servers WHERE id = $1",
	)
	.bind(w.server)
	.fetch_one(&w.s.db)
	.await
	.unwrap();
	assert_eq!((error, failures), (None, 0));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_attempt_is_recorded_on_every_server_row_of_the_host(db: PgPool) {
	let w = World::new(db.clone(), true).await;
	// Another team has its own row for this same machine.
	let app = crate::routes::routes(w.s.clone()).await.unwrap();
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob = server_id(&db, bob_team).await;
	super::set_ingress_proxy(&db, w.server, Some(proto::Proxy::Podgate), true)
		.await
		.unwrap();

	super::record_proxy_failure(&db, w.server, FAILURE)
		.await
		.unwrap();

	for server in [w.server.0, bob] {
		let (error, failures, pending): (Option<String>, i32, bool) = sqlx::query_as(
			"SELECT ingress_proxy_error, ingress_proxy_failures, ingress_proxy_pending
			FROM servers WHERE id = $1",
		)
		.bind(server)
		.fetch_one(&db)
		.await
		.unwrap();
		assert_eq!(
			(error.as_deref(), failures, pending),
			(Some(FAILURE), 1, true),
			"server {server}"
		);
	}
}
