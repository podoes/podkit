//! A proxy switch is not left half done: it outlives the request that asked for it, one runs per
//! agent at a time, and the status sync finishes one that did not end.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;

use super::service::{ProxySwitch, set_ingress_proxy};
use crate::agents::AgentPool;
use crate::error::ServerError;
use crate::ids::{ServerId, TeamId, UserId};
use crate::state::AppState;
use crate::tests::{call, server_id, state, user_with_team};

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
	entered: Arc<Notify>,
	release: Arc<Notify>,
}

impl Agent {
	fn serve(proxy_present: bool, socket: &std::path::Path) -> Self {
		let agent = Self::default();
		agent.proxy.store(proxy_present, Ordering::SeqCst);
		let (a, b) = (agent.clone(), agent.clone());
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
				"/v1/ingress/ensure",
				axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
					let agent = b.clone();
					async move { agent.ensure(body).await }
				}),
			);
		let listener = tokio::net::UnixListener::bind(socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		agent
	}

	async fn ensure(&self, body: Value) -> StatusCode {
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
			StatusCode::INTERNAL_SERVER_ERROR
		} else {
			StatusCode::NO_CONTENT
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
}

impl World {
	async fn new(db: PgPool, proxy_present: bool) -> Self {
		let s = state(db.clone());
		let app = crate::routes::routes(s.clone()).await.unwrap();
		let (_, team) = user_with_team(&app, "alice").await;
		let server = server_id(&db, team).await;
		let user = UserId(crate::tests::user_id(&db, "alice").await);
		let agent = Agent::serve(proxy_present, &s.config.local_agent_socket);
		Self {
			s,
			user,
			team: TeamId(team),
			server: ServerId(server),
			agent,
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
		matches!(second, Err(ServerError::Conflict(_))),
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
	assert_eq!(
		body,
		json!({ "proxy": "podgate", "switched": false, "switching": true })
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
