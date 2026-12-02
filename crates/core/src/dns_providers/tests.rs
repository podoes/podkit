//! Providers, the one call that carries their secret, and the ingress that must not.
//!
//! `cargo test -p podkit-core -- dns_providers::tests`

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use proto::{DnsConfig, DnsHeld, Health};
use serde_json::Value;
use sqlx::PgPool;

use super::for_server;
use super::service::{self, Input};
use crate::error::ServerError;
use crate::ids::{DnsProviderId, ServerId, TeamId, UserId};
use crate::servers;
use crate::state::AppState;
use crate::tests::{server_id, state, user_id, user_with_team};

const TSIG: &str = "c2VjcmV0LXRzaWctdmFsdWU=";

#[derive(Default)]
struct Agent {
	puts: Mutex<Vec<Value>>,
	deletes: Mutex<Vec<i64>>,
	/// What `GET /v1/dns-providers` answers.
	held: Mutex<Vec<DnsHeld>>,
}

/// An agent on the local socket that keeps what it is sent. `features` is what it says it can do.
fn fake_agent(state: &AppState, features: &[&str]) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	let health = Health {
		version: "0.1.0".to_owned(),
		podman_version: "6.0.0".to_owned(),
		features: features.iter().map(|f| (*f).to_owned()).collect(),
		rootless: None,
	};
	let (puts, deletes, held) = (agent.clone(), agent.clone(), agent.clone());
	let app = Router::new()
		.route("/v1/health", get(move || async move { Json(health) }))
		.route(
			"/v1/dns-providers",
			get(move || async move { Json(held.held.lock().unwrap().clone()) }),
		)
		.route(
			"/v1/dns-providers/{id}",
			put(move |Path(_): Path<i64>, body: Bytes| async move {
				puts.puts
					.lock()
					.unwrap()
					.push(serde_json::from_slice(&body).unwrap());
				StatusCode::NO_CONTENT
			})
			.delete(move |Path(id): Path<i64>| async move {
				deletes.deletes.lock().unwrap().push(id);
				StatusCode::NO_CONTENT
			}),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	agent
}

struct Rig {
	s: AppState,
	agent: Arc<Agent>,
	user: UserId,
	team: TeamId,
	server: ServerId,
}

async fn rig(db: PgPool) -> Rig {
	let s = state(db.clone());
	let agent = fake_agent(&s, &[proto::FEATURE_DNS_PROVIDERS]);
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, "alice").await;
	Rig {
		agent,
		user: UserId(user_id(&db, "alice").await),
		team: TeamId(team),
		server: ServerId(server_id(&db, team).await),
		s,
	}
}

fn rfc2136(name: &str, secret: Option<&str>) -> Input {
	Input {
		name: name.to_owned(),
		zones: vec!["Example.com.".to_owned()],
		config: DnsConfig::Rfc2136 {
			server: "ns.example.com:53".to_owned(),
			key_name: "acme.".to_owned(),
			algorithm: "hmac-sha256".to_owned(),
		},
		secret: secret.map(str::to_owned),
	}
}

fn webhook(name: &str, secret: Option<&str>) -> Input {
	Input {
		name: name.to_owned(),
		zones: vec!["example.org".to_owned()],
		config: DnsConfig::Webhook {
			url: "https://dns.example.org/hook".to_owned(),
		},
		secret: secret.map(str::to_owned),
	}
}

async fn local(db: &PgPool, id: ServerId) -> servers::Server {
	servers::find(db, id).await.unwrap().unwrap()
}

/// The ingress a deploy to `server` would carry once a domain names its providers: what
/// `for_server` serves, as resolvers.
async fn ingress_with(r: &Rig, db: &PgPool, server: ServerId) -> proto::Ingress {
	let mut ingress = r.s.config.ingress();
	ingress.dns = for_server(db, &local(db, server).await)
		.await
		.unwrap()
		.iter()
		.map(super::DnsProvider::resolver)
		.collect();
	ingress
}

