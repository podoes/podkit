//! A fake Vault on loopback records every request it gets; a fake agent on the local socket
//! takes the deploys and logs what it was given.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::applications;
use crate::deployments;

use crate::ids::{ApplicationId, ProjectId, TeamId, UserId};
use crate::jobs::worker;
use crate::secret_providers::drift;
use crate::shared_env::{self, Scope};
use crate::state::AppState;
use crate::tests::{
	PgPool, call, db_test, member_role, revoke_permission, server_id, state, user_id,
	user_with_team,
};

/// The value under `field` of `team/app`.
pub(crate) const VALUE: &str = "sk-live-fixture-4f9a1c";
const OTHER: &str = "other-fixture-77b2e0";

#[derive(Default)]
pub(crate) struct Vault {
	/// Path below the mount to its fields.
	pub secrets: Mutex<BTreeMap<String, Value>>,
	/// Every path asked, as it came over the wire.
	pub asked: Mutex<Vec<String>>,
}

impl Vault {
	pub fn set(&self, path: &str, fields: Value) {
		self.secrets.lock().unwrap().insert(path.to_owned(), fields);
	}

	pub fn asked(&self) -> Vec<String> {
		self.asked.lock().unwrap().clone()
	}
}

async fn answer(
	State(vault): State<Arc<Vault>>,
	OriginalUri(uri): OriginalUri,
	headers: HeaderMap,
) -> Response {
	vault.asked.lock().unwrap().push(uri.path().to_owned());
	if headers.get("x-vault-token").is_none_or(|t| t != "root") {
		return (StatusCode::FORBIDDEN, "the token is wrong: sk-leak").into_response();
	}
	if uri.path() == "/v1/auth/token/lookup-self" {
		return axum::Json(json!({ "data": {} })).into_response();
	}
	let found = uri
		.path()
		.strip_prefix("/v1/secret/data/")
		.and_then(|path| vault.secrets.lock().unwrap().get(path).cloned());
	match found {
		Some(data) => axum::Json(json!({ "data": { "data": data, "metadata": { "version": 3 } } }))
			.into_response(),
		None => StatusCode::NOT_FOUND.into_response(),
	}
}

pub(crate) async fn fake_vault() -> (String, Arc<Vault>) {
	let vault = Arc::new(Vault::default());
	vault.set("team/app", json!({ "key": VALUE, "other": OTHER }));
	let app = Router::new()
		.fallback(get(answer))
		.with_state(vault.clone());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(url, vault)
}

/// Takes deploys and logs every variable it was given, as a chatty build would.
fn fake_agent(state: &AppState) -> Arc<Mutex<Vec<Value>>> {
	let specs: Arc<Mutex<Vec<Value>>> = Arc::default();
	let seen = specs.clone();
	let app = Router::new().route(
		"/v1/deploy",
		post(move |body: Bytes| async move {
			let spec: Value = serde_json::from_slice(&body).unwrap();
			let env = spec["env"].clone();
			seen.lock().unwrap().push(spec);
			let mut out = String::new();
			for pair in env.as_array().unwrap() {
				let line = format!(
					"{}={}",
					pair[0].as_str().unwrap(),
					pair[1].as_str().unwrap()
				);
				for line in line.lines() {
					let event = json!({ "type": "log", "stream": "stdout", "line": line });
					let _ = writeln!(out, "{event}");
				}
			}
			let deployed = json!({ "type": "deployed", "container_id": "c1", "image": "ghcr.io/me/app:1",
				"commit_sha": null });
			let _ = writeln!(out, "{deployed}");
			([(header::CONTENT_TYPE, "application/x-ndjson")], out).into_response()
		}),
	);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	specs
}

/// A team with a project `shop`, an image application in its default environment and the
/// provider `vault`, assigned to the whole project.
pub(crate) struct Rig {
	pub state: AppState,
	pub app: Router,
	pub db: PgPool,
	pub token: String,
	pub team: i64,
	pub project: i64,
	pub environment: i64,
	pub application: i64,
	pub provider: i64,
	pub url: String,
	pub vault: Arc<Vault>,
	pub specs: Arc<Mutex<Vec<Value>>>,
}

