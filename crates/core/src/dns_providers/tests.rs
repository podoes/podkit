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
	/// What `POST /v1/dns-providers/{id}/test` was sent, and answers.
	tests: Mutex<Vec<Value>>,
	test_answer: Mutex<Option<(StatusCode, Value)>>,
}

/// An agent on the local socket that keeps what it is sent. `features` is what it says it can do.
fn fake_agent(state: &AppState, features: &[&str]) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	let health = Health {
		version: "0.1.0".to_owned(),
		podman_version: "6.0.0".to_owned(),
		features: features.iter().map(|f| (*f).to_owned()).collect(),
		rootless: None,
		egress: None,
		runtimes: Vec::new(),
		default_runtime: None,
		unfiltered_routes: Vec::new(),
	};
	let (puts, deletes, held, tests) = (agent.clone(), agent.clone(), agent.clone(), agent.clone());
	let app = Router::new()
		.route("/v1/health", get(move || async move { Json(health) }))
		.route(
			"/v1/dns-providers",
			get(move || async move { Json(held.held.lock().unwrap().clone()) }),
		)
		.route(
			"/v1/dns-providers/{id}/test",
			axum::routing::post(move |Path(_): Path<i64>, body: Bytes| async move {
				tests
					.tests
					.lock()
					.unwrap()
					.push(serde_json::from_slice(&body).unwrap());
				let (status, answer) = tests.test_answer.lock().unwrap().clone().unwrap();
				(status, Json(answer))
			}),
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
	token: String,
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
	let (token, team) = user_with_team(&app, "alice").await;
	Rig {
		token,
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_remote_server_gets_only_its_own_teams_providers(db: PgPool) {
	let r = rig(db.clone()).await;
	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (_, bob_team) = user_with_team(&app, "bob").await;
	server_id(&db, bob_team).await;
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

/// Bob's team, with no server of its own: the administrator's `local` is the host.
async fn borrower(r: &Rig, db: &PgPool, name: &str) -> (UserId, TeamId) {
	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, name).await;
	(UserId(user_id(db, name).await), TeamId(team))
}

async fn lend(r: &Rig, to: &str) {
	crate::placement::grants::grant(&r.s, r.user, r.team, r.server, to)
		.await
		.unwrap();
}

async fn unlend(r: &Rig, team: TeamId) {
	let revoked = crate::placement::grants::revoke(&r.s, r.user, r.team, r.server, team)
		.await
		.unwrap();
	assert!(revoked.is_some());
}

async fn place_app(db: &PgPool, team: TeamId, server: ServerId, id: i64) {
	sqlx::query("INSERT INTO projects (id, team_id, name, slug) VALUES ($1, $2, 'p', 'p')")
		.bind(id)
		.bind(team)
		.execute(db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
		VALUES ($1, $1, $2, 'web', 'web-' || $1, 'https://example.com/r.git', 3000)",
	)
	.bind(id)
	.bind(server)
	.execute(db)
	.await
	.unwrap();
}

async fn served(db: &PgPool, server: ServerId) -> Vec<(i64, i64)> {
	let server = local(db, server).await;
	for_server(db, &server)
		.await
		.unwrap()
		.iter()
		.map(|p| (p.team_id.0, p.id.0))
		.collect()
}

fn put_ids(agent: &Agent) -> Vec<i64> {
	agent
		.puts
		.lock()
		.unwrap()
		.iter()
		.map(|p| p["id"].as_i64().unwrap())
		.collect()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_team_lent_the_host_has_its_own_providers_on_the_lent_agent_until_nothing_of_it_is_left(
	db: PgPool,
) {
	let r = rig(db.clone()).await;
	let (bob, bob_team) = borrower(&r, &db, "bob").await;
	let (carol, carol_team) = borrower(&r, &db, "carol").await;
	let mine = service::create(&r.s, r.user, r.team, webhook("mine", None))
		.await
		.unwrap()
		.provider;
	let bobs = service::create(&r.s, bob, bob_team, webhook("bobs", None))
		.await
		.unwrap()
		.provider;
	let carols = service::create(&r.s, carol, carol_team, webhook("carols", None))
		.await
		.unwrap()
		.provider;

	// Bob and Carol have neither a grant nor a resource on the host: it holds only the lender's.
	assert_eq!(served(&db, r.server).await, [(r.team.0, mine.id.0)]);
	assert_eq!(put_ids(&r.agent), [mine.id.0], "nothing of theirs was sent");

	// A grant alone is enough, and sends Bob's providers at once; Carol's stay home.
	lend(&r, "bob").await;
	assert_eq!(
		served(&db, r.server).await,
		[(r.team.0, mine.id.0), (bob_team.0, bobs.id.0)]
	);
	assert!(put_ids(&r.agent).contains(&bobs.id.0));
	assert!(!put_ids(&r.agent).contains(&carols.id.0));

	// A provider saved later reaches the lent agent on save, and only for the teams that serve.
	let later = service::create(&r.s, bob, bob_team, webhook("later", None))
		.await
		.unwrap()
		.provider;
	assert!(put_ids(&r.agent).contains(&later.id.0));

	// A resource keeps the provider when the grant is taken back.
	place_app(&db, bob_team, r.server, 8101).await;
	unlend(&r, bob_team).await;
	assert_eq!(
		served(&db, r.server).await,
		[
			(r.team.0, mine.id.0),
			(bob_team.0, bobs.id.0),
			(bob_team.0, later.id.0)
		]
	);

	// Nothing left there: the next sync drops what the agent still holds.
	sqlx::query("DELETE FROM applications WHERE id = 8101")
		.execute(&db)
		.await
		.unwrap();
	assert_eq!(served(&db, r.server).await, [(r.team.0, mine.id.0)]);
	*r.agent.held.lock().unwrap() = [mine.id, bobs.id, later.id]
		.iter()
		.map(|id| DnsHeld {
			id: id.0,
			version: 1,
		})
		.collect();
	let server = local(&db, r.server).await;
	let client = r.s.agents.client(&r.s, &server).await.unwrap();
	let health = client.health().await.unwrap();
	super::reconcile(&r.s, &server, &client, &health).await;
	let mut dropped = r.agent.deletes.lock().unwrap().clone();
	dropped.sort_unstable();
	assert_eq!(dropped, [bobs.id.0, later.id.0]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_resource_without_a_grant_serves_the_providers_and_each_team_keeps_its_own(db: PgPool) {
	let r = rig(db.clone()).await;
	let (bob, bob_team) = borrower(&r, &db, "bob").await;
	let (carol, carol_team) = borrower(&r, &db, "carol").await;
	let bobs = service::create(&r.s, bob, bob_team, webhook("bobs", None))
		.await
		.unwrap()
		.provider;
	let carols = service::create(&r.s, carol, carol_team, rfc2136("carols", Some(TSIG)))
		.await
		.unwrap()
		.provider;
	place_app(&db, bob_team, r.server, 8201).await;
	place_app(&db, carol_team, r.server, 8202).await;

	assert_eq!(
		served(&db, r.server).await,
		[(bob_team.0, bobs.id.0), (carol_team.0, carols.id.0)],
		"two teams on one host keep one provider each, in id order"
	);
	let server = local(&db, r.server).await;
	let mut a = Vec::new();
	for p in for_server(&db, &server).await.unwrap() {
		a.push((p.team_id.0, p.credentials(&r.s).unwrap().secret.is_some()));
	}
	assert_eq!(a, [(bob_team.0, false), (carol_team.0, true)]);
	assert_eq!(
		super::serving(&db, bob_team)
			.await
			.unwrap()
			.iter()
			.map(|s| s.id)
			.collect::<Vec<_>>(),
		[r.server]
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_bucket_without_a_grant_serves_the_providers_of_its_team(db: PgPool) {
	let r = rig(db.clone()).await;
	let (bob, bob_team) = borrower(&r, &db, "bob").await;
	let bobs = service::create(&r.s, bob, bob_team, webhook("bobs", None))
		.await
		.unwrap()
		.provider;
	// The environment a project is born with has the project's id.
	sqlx::query("INSERT INTO projects (id, team_id, name, slug) VALUES (8301, $1, 'p', 'p')")
		.bind(bob_team)
		.execute(&db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO volumes (id, environment_id, server_id, name, label, kind)
		VALUES (8301, 8301, $1, 'v', 'v', 'data')",
	)
	.bind(r.server)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
			access_key_id, secret_key, rpc_secret, web_alias)
		VALUES (8301, 8301, $1, 8301, 'assets', 1, 'k', '\\x00', '\\x00', 'w')",
	)
	.bind(r.server)
	.execute(&db)
	.await
	.unwrap();
	assert_eq!(served(&db, r.server).await, [(bob_team.0, bobs.id.0)]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_remote_server_serves_the_teams_it_is_lent_to_and_no_others(db: PgPool) {
	let r = rig(db.clone()).await;
	let (bob, bob_team) = borrower(&r, &db, "bob").await;
	let (carol, carol_team) = borrower(&r, &db, "carol").await;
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
	service::create(&r.s, r.user, r.team, webhook("mine", None))
		.await
		.unwrap();
	let bobs = service::create(&r.s, bob, bob_team, webhook("bobs", None))
		.await
		.unwrap()
		.provider;
	service::create(&r.s, carol, carol_team, webhook("carols", None))
		.await
		.unwrap();
	sqlx::query("INSERT INTO server_grants (server_id, team_id) VALUES (901, $1)")
		.bind(bob_team)
		.execute(&db)
		.await
		.unwrap();

	let on_remote: Vec<DnsProviderId> = for_server(&db, &local(&db, ServerId(901)).await)
		.await
		.unwrap()
		.iter()
		.filter(|p| p.team_id != r.team)
		.map(|p| p.id)
		.collect();
	assert_eq!(on_remote, [bobs.id]);
	assert!(
		served(&db, r.server)
			.await
			.iter()
			.all(|(t, _)| *t == r.team.0)
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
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

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn reconcile_drops_the_files_of_the_last_provider_that_was_deleted(db: PgPool) {
	let r = rig(db.clone()).await;
	let server = local(&db, r.server).await;
	let client = r.s.agents.client(&r.s, &server).await.unwrap();
	let health = client.health().await.unwrap();
	*r.agent.held.lock().unwrap() = vec![DnsHeld { id: 7, version: 1 }];
	super::reconcile(&r.s, &server, &client, &health).await;
	assert_eq!(*r.agent.deletes.lock().unwrap(), [7]);
}

fn step(kind: &str, status: &str, detail: &str) -> Value {
	serde_json::json!({ "step": kind, "status": status, "detail": detail })
}

fn answer(agent: &Agent, status: StatusCode, body: Value) {
	*agent.test_answer.lock().unwrap() = Some((status, body));
}

async fn tester(db: PgPool) -> (Rig, DnsProviderId) {
	let mut r = rig(db).await;
	r.agent = {
		// The rig's agent does not know the test; start the one that does.
		let _ = std::fs::remove_file(&r.s.config.local_agent_socket);
		fake_agent(
			&r.s,
			&[proto::FEATURE_DNS_PROVIDERS, proto::FEATURE_DNS_TEST],
		)
	};
	let id = service::create(&r.s, r.user, r.team, rfc2136("ns", Some(TSIG)))
		.await
		.unwrap()
		.provider
		.id;
	(r, id)
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_test_runs_where_the_credentials_are_with_the_zone_and_the_proxy_and_never_the_secret(
	db: PgPool,
) {
	let (r, id) = tester(db.clone()).await;
	answer(
		&r.agent,
		StatusCode::OK,
		serde_json::json!({
			"record": "_acme-challenge-podkit-test.example.com", "value": "abc", "left_behind": false,
			"steps": [
				step("zone", "ok", "ns serves the zone example.com"),
				step("publish", "ok", "accepted"),
				step("visible", "ok", "seen"),
				step("remove", "ok", "accepted"),
				step("gone", "ok", "gone"),
			],
		}),
	);

	let tested = service::test(&r.s, r.user, r.team, id, service::TestInput::default())
		.await
		.unwrap();
	assert!(tested.report.ok());
	assert_eq!(tested.zone, "example.com");
	assert_eq!(tested.report.steps.len(), 5);
	let sent = r.agent.tests.lock().unwrap().clone();
	assert_eq!(
		sent,
		[serde_json::json!({ "zone": "example.com", "proxy": "traefik" })],
		"the request carries no secret"
	);
	let audited: (String, serde_json::Value) =
		sqlx::query_as("SELECT action, diff FROM audit_events WHERE action = 'dns_provider.test'")
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(audited.1["ok"], true);
	assert_eq!(audited.1["zone"], "example.com");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_step_and_a_record_left_behind_make_the_test_not_ok(db: PgPool) {
	let (r, id) = tester(db).await;
	answer(
		&r.agent,
		StatusCode::OK,
		serde_json::json!({
			"record": "r", "value": "v", "left_behind": true,
			"steps": [
				step("zone", "ok", ""), step("publish", "ok", ""), step("visible", "ok", ""),
				step("remove", "failed", "ns refused the removal"), step("gone", "skipped", "the removal failed"),
			],
		}),
	);
	let tested = service::test(&r.s, r.user, r.team, id, service::TestInput::default())
		.await
		.unwrap();
	assert!(!tested.report.ok());
	assert!(tested.report.left_behind);
	let (action, failure): (String, serde_json::Value) = sqlx::query_as(
		"SELECT action, diff -> 'failure' FROM audit_events WHERE action = 'dns_provider.test'",
	)
	.fetch_one(&r.s.db)
	.await
	.unwrap();
	assert_eq!(action, "dns_provider.test");
	assert_eq!(failure, "ns refused the removal");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_test_refuses_a_zone_the_provider_does_not_have_a_stranger_and_an_old_agent(db: PgPool) {
	let (r, id) = tester(db.clone()).await;
	let other = service::TestInput {
		zone: Some("elsewhere.test".to_owned()),
		..Default::default()
	};
	let refused = service::test(&r.s, r.user, r.team, id, other).await;
	assert!(
		matches!(&refused, Err(ServerError::Validation(m)) if m.contains("is not one of this provider's zones (example.com)")),
		"{refused:?}"
	);
	assert!(r.agent.tests.lock().unwrap().is_empty());

	// Case and a trailing dot name the same zone.
	answer(
		&r.agent,
		StatusCode::OK,
		serde_json::json!({
			"record": "r", "value": "v", "left_behind": false, "steps": [step("publish", "ok", "")],
		}),
	);
	let same = service::TestInput {
		zone: Some("Example.COM.".to_owned()),
		..Default::default()
	};
	assert!(service::test(&r.s, r.user, r.team, id, same).await.is_ok());

	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob = UserId(user_id(&db, "bob").await);
	for team in [TeamId(bob_team), r.team] {
		assert!(matches!(
			service::test(&r.s, bob, team, id, service::TestInput::default()).await,
			Err(ServerError::NotFound)
		));
	}

	let _ = std::fs::remove_file(&r.s.config.local_agent_socket);
	fake_agent(&r.s, &[proto::FEATURE_DNS_PROVIDERS]);
	let old = service::test(&r.s, r.user, r.team, id, service::TestInput::default()).await;
	assert!(
		matches!(&old, Err(ServerError::Validation(m)) if m.contains("cannot test DNS providers; update podkit-agent")),
		"{old:?}"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_server_that_does_not_hold_the_provider_is_told_to_send_it_again(db: PgPool) {
	let (r, id) = tester(db).await;
	answer(
		&r.agent,
		StatusCode::NOT_FOUND,
		serde_json::json!({ "error": "dns provider 1 has no credentials on this server" }),
	);
	let missing = service::test(&r.s, r.user, r.team, id, service::TestInput::default()).await;
	assert!(
		matches!(&missing, Err(ServerError::Conflict(m)) if m.contains("does not hold this provider yet; use Send again")),
		"{missing:?}"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_api_runs_a_test_and_names_the_server_zone_and_every_step(db: PgPool) {
	let (r, id) = tester(db).await;
	answer(
		&r.agent,
		StatusCode::OK,
		serde_json::json!({
			"record": "_acme-challenge-podkit-test.example.com", "value": "abc", "left_behind": false,
			"steps": [step("zone", "failed", "ns does not serve this zone")],
		}),
	);
	let app = crate::routes::routes(r.s.clone()).await.unwrap();
	let (status, body) = crate::tests::call(
		&app,
		"POST",
		&format!("/api/v1/teams/{}/dns-providers/{}/test", r.team.0, id.0),
		Some(&r.token),
		None,
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["ok"], false);
	assert_eq!(body["zone"], "example.com");
	assert_eq!(body["steps"][0]["step"], "zone");
	assert_eq!(body["steps"][0]["detail"], "ns does not serve this zone");
	assert!(body["server"].is_string());
	assert!(body.get("secret").is_none());
}

/// Two teams that each added the same remote server: the one agent keeps both teams'
/// providers, whichever row's reconcile asks, so neither deletes the other's.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn one_remote_host_with_two_rows_keeps_both_teams_providers(db: PgPool) {
	let r = rig(db.clone()).await;
	let (bob, bob_team) = borrower(&r, &db, "bob").await;
	for (id, team) in [(901_i64, r.team.0), (902, bob_team.0)] {
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local)
			VALUES ($1, $2, 'remote', 'Remote.example.com', 'root', $3, '/run/podman.sock', FALSE)",
		)
		.bind(id)
		.bind(team)
		.bind(crate::tests::seed_key(&db, team, &format!("remote key {id}")).await)
		.execute(&db)
		.await
		.unwrap();
	}
	let mine = service::create(&r.s, r.user, r.team, webhook("mine", None))
		.await
		.unwrap()
		.provider;
	let bobs = service::create(&r.s, bob, bob_team, webhook("bobs", None))
		.await
		.unwrap()
		.provider;
	let mut expected = [mine.id, bobs.id];
	expected.sort_by_key(|id| id.0);
	for row in [901, 902] {
		let ids: Vec<DnsProviderId> = for_server(&db, &local(&db, ServerId(row)).await)
			.await
			.unwrap()
			.iter()
			.map(|p| p.id)
			.collect();
		assert_eq!(ids, expected, "row {row}");
	}
}