#[sqlx::test]
async fn the_secret_goes_to_the_agent_once_and_never_into_the_ingress(db: PgPool) {
	let r = rig(db.clone()).await;
	let saved = service::create(&r.s, r.user, r.team, rfc2136("ns", Some(TSIG)))
		.await
		.unwrap();
	assert!(saved.failed.is_empty(), "{:?}", saved.failed);
	assert_eq!(saved.provider.zones, ["example.com"], "lower case, no dot");

	let puts = r.agent.puts.lock().unwrap().clone();
	assert_eq!(puts.len(), 1);
	assert_eq!(puts[0]["secret"], TSIG);
	assert_eq!(puts[0]["version"], 1);
	assert_eq!(puts[0]["config"]["kind"], "rfc2136");

	let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM dns_providers")
		.fetch_one(&db)
		.await
		.unwrap();
	assert!(!stored.windows(TSIG.len()).any(|w| w == TSIG.as_bytes()));
	assert_eq!(r.s.secrets.decrypt(&stored).unwrap(), TSIG);

	let ingress = ingress_with(&r, &db, r.server).await;
	assert_eq!(ingress.dns.len(), 1);
	assert_eq!(ingress.dns[0].version, 1);
	let shown = format!("{ingress:?} {}", serde_json::to_string(&ingress).unwrap());
	assert!(
		!shown.contains(TSIG),
		"the ingress carries no secret: {shown}"
	);
	let creds = format!("{:?}", saved.provider.credentials(&r.s).unwrap());
	assert!(
		!creds.contains(TSIG) && creds.contains("redacted"),
		"{creds}"
	);
}

#[sqlx::test]
async fn a_change_counts_the_version_up_and_a_missing_secret_keeps_the_stored_one(db: PgPool) {
	let r = rig(db.clone()).await;
	let id = service::create(&r.s, r.user, r.team, rfc2136("ns", Some("old")))
		.await
		.unwrap()
		.provider
		.id;

	service::update(&r.s, r.user, r.team, id, rfc2136("ns", Some("new")))
		.await
		.unwrap();
	service::update(&r.s, r.user, r.team, id, rfc2136("ns-renamed", None))
		.await
		.unwrap();

	let puts = r.agent.puts.lock().unwrap().clone();
	let sent: Vec<(i64, String)> = puts
		.iter()
		.map(|p| {
			(
				p["version"].as_i64().unwrap(),
				p["secret"].as_str().unwrap().to_owned(),
			)
		})
		.collect();
	assert_eq!(
		sent,
		[
			(1, "old".to_owned()),
			(2, "new".to_owned()),
			(3, "new".to_owned())
		]
	);

	// A webhook is not given a TSIG secret as its password.
	service::update(&r.s, r.user, r.team, id, webhook("ns-renamed", None))
		.await
		.unwrap();
	let last = r.agent.puts.lock().unwrap().last().unwrap().clone();
	assert_eq!(last["config"]["kind"], "webhook");
	assert!(last.get("secret").is_none(), "{last}");
}

#[sqlx::test]
async fn every_team_sees_the_providers_of_the_agent_it_shares_in_id_order(db: PgPool) {
	let r = rig(db.clone()).await;
	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob = UserId(user_id(&db, "bob").await);
	let bob_team = TeamId(bob_team);
	let bob_server = ServerId(server_id(&db, bob_team.0).await);

	let alice_first = service::create(&r.s, r.user, r.team, webhook("zeta", None))
		.await
		.unwrap()
		.provider;
	service::create(&r.s, bob, bob_team, webhook("alpha", None))
		.await
		.unwrap();

	let one = ingress_with(&r, &db, r.server).await;
	let two = ingress_with(&r, &db, bob_server).await;
	assert_eq!(one.dns.len(), 2);
	assert_eq!(
		serde_json::to_string(&one.dns).unwrap(),
		serde_json::to_string(&two.dns).unwrap(),
		"two teams deploying in turn send the same list, so the proxy is not replaced each time"
	);
	assert_eq!(one.dns[0].id, alice_first.id.0, "id order, not name order");

	service::update(&r.s, r.user, r.team, alice_first.id, webhook("zzz", None))
		.await
		.unwrap();
	let renamed = for_server(&db, &local(&db, r.server).await).await.unwrap();
	assert_eq!(renamed[0].id, alice_first.id, "a rename reorders nothing");
}

#[sqlx::test]
async fn an_agent_that_cannot_keep_providers_is_reported_and_the_provider_is_saved(db: PgPool) {
	let s = state(db.clone());
	fake_agent(&s, &[]);
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, "alice").await;
	let user = UserId(user_id(&db, "alice").await);

	let saved = service::create(&s, user, TeamId(team), webhook("hook", Some("t")))
		.await
		.unwrap();
	assert_eq!(saved.failed.len(), 1);
	assert!(
		saved.failed[0].error.contains("update podkit-agent"),
		"{:?}",
		saved.failed
	);
	assert_eq!(crate::tests::count(&db, "dns_providers").await, 1);
}