impl Rig {
	pub async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let specs = fake_agent(&state);
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let server = server_id(&db, team).await;
		let base = format!("/api/v1/teams/{team}");
		let project = ok(
			&app,
			&token,
			"POST",
			&format!("{base}/projects"),
			json!({ "name": "shop", "slug": "shop" }),
		)
		.await["id"]
			.as_i64()
			.unwrap();
		let application = ok(
			&app,
			&token,
			"POST",
			&format!("{base}/projects/{project}/applications"),
			json!({ "name": "web", "slug": "web", "server_id": server, "container_port": 80,
				"image": "ghcr.io/me/app:1" }),
		)
		.await["id"]
			.as_i64()
			.unwrap();
		let environment: i64 =
			sqlx::query_scalar("SELECT environment_id FROM applications WHERE id = $1")
				.bind(application)
				.fetch_one(&db)
				.await
				.unwrap();
		let (url, vault) = fake_vault().await;
		let provider = ok(
			&app,
			&token,
			"POST",
			&format!("{base}/secret-providers"),
			json!({ "name": "vault", "kind": "vault", "url": url, "credential": "root",
				"assignments": [{ "project_id": project }] }),
		)
		.await;
		assert_eq!(provider["ok"], true, "{provider}");
		vault.asked.lock().unwrap().clear();
		Self {
			state,
			app,
			db,
			token,
			team,
			project,
			environment,
			application,
			provider: provider["id"].as_i64().unwrap(),
			url,
			vault,
			specs,
		}
	}

	pub fn base(&self) -> String {
		format!("/api/v1/teams/{}", self.team)
	}

	pub fn env_vars(&self) -> String {
		format!(
			"{}/projects/{}/applications/{}/env-vars",
			self.base(),
			self.project,
			self.application
		)
	}

	pub async fn set(&self, key: &str, value: &str) {
		let body = json!({ "key": key, "value": value });
		ok(&self.app, &self.token, "POST", &self.env_vars(), body).await;
	}

	/// Sets a shared variable of the project.
	pub async fn share(&self, key: &str, value: &str) {
		let user = UserId(user_id(&self.db, "alice").await);
		let scope = Scope::Project(TeamId(self.team), ProjectId(self.project));
		shared_env::service::set(&self.state, user, scope, key, value, false)
			.await
			.unwrap();
	}

	/// Queues a deploy and runs its job the way the worker does. Returns the deployment, the
	/// job's log and its error.
	pub async fn deploy(&self) -> (i64, String, Option<String>) {
		let stored = applications::find_by_id(&self.db, ApplicationId(self.application))
			.await
			.unwrap()
			.unwrap();
		let queued = deployments::queue(&self.state, &stored, None, None)
			.await
			.unwrap();
		// A deploy queues an image scan: leave it, the deploy's job is the one to run.
		sqlx::query("DELETE FROM jobs WHERE kind <> 'deploy'")
			.execute(&self.db)
			.await
			.unwrap();
		let job = worker::claim(&self.db, 8, 1).await.unwrap().unwrap();
		let id = job.id;
		worker::run_job(self.state.clone(), job, CancellationToken::new()).await;
		let log = std::fs::read_to_string(self.state.logs.path(id)).unwrap();
		let error: Option<String> = sqlx::query_scalar("SELECT error FROM jobs WHERE id = $1")
			.bind(id)
			.fetch_one(&self.db)
			.await
			.unwrap();
		(queued.id.0, log, error)
	}

	/// The variables of the last spec the agent got.
	pub fn sent(&self) -> BTreeMap<String, String> {
		let specs = self.specs.lock().unwrap();
		specs.last().unwrap()["env"]
			.as_array()
			.unwrap()
			.iter()
			.map(|p| {
				(
					p[0].as_str().unwrap().to_owned(),
					p[1].as_str().unwrap().to_owned(),
				)
			})
			.collect()
	}
}

async fn ok(app: &Router, token: &str, method: &str, uri: &str, body: Value) -> Value {
	let (status, v) = call(app, method, uri, Some(token), Some(body)).await;
	assert!(status.is_success(), "{uri}: {status} {v}");
	v
}