#[sqlx::test]
async fn providers_that_cannot_work_are_refused_and_not_stored(db: PgPool) {
	let r = rig(db.clone()).await;
	let bad = |f: fn(&mut Input)| {
		let mut input = rfc2136("ns", Some(TSIG));
		f(&mut input);
		input
	};
	for input in [
		bad(|i| i.zones = vec![]),
		bad(|i| i.zones = vec!["not a zone".to_owned()]),
		bad(|i| i.secret = None),
		bad(|i| i.name = "  ".to_owned()),
		bad(|i| {
			i.config = DnsConfig::Rfc2136 {
				server: "ns.example.com".to_owned(),
				key_name: "k".to_owned(),
				algorithm: "md5".to_owned(),
			};
		}),
		bad(|i| {
			i.config = DnsConfig::Rfc2136 {
				server: "ns.example.com:0".to_owned(),
				key_name: "k".to_owned(),
				algorithm: "hmac-sha256".to_owned(),
			};
		}),
		bad(|i| {
			i.config = DnsConfig::Webhook {
				url: "http://dns.example.org/hook".to_owned(),
			};
		}),
		bad(|i| {
			i.config = DnsConfig::Webhook {
				url: "https://user:pw@dns.example.org/hook".to_owned(),
			};
		}),
	] {
		assert!(
			matches!(
				service::create(&r.s, r.user, r.team, input).await,
				Err(ServerError::Validation(_))
			),
			"refused"
		);
	}
	assert_eq!(crate::tests::count(&db, "dns_providers").await, 0);
	assert!(r.agent.puts.lock().unwrap().is_empty());

	service::create(&r.s, r.user, r.team, rfc2136("ns", Some(TSIG)))
		.await
		.unwrap();
	assert!(matches!(
		service::create(&r.s, r.user, r.team, rfc2136("ns", Some(TSIG))).await,
		Err(ServerError::Conflict(_))
	));
}

#[sqlx::test]
async fn another_team_can_neither_change_nor_remove_a_provider(db: PgPool) {
	let r = rig(db.clone()).await;
	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob = UserId(user_id(&db, "bob").await);
	let id = service::create(&r.s, r.user, r.team, webhook("hook", None))
		.await
		.unwrap()
		.provider
		.id;

	let mine = TeamId(bob_team);
	assert!(matches!(
		service::update(&r.s, bob, mine, id, webhook("x", None)).await,
		Err(ServerError::NotFound)
	));
	assert!(matches!(
		service::remove(&r.s, bob, mine, id).await,
		Err(ServerError::NotFound)
	));
	// A stranger to the team is told nothing about it: not found, whichever team they name.
	assert!(matches!(
		service::remove(&r.s, bob, r.team, id).await,
		Err(ServerError::NotFound)
	));
	assert_eq!(crate::tests::count(&db, "dns_providers").await, 1);
}

#[sqlx::test]
async fn removing_a_provider_tells_the_agent_to_drop_its_files(db: PgPool) {
	let r = rig(db.clone()).await;
	let id: DnsProviderId = service::create(&r.s, r.user, r.team, webhook("hook", None))
		.await
		.unwrap()
		.provider
		.id;
	let failed = service::remove(&r.s, r.user, r.team, id).await.unwrap();
	assert!(failed.is_empty());
	assert_eq!(*r.agent.deletes.lock().unwrap(), [id.0]);
	assert_eq!(crate::tests::count(&db, "dns_providers").await, 0);
	let ingress = ingress_with(&r, &db, r.server).await;
	assert!(ingress.dns.is_empty());
}

#[sqlx::test]
async fn resend_sends_every_provider_the_agent_serves_again(db: PgPool) {
	let r = rig(db.clone()).await;
	service::create(&r.s, r.user, r.team, webhook("one", Some("a")))
		.await
		.unwrap();
	service::create(&r.s, r.user, r.team, rfc2136("two", Some(TSIG)))
		.await
		.unwrap();
	let before = r.agent.puts.lock().unwrap().len();

	let failed = service::resend(&r.s, r.user, r.team).await.unwrap();
	assert!(failed.is_empty(), "{failed:?}");
	let puts = r.agent.puts.lock().unwrap().clone();
	assert_eq!(puts.len(), before + 2);
	assert_eq!(puts[before]["version"], 1, "a resend is not a change");
}

#[sqlx::test]
async fn a_remote_server_gets_only_its_own_teams_providers(db: PgPool) {
	let r = rig(db.clone()).await;
	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob = UserId(user_id(&db, "bob").await);
	let bob_team = TeamId(bob_team);

	sqlx::query(
		"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key)
		VALUES (900, $1, 'k', 'ed25519', '\\x00')",
	)
	.bind(r.team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO servers
			(id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local)
		VALUES (901, $1, 'remote', 'remote.example.com', 'root', 900, '/run/podman.sock', FALSE)",
	)
	.bind(r.team)
	.execute(&db)
	.await
	.unwrap();

	let mine = service::create(&r.s, r.user, r.team, webhook("mine", None))
		.await
		.unwrap()
		.provider;
	service::create(&r.s, bob, bob_team, webhook("theirs", None))
		.await
		.unwrap();

	let remote = local(&db, ServerId(901)).await;
	let ids: Vec<DnsProviderId> = for_server(&db, &remote)
		.await
		.unwrap()
		.iter()
		.map(|p| p.id)
		.collect();
	assert_eq!(
		ids,
		[mine.id],
		"its own agent serves its own team's providers"
	);
	let on_local = for_server(&db, &local(&db, r.server).await).await.unwrap();
	assert_eq!(on_local.len(), 2, "the shared local agent serves both");
}

#[sqlx::test]
async fn reconcile_sends_what_the_server_lacks_or_holds_at_another_version(db: PgPool) {
	let r = rig(db.clone()).await;
	let a = service::create(&r.s, r.user, r.team, rfc2136("ns", Some(TSIG)))
		.await
		.unwrap()
		.provider;
	let b = service::create(&r.s, r.user, r.team, webhook("hook", None))
		.await
		.unwrap()
		.provider;
	let server = local(&db, r.server).await;
	let client = r.s.agents.client(&r.s, &server).await.unwrap();
	let health = client.health().await.unwrap();
	let sent = |r: &Rig| -> Vec<i64> {
		r.agent
			.puts
			.lock()
			.unwrap()
			.drain(..)
			.map(|p| p["id"].as_i64().unwrap())
			.collect()
	};
	sent(&r);

	// A server that holds `a` and never got `b` (it was offline when `b` was saved).
	*r.agent.held.lock().unwrap() = vec![DnsHeld {
		id: a.id.0,
		version: a.version,
	}];
	super::reconcile(&r.s, &server, &client, &health).await;
	assert_eq!(sent(&r), [b.id.0]);

	// `a` is held at an older version than the control plane has.
	*r.agent.held.lock().unwrap() = vec![
		DnsHeld {
			id: a.id.0,
			version: a.version - 1,
		},
		DnsHeld {
			id: b.id.0,
			version: b.version,
		},
	];
	super::reconcile(&r.s, &server, &client, &health).await;
	assert_eq!(sent(&r), [a.id.0]);

	// Everything held at the right version: nothing is sent.
	*r.agent.held.lock().unwrap() = vec![
		DnsHeld {
			id: a.id.0,
			version: a.version,
		},
		DnsHeld {
			id: b.id.0,
			version: b.version,
		},
	];
	super::reconcile(&r.s, &server, &client, &health).await;
	assert!(sent(&r).is_empty());
	assert!(r.agent.deletes.lock().unwrap().is_empty());

	// A provider deleted while the server was offline: its files are dropped, the rest stay.
	let mut held = r.agent.held.lock().unwrap().clone();
	held.push(DnsHeld {
		id: 9_999,
		version: 4,
	});
	*r.agent.held.lock().unwrap() = held;
	super::reconcile(&r.s, &server, &client, &health).await;
	assert_eq!(*r.agent.deletes.lock().unwrap(), [9_999]);
	assert!(sent(&r).is_empty());
}

#[sqlx::test]
async fn reconcile_drops_the_files_of_the_last_provider_that_was_deleted(db: PgPool) {
	let r = rig(db.clone()).await;
	let server = local(&db, r.server).await;
	let client = r.s.agents.client(&r.s, &server).await.unwrap();
	let health = client.health().await.unwrap();
	*r.agent.held.lock().unwrap() = vec![DnsHeld { id: 7, version: 1 }];
	super::reconcile(&r.s, &server, &client, &health).await;
	assert_eq!(*r.agent.deletes.lock().unwrap(), [7]);
}