async fn read(rig: &Rig, uri: &str) -> String {
	let (status, v) = call(&rig.app, "GET", uri, Some(&rig.token), None).await;
	assert!(status.is_success(), "{uri}: {status} {v}");
	v.to_string()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_resolve_once_per_deploy_and_keep_only_a_tag(db: PgPool) {
	let rig = Rig::new(db).await;
	rig.share("SHARED", "${{secret.vault.team/app:other}}")
		.await;
	rig.set("A", "${{secret.vault.team/app:key}}").await;
	rig.set("B", "x-${{ secret.vault.team/app:key }}-y").await;
	rig.set("C", "${{shared.SHARED}}").await;

	let (deployment, log, error) = rig.deploy().await;
	assert_eq!(error, None);
	assert!(log.contains("A=[redacted]"), "{log}");
	assert!(!log.contains(VALUE) && !log.contains(OTHER), "{log}");
	let env = rig.sent();
	assert_eq!(env["A"], VALUE);
	assert_eq!(env["B"], format!("x-{VALUE}-y"));
	assert_eq!(env["C"], OTHER);
	assert_eq!(env["SHARED"], OTHER);
	// Two references, each asked once.
	assert_eq!(rig.vault.asked().len(), 2, "{:?}", rig.vault.asked());

	let kept: Vec<(String, String, Option<i64>)> = sqlx::query_as(
		"SELECT ref, mac, version FROM deployment_secret_refs WHERE deployment_id = $1
		ORDER BY ref",
	)
	.bind(deployment)
	.fetch_all(&rig.db)
	.await
	.unwrap();
	assert_eq!(
		kept.iter().map(|k| (k.0.as_str(), k.2)).collect::<Vec<_>>(),
		[("team/app:key", Some(3)), ("team/app:other", Some(3))]
	);
	assert!(!format!("{kept:?}").contains("fixture"));

	let audit: String = sqlx::query_scalar("SELECT string_agg(diff::text, ' ') FROM audit_events")
		.fetch_one(&rig.db)
		.await
		.unwrap();
	assert!(audit.contains("vault.team/app:key"), "{audit}");
	assert!(!audit.contains(VALUE) && !audit.contains(OTHER), "{audit}");

	let app = format!(
		"{}/projects/{}/applications/{}",
		rig.base(),
		rig.project,
		rig.application
	);
	let diff = read(&rig, &format!("{app}/deploy-diff")).await;
	for body in [
		diff.clone(),
		read(&rig, &rig.env_vars()).await,
		read(&rig, &format!("{}/secret-providers", rig.base())).await,
		read(&rig, &format!("{app}/quadlet")).await,
	] {
		assert!(!body.contains(VALUE) && !body.contains(OTHER), "{body}");
	}
	// The diff fetched nothing and sees no change.
	assert!(diff.contains("\"changed\":[]"), "{diff}");
	assert_eq!(rig.vault.asked().len(), 2);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_fail_the_deploy_naming_what_cannot_be_read(db: PgPool) {
	let rig = Rig::new(db).await;
	for (value, why) in [
		("${{secret.vault.team/app:nope}}", "no such secret"),
		("${{secret.vault.gone:key}}", "no such secret"),
		("${{secret.nobody.team/app:key}}", "no secret provider"),
	] {
		rig.set("A", value).await;
		let (_, _, error) = rig.deploy().await;
		let error = error.unwrap();
		assert!(error.contains(value) && error.contains(why), "{error}");
	}
	assert!(rig.specs.lock().unwrap().is_empty());

	// A reference cannot leave the mount for another API path.
	rig.vault.asked.lock().unwrap().clear();
	for value in [
		"${{secret.vault.a/../../sys:key}}",
		"${{secret.vault./sys:key}}",
		"${{secret.vault.a//b:key}}",
	] {
		rig.set("A", value).await;
		assert!(rig.deploy().await.2.unwrap().contains("not a reference"));
	}
	assert!(rig.vault.asked().is_empty());
	rig.set("A", "${{secret.vault.a%2F..%2Fsys?x#y:key}}").await;
	rig.deploy().await;
	assert_eq!(
		rig.vault.asked(),
		["/v1/secret/data/a%252F..%252Fsys%3Fx%23y"]
	);

	// Not assigned to this environment: refused before anything is sent.
	let other: i64 = ok(
		&rig.app,
		&rig.token,
		"POST",
		&format!("{}/projects/{}/environments", rig.base(), rig.project),
		json!({ "name": "staging", "slug": "staging" }),
	)
	.await["id"]
		.as_i64()
		.unwrap();
	sqlx::query("UPDATE secret_provider_assignments SET environment_id = $1")
		.bind(other)
		.execute(&rig.db)
		.await
		.unwrap();
	rig.vault.asked.lock().unwrap().clear();
	rig.set("A", "${{secret.vault.team/app:key}}").await;
	let error = rig.deploy().await.2.unwrap();
	assert!(error.contains("not enabled for the environment"), "{error}");
	assert!(rig.vault.asked().is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_are_asked_only_for_what_the_resource_gets(db: PgPool) {
	let rig = Rig::new(db).await;
	rig.vault
		.set("team/app", json!({ "key": "${{shared.PLAIN}}" }));
	rig.share("PLAIN", "plain").await;
	rig.share("OVERRIDDEN", "${{secret.vault.team/app:unused}}")
		.await;
	rig.set("OVERRIDDEN", "mine").await;
	rig.set("A", "${{secret.vault.team/app:key}}").await;
	assert_eq!(rig.deploy().await.2, None);
	// The value that came back is not scanned again.
	assert_eq!(rig.sent()["A"], "${{shared.PLAIN}}");
	assert_eq!(rig.sent()["OVERRIDDEN"], "mine");
	assert_eq!(rig.vault.asked().len(), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_withhold_a_shared_reference_from_a_forks_preview(db: PgPool) {
	let rig = Rig::new(db).await;
	rig.share("TOKEN", "${{secret.vault.team/app:key}}").await;
	rig.share("PLAIN", "plain").await;
	sqlx::query(
		"INSERT INTO previews (id, team_id, project_id, application_id, number, from_fork,
			state, environment_id)
		VALUES (1, $1, $2, $3, 4, TRUE, 'queued', $4)",
	)
	.bind(rig.team)
	.bind(rig.project)
	.bind(rig.application)
	.bind(rig.environment)
	.execute(&rig.db)
	.await
	.unwrap();
	assert_eq!(rig.deploy().await.2, None);
	assert_eq!(rig.sent().get("TOKEN"), None);
	assert_eq!(rig.sent()["PLAIN"], "plain");
	assert!(rig.vault.asked().is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_drop_the_credential_when_the_address_moves(db: PgPool) {
	let rig = Rig::new(db).await;
	let uri = format!("{}/secret-providers/{}", rig.base(), rig.provider);
	let list = format!("{}/secret-providers", rig.base());
	let save = |url: String| json!({ "name": "vault", "kind": "vault", "url": url });
	ok(&rig.app, &rig.token, "PUT", &uri, save(rig.url.clone())).await;
	assert!(read(&rig, &list).await.contains("\"has_credential\":true"));

	let (other, attacker) = fake_vault().await;
	let moved = ok(&rig.app, &rig.token, "PUT", &uri, save(other)).await;
	assert_eq!(moved["ok"], false);
	assert!(read(&rig, &list).await.contains("\"has_credential\":false"));
	assert!(attacker.asked().is_empty(), "{:?}", attacker.asked());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_take_a_permission_and_read_sensitive_to_refer_to(db: PgPool) {
	let rig = Rig::new(db).await;
	let body = json!({ "key": "A", "value": "${{secret.vault.team/app:key}}" });
	let token = ok(
		&rig.app,
		&rig.token,
		"POST",
		&format!("{}/api-tokens", rig.base()),
		json!({ "name": "ci", "scopes": ["read", "write"] }),
	)
	.await;
	let token = token["secret"].as_str().unwrap();
	let uri = rig.env_vars();
	let (status, v) = call(&rig.app, "POST", &uri, Some(token), Some(body.clone())).await;
	assert!(!status.is_success(), "{v}");
	assert!(v.to_string().contains("read:sensitive"), "{v}");
	let role = member_role(&rig.db, rig.team, "alice").await;
	revoke_permission(&rig.db, role, "read", "secret_provider").await;
	let (status, _) = call(
		&rig.app,
		"POST",
		&rig.env_vars(),
		Some(&rig.token),
		Some(body),
	)
	.await;
	assert_eq!(status, StatusCode::FORBIDDEN);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_are_not_asked_outside_a_job(db: PgPool) {
	let rig = Rig::new(db).await;
	let env = crate::shared_env::resolve::app_env(
		&rig.state,
		ProjectId(rig.project),
		crate::ids::EnvironmentId(rig.environment),
		vec![("A".to_owned(), "${{secret.vault.team/app:key}}".to_owned())],
	)
	.await
	.unwrap();
	assert_eq!(env[0].1, "${{secret.vault.team/app:key}}");
	assert!(rig.vault.asked().is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_redeploy_once_per_change(db: PgPool) {
	let rig = Rig::new(db).await;
	rig.set("A", "${{secret.vault.team/app:key}}").await;
	assert_eq!(rig.deploy().await.2, None);
	let uri = format!(
		"{}/projects/{}/applications/{}/secrets",
		rig.base(),
		rig.project,
		rig.application
	);
	let check = format!("{uri}/check");
	let status = ok(&rig.app, &rig.token, "POST", &check, json!({})).await;
	assert_eq!(status["changed"], json!([]));

	// A stored result is for the deployment it checked, and a page asking again at once
	// does not reach the provider.
	rig.vault
		.set("team/app", json!({ "key": "rotated-fixture-1d22" }));
	let before = rig.vault.asked().len();
	ok(&rig.app, &rig.token, "POST", &check, json!({})).await;
	assert_eq!(rig.vault.asked().len(), before);

	let due = || async {
		sqlx::query("UPDATE application_secret_checks SET checked_at = NOW() - INTERVAL '6 min'")
			.execute(&rig.db)
			.await
			.unwrap();
		drift::tick(&rig.state).await.unwrap();
	};
	let queued = || async {
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM deployments WHERE status = 'queued'")
			.fetch_one(&rig.db)
			.await
			.unwrap()
	};
	ok(
		&rig.app,
		&rig.token,
		"PUT",
		&uri,
		json!({ "redeploy": true }),
	)
	.await;
	due().await;
	let status = read(&rig, &uri).await;
	assert!(
		status.contains(r#""changed":["vault.team/app:key"]"#),
		"{status}"
	);
	assert!(!status.contains("rotated"), "{status}");
	assert_eq!(queued().await, 1);

	// The deploy fails: the same change does not queue another.
	sqlx::query("UPDATE deployments SET status = 'failed' WHERE status = 'queued'")
		.execute(&rig.db)
		.await
		.unwrap();
	due().await;
	assert_eq!(queued().await, 0);

	// A further change does.
	rig.vault
		.set("team/app", json!({ "key": "rotated-again-9c01" }));
	due().await;
	assert_eq!(queued().await, 1);

	// A stopped application is left alone.
	sqlx::query("UPDATE deployments SET status = 'stopped'")
		.execute(&rig.db)
		.await
		.unwrap();
	rig.vault
		.set("team/app", json!({ "key": "rotated-thrice-77aa" }));
	due().await;
	assert_eq!(queued().await, 0);
}

/// Only a stand-in: there is no live proof against Infisical yet (#418).
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn secret_providers_read_from_infisical_without_leaving_the_folder(db: PgPool) {
	let rig = Rig::new(db).await;
	let asked: Arc<Mutex<Vec<String>>> = Arc::default();
	let seen = asked.clone();
	let app = Router::new()
		.route(
			"/api/v1/auth/universal-auth/login",
			post(|| async { axum::Json(json!({ "accessToken": "t" })) }),
		)
		.fallback(get(move |OriginalUri(uri): OriginalUri| async move {
			seen.lock().unwrap().push(uri.to_string());
			axum::Json(if uri.path() == "/api/v3/secrets/raw" {
				json!({ "secrets": [] })
			} else {
				json!({ "secret": { "secretValue": VALUE, "version": 2 } })
			})
		}));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let made = ok(
		&rig.app,
		&rig.token,
		"POST",
		&format!("{}/secret-providers", rig.base()),
		json!({ "name": "inf", "kind": "infisical", "url": url, "client_id": "id",
			"project_id": "p1", "environment": "prod", "path": "/apps", "credential": "s",
			"assignments": [{ "project_id": rig.project }] }),
	)
	.await;
	assert_eq!(made["ok"], true, "{made}");
	asked.lock().unwrap().clear();
	rig.set("A", "${{secret.inf.web/SMTP PASSWORD?}}").await;
	assert_eq!(rig.deploy().await.2, None);
	assert_eq!(rig.sent()["A"], VALUE);
	assert_eq!(
		*asked.lock().unwrap(),
		[
			"/api/v3/secrets/raw/SMTP%20PASSWORD%3F?workspaceId=p1&environment=prod&secretPath=%2Fapps%2Fweb"
		]
	);
	rig.set("A", "${{secret.inf.../root}}").await;
	assert!(rig.deploy().await.2.unwrap().contains("not a reference"));
}
