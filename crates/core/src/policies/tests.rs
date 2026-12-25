//! The guardrails: host matching, every entry point refusing alike, layers and exceptions, and
//! a running application that keeps running. `cargo test -p podkit-core --lib -- policies`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use base64::Engine as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::hosts::{git_allowed, git_entry, registry_allowed, registry_entry};
use super::service::{self, Setting};
use super::{Kind, Resource, Rule, registry_of};
use crate::error::ServerError;
use crate::ids::{
	ApplicationId, BucketId, DatabaseId, EnvironmentId, ModelFileId, PreviewId, ProjectId,
	ServerId, TeamId, UserId, VolumeId,
};
use crate::jobs::{self, JobKind};
use crate::state::AppState;
use crate::tests::{call, db_test, seed_model, server_id, state, user_id, user_with_team};

#[test]
fn a_registry_is_compared_whole() {
	let list = ["ghcr.io", "docker.io", "reg.example.com:5000"].map(str::to_owned);
	for image in [
		"nginx",
		"nginx:1.27",
		"library/nginx@sha256:abc",
		"docker.io/library/nginx",
		"index.docker.io/library/nginx",
		"registry-1.docker.io/library/nginx",
		"DOCKER.IO/library/nginx",
		"ghcr.io/a/b",
		"GHCR.IO/a/b",
		"ghcr.io./a/b",
		"ghcr.io:443/a/b",
		"reg.example.com:5000/a",
	] {
		assert!(registry_allowed(&list, image), "{image}");
	}
	for image in [
		"quay.io/a/b",
		"ghcr.io.evil.com/a",
		"evil-ghcr.io/a",
		"sub.ghcr.io/a",
		"ghcr.io:5000/a",
		"reg.example.com/a",
		"reg.example.com:5001/a",
		"localhost/a",
		"localhost:5000/a",
		"127.0.0.1:5000/a",
		"docker://quay.io/a",
		"ghcr.io@evil.com/a",
	] {
		assert!(!registry_allowed(&list, image), "{image}");
	}
	assert_eq!(registry_of("Registry/a"), "registry");
	assert_eq!(
		registry_entry("https://Index.Docker.io/v1/").as_deref(),
		Some("docker.io")
	);
}

#[test]
fn a_git_host_is_read_from_every_form_of_address() {
	let list = [
		"github.com",
		"git.example.com:2222",
		"10.0.0.1",
		"[2001:db8::1]",
	]
	.map(str::to_owned);
	for url in [
		"https://github.com/a/b.git",
		"https://GitHub.com./a/b",
		"https://user:token@github.com/a/b",
		"https://github.com:443/a/b",
		"ssh://git@github.com:22/a/b",
		"git@github.com:a/b.git",
		"github.com:a/b",
		"ssh://git@git.example.com:2222/a",
		"http://10.0.0.1/a",
		"https://[2001:db8:0:0::1]/a",
		"git@[2001:db8::1]:a/b",
	] {
		assert!(git_allowed(&list, url), "{url}");
	}
	for url in [
		"https://evil.com/github.com",
		"https://github.com.evil.com/a",
		"https://notgithub.com/a",
		"https://github.com@evil.com/a",
		"https://evil.com#@github.com/a",
		"https://evil.com?@github.com/a",
		"https://evil.com\\@github.com/a",
		"https://github.com:8443/a",
		"ssh://git@git.example.com/a",
		"git@evil.com:github.com/a",
		"git@github.com@evil.com:a",
		"http://167772161/a",
		"ext::sh -c id",
		"file:///etc/passwd",
		"/srv/repo",
		"github.com",
	] {
		assert!(!git_allowed(&list, url), "{url}");
	}
	assert_eq!(
		git_entry("https://Git.Example.com:443/").as_deref(),
		Some("git.example.com")
	);
	assert_eq!(git_entry("git.example.com/team"), None);
}

/// Alice, the instance administrator, with a project `web` on an active server.
pub(super) struct Fx {
	pub(super) state: AppState,
	pub(super) app: Router,
	pub(super) db: PgPool,
	pub(super) token: String,
	pub(super) team: i64,
	pub(super) project: i64,
	pub(super) user: UserId,
	pub(super) server: i64,
	pub(super) environment: i64,
}

/// An image on a registry no test allows.
pub(super) const IMAGE: &str = "quay.io/someone/app:1";
pub(super) const REPO: &str = "https://git.elsewhere.test/a/b.git";

impl Fx {
	pub(super) async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let server = server_id(&db, team).await;
		let (status, body) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		assert!(status.is_success(), "{status} {body}");
		let project = body["id"].as_i64().unwrap();
		let environment = crate::environments::first(&db, ProjectId(project))
			.await
			.unwrap()
			.unwrap();
		Self {
			user: UserId(user_id(&db, "alice").await),
			environment: environment.0,
			state,
			app,
			db,
			token,
			team,
			project,
			server,
		}
	}

	pub(super) fn team(&self) -> TeamId {
		TeamId(self.team)
	}

	pub(super) fn project(&self) -> ProjectId {
		ProjectId(self.project)
	}

	pub(super) async fn send(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
		call(
			&self.app,
			method,
			&format!("/api/v1/teams/{}/{path}", self.team),
			Some(&self.token),
			Some(body),
		)
		.await
	}

	/// A call under the project; the message of the answer.
	pub(super) async fn refusal(&self, method: &str, path: &str, body: Value) -> String {
		let path = format!("projects/{}/{path}", self.project);
		let (status, body) = self.send(method, &path, body).await;
		assert!(!status.is_success(), "{path} was accepted: {body}");
		body.to_string()
	}

	pub(super) async fn rule(&self, rule: Rule, allowed: &[&str]) {
		let setting = Setting {
			enabled: true,
			allowed: allowed.iter().map(|&a| a.to_owned()).collect(),
		};
		service::set_team(&self.state, self.user, self.team(), rule, setting)
			.await
			.unwrap();
	}

	pub(super) async fn every_rule(&self) {
		self.rule(Rule::NoPublicDatabasePorts, &[]).await;
		self.rule(Rule::AllowedRegistries, &["allowed.test"]).await;
		self.rule(Rule::AllowedGitHosts, &["allowed.test"]).await;
		self.rule(Rule::NoPrivilegedContainerOptions, &[]).await;
		self.rule(Rule::RequireAccessRulesOnPublicApps, &[]).await;
	}

	pub(super) async fn created(&self, path: &str, body: Value) -> i64 {
		let path = format!("projects/{}/{path}", self.project);
		let (status, body) = self.send("POST", &path, body).await;
		assert!(status.is_success(), "{path}: {status} {body}");
		body["id"].as_i64().unwrap()
	}

	pub(super) async fn app(&self, slug: &str, image: &str) -> i64 {
		self.created(
			"applications",
			json!({ "name": slug, "slug": slug, "server_id": self.server,
				"container_port": 8080, "image": image }),
		)
		.await
	}

	pub(super) async fn database(&self) -> i64 {
		self.created(
			"databases",
			json!({ "name": "orders", "engine": "postgres", "server_id": self.server }),
		)
		.await
	}

	pub(super) async fn run_sql(&self, sql: &'static str, args: &[i64]) {
		let mut query = sqlx::query(sql);
		for arg in args {
			query = query.bind(arg);
		}
		query.execute(&self.db).await.unwrap();
	}

	/// A volume of a folder of the server.
	pub(super) async fn host_volume(&self) -> i64 {
		self.run_sql(
			"INSERT INTO volume_sources (id, name, server_id, root, isolation, read_only, relabel)
			VALUES (901, 'media', $1, '/srv/media', 'whole', FALSE, 'none')",
			&[self.server],
		)
		.await;
		self.run_sql(
			"INSERT INTO volumes (id, name, environment_id, server_id, label, standalone, source_id)
			VALUES (902, 'podkit-vol-902', $1, $2, 'media', TRUE, 901)",
			&[self.environment, self.server],
		)
		.await;
		902
	}
}

/// One way of creating or changing a resource, attempted with something a rule forbids; the
/// text of the refusal.
#[allow(clippy::too_many_lines, reason = "one arm per entry point")]
async fn attempt(f: &Fx, entry: &str, prepared: &Prepared) -> String {
	let (s, user, team, project) = (&f.state, f.user, f.team(), f.project());
	let app = ApplicationId(prepared.app);
	let stack = prepared.stack;
	match entry {
		"api: create application from an image" => {
			f.refusal(
				"POST",
				"applications",
				json!({ "name": "n", "slug": "n", "server_id": f.server,
					"container_port": 80, "image": IMAGE }),
			)
			.await
		}
		"api: create application from git" => {
			f.refusal(
				"POST",
				"applications",
				json!({ "name": "g", "slug": "g", "server_id": f.server,
					"container_port": 80, "repo_url": REPO }),
			)
			.await
		}
		"api: change the image of an application" => {
			f.refusal(
				"PATCH",
				&format!("applications/{}", prepared.app),
				json!({ "name": "shop", "slug": "shop", "container_port": 80, "image": IMAGE }),
			)
			.await
		}
		"mcp server" => {
			f.refusal(
				"POST",
				"mcp-servers",
				json!({ "name": "tool", "server_id": f.server, "image": IMAGE,
					"transport": "http" }),
			)
			.await
		}
		"iac apply" => {
			let file = format!(
				"version = 1\n[projects.web]\nname = \"web\"\n\
				[projects.web.environments.production]\nname = \"production\"\n\
				[projects.web.environments.production.apps.iac]\nserver = \"local\"\n\
				slug = \"iac\"\nimage = \"{IMAGE}\"\nport = 80\n"
			);
			f.refusal("POST", "apply", json!({ "file": file, "secrets": {} }))
				.await
		}
		"template" => {
			let body = crate::templates::service::DeployInput {
				name: None,
				inputs: BTreeMap::new(),
				model: None,
				registry: None,
			};
			let environment = Some(EnvironmentId(f.environment));
			crate::templates::service::deploy(
				s,
				user,
				team,
				project,
				environment,
				ServerId(f.server),
				"it-tools",
				body,
			)
			.await
			.expect_err("the template was deployed")
			.to_string()
		}
		"importer" => {
			let (url, _stub) = crate::tests::importers::serve(
				crate::importers::Source::Coolify,
				crate::tests::importers::COOLIFY,
			)
			.await;
			let (status, body) = f
				.send(
					"POST",
					"importers/coolify/apply",
					json!({ "url": url, "token": "right-token", "server": "local" }),
				)
				.await;
			assert!(!status.is_success(), "the import went through: {body}");
			body.to_string()
		}
		"api: create stack" => {
			f.refusal(
				"POST",
				"stacks",
				json!({ "name": "s2", "server_id": f.server,
					"compose_yaml": format!("services:\n  w:\n    image: {IMAGE}\n") }),
			)
			.await
		}
		"api: change a stack" => {
			f.refusal(
				"PATCH",
				&format!("stacks/{stack}"),
				json!({ "compose_yaml": format!("services:\n  w:\n    image: {IMAGE}\n") }),
			)
			.await
		}
		"clone" => crate::environments::clone::service::clone(
			s,
			user,
			team,
			project,
			EnvironmentId(prepared.source),
			crate::environments::clone::service::Input {
				name: "copy".to_owned(),
				slug: "copy".to_owned(),
				options: crate::environments::clone::Options::default(),
			},
		)
		.await
		.expect_err("the clone was made")
		.to_string(),
		"custom model engine" => {
			f.refusal(
				"POST",
				"models",
				json!({ "name": "own", "model_files_id": prepared.model_files, "engine": "custom",
					"image": IMAGE, "port": 8000, "gpu": false, "extra_args": [],
					"memory_limit_mb": 512 }),
			)
			.await
		}
		"scheduled task" => {
			use crate::cron::service::{CreateInput, create};
			let input = CreateInput {
				environment: EnvironmentId(f.environment),
				name: "nightly".to_owned(),
				kind: crate::cron::Kind::Container,
				application: None,
				server: Some(ServerId(f.server)),
				image: Some(IMAGE.to_owned()),
				command: "true".to_owned(),
				schedule: "0 3 * * *".to_owned(),
				timezone: "UTC".to_owned(),
				timeout_s: 60,
				concurrency: crate::cron::Concurrency::Skip,
				max_retries: 0,
				retry_backoff_s: 60,
				enabled: true,
			};
			create(&f.db, user, team, project, input)
				.await
				.expect_err("the task was made")
				.to_string()
		}
		"sandbox" => {
			let (status, body) = f.send("POST", "sandboxes", json!({ "image": IMAGE })).await;
			assert!(!status.is_success(), "{body}");
			body.to_string()
		}
		"static site builder image" => {
			let input = crate::builds::service::AppInput {
				build_server: String::new(),
				cache: true,
				strategy: "static".to_owned(),
				dockerfile_path: String::new(),
				static_site: Some(crate::builds::StaticSettings {
					builder_image: IMAGE.to_owned(),
					build_command: String::new(),
					output_dir: ".".to_owned(),
					spa: false,
				}),
			};
			let site = ApplicationId(prepared.site);
			crate::builds::service::save_app(s, user, team, project, site, &input)
				.await
				.expect_err("the settings were saved")
				.to_string()
		}
		"git provider" => {
			let (status, body) = f
				.send(
					"POST",
					"git-providers",
					json!({ "kind": "gitea", "name": "g", "base_url": "https://git.elsewhere.test",
						"token": "t" }),
				)
				.await;
			assert!(!status.is_success(), "{body}");
			body.to_string()
		}
		"api: create database with a public port" => {
			f.refusal(
				"POST",
				"databases",
				json!({ "name": "p", "engine": "postgres", "server_id": f.server,
					"public_port": 15432 }),
			)
			.await
		}
		"api: publish a database" => {
			f.refusal(
				"PUT",
				&format!("databases/{}/settings", prepared.database),
				json!({ "public_port": 15433 }),
			)
			.await
		}
		"publish a connection pooler" => crate::databases::pooler::configure(
			s,
			user,
			team,
			project,
			DatabaseId(prepared.database),
			crate::databases::pooler::PoolerInput {
				mode: crate::databases::pooler::PoolMode::default(),
				pool_size: None,
				max_client_conn: None,
				public_port: Some(16432),
			},
		)
		.await
		.expect_err("the pooler was published")
		.to_string(),
		"make a bucket public" => crate::buckets::service::expose(
			s,
			user,
			team,
			project,
			BucketId(prepared.bucket),
			crate::buckets::service::Exposure {
				public: crate::buckets::Public::Api,
				domain: "files.example.com".to_owned(),
				prefix: String::new(),
			},
		)
		.await
		.expect_err("the bucket was exposed")
		.to_string(),
		"attach a folder of the server" => crate::volumes::service::attach(
			&f.db,
			user,
			team,
			project,
			app,
			VolumeId(prepared.volume),
			"/media",
			false,
		)
		.await
		.expect_err("the folder was attached")
		.to_string(),
		"compose capability" => {
			f.refusal(
				"POST",
				"stacks",
				json!({ "name": "cap", "server_id": f.server, "compose_yaml":
					"services:\n  w:\n    image: allowed.test/w\n    cap_add: [NET_ADMIN]\n" }),
			)
			.await
		}
		"domain on an open application" => {
			f.refusal(
				"POST",
				&format!("applications/{}/domains", prepared.app),
				json!({ "hostname": "shop.example.com" }),
			)
			.await
		}
		"put an internal application back online" => {
			let inner = ApplicationId(prepared.internal);
			crate::access_rules::service::set_internal(&f.db, user, team, project, inner, false)
				.await
				.expect_err("it was put online")
				.to_string()
		}
		"bundle import" => import(f, prepared.bundle.clone()).await,
		"podkit up" => crate::uploads::service::upload(
			s,
			user,
			team,
			project,
			ApplicationId(prepared.upload),
			(axum::body::Body::from(vec![0x1f, 0x8b]), None),
		)
		.await
		.expect_err("the upload was taken")
		.to_string(),
		"promotion" => crate::deployments::promote::promote(
			s,
			user,
			team,
			project,
			ApplicationId(prepared.staging),
			EnvironmentId(f.environment),
			None,
		)
		.await
		.expect_err("it was promoted")
		.to_string(),
		"preview" => preview(f, prepared.site).await,
		other => panic!("no attempt for {other}"),
	}
}

/// A preview of the git application `site`, as a pull request makes it.
async fn preview(f: &Fx, site: i64) -> String {
	f.run_sql(
		"INSERT INTO previews (id, team_id, project_id, application_id, number, state)
		VALUES (500, $1, $2, $3, 7, 'queued')",
		&[f.team, f.project, site],
	)
	.await;
	let preview = crate::previews::find_by_id(&f.db, PreviewId(500))
		.await
		.unwrap()
		.unwrap();
	let app = crate::applications::find_by_id(&f.db, ApplicationId(site))
		.await
		.unwrap()
		.unwrap();
	let settings = crate::previews::Settings {
		enabled: true,
		..crate::previews::Settings::default()
	};
	crate::previews::build::make(&f.state, &preview, &app, &settings)
		.await
		.expect_err("the preview was made")
		.to_string()
}

/// `shop-staging` in a `staging` environment, with a deployment that runs.
async fn staging_app(f: &Fx) -> i64 {
	let environment = f
		.created(
			"environments",
			json!({ "name": "staging", "slug": "staging" }),
		)
		.await;
	let app = f
		.created(
			"applications",
			json!({ "name": "shop staging", "slug": "shop-staging", "server_id": f.server,
				"environment_id": environment, "container_port": 80, "image": "nginx:1" }),
		)
		.await;
	let deployment = crate::deployments::insert(
		&f.db,
		ApplicationId(app),
		None,
		None,
		Some("nginx@sha256:a"),
	)
	.await
	.unwrap();
	f.run_sql(
		"UPDATE deployments SET status = 'running' WHERE id = $1",
		&[deployment.id.0],
	)
	.await;
	app
}

const PASSPHRASE: &str = "correct horse battery";

/// The bundle of a project of its own with one image application; the project is then gone.
async fn bundle(f: &Fx) -> Vec<u8> {
	let (status, project) = f
		.send("POST", "projects", json!({ "name": "bun", "slug": "bun" }))
		.await;
	assert!(status.is_success(), "{status} {project}");
	let project = project["id"].as_i64().unwrap();
	let (status, body) = f
		.send(
			"POST",
			&format!("projects/{project}/applications"),
			json!({ "name": "bunweb", "slug": "bunweb", "server_id": f.server,
				"container_port": 80, "image": "nginx:1" }),
		)
		.await;
	assert!(status.is_success(), "{status} {body}");
	let request = Request::post(format!(
		"/api/v1/teams/{}/projects/{project}/bundle-export",
		f.team
	))
	.header(header::AUTHORIZATION, format!("Bearer {}", f.token))
	.header(header::CONTENT_TYPE, "application/json")
	.body(Body::from(
		json!({ "passphrase": PASSPHRASE, "stop": false }).to_string(),
	))
	.unwrap();
	let response = f.app.clone().oneshot(request).await.unwrap();
	let status = response.status();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
		.await
		.unwrap();
	assert_eq!(
		status,
		StatusCode::OK,
		"{}",
		String::from_utf8_lossy(&bytes)
	);
	f.run_sql("DELETE FROM applications WHERE project_id = $1", &[project])
		.await;
	f.run_sql("DELETE FROM projects WHERE id = $1", &[project])
		.await;
	bytes.to_vec()
}

async fn import(f: &Fx, bundle: Vec<u8>) -> String {
	let choices = base64::engine::general_purpose::STANDARD
		.encode(json!({ "passphrase": PASSPHRASE, "servers": { "local": "local" } }).to_string());
	let request = Request::post(format!("/api/v1/teams/{}/bundles/apply", f.team))
		.header(header::AUTHORIZATION, format!("Bearer {}", f.token))
		.header("x-podkit-bundle", choices)
		.body(Body::from(bundle))
		.unwrap();
	let response = f.app.clone().oneshot(request).await.unwrap();
	let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
		.await
		.unwrap();
	String::from_utf8_lossy(&bytes).into_owned()
}

/// What the attempts that change something need to change.
struct Prepared {
	app: i64,
	/// A git application.
	site: i64,
	/// An internal only application.
	internal: i64,
	/// An application made by `podkit up`, built in a static site image.
	upload: i64,
	/// `shop-staging`, running in another environment.
	staging: i64,
	/// A bundle of a project with an image application.
	bundle: Vec<u8>,
	stack: i64,
	database: i64,
	bucket: i64,
	volume: i64,
	model_files: i64,
	source: i64,
}

const ENTRY_POINTS: &[(&str, &str)] = &[
	(
		"api: create application from an image",
		"allowed_registries",
	),
	("api: create application from git", "allowed_git_hosts"),
	(
		"api: change the image of an application",
		"allowed_registries",
	),
	("mcp server", "allowed_registries"),
	("iac apply", "allowed_registries"),
	("template", "allowed_registries"),
	// The export publishes a database, which is made first.
	("importer", "no_public_database_ports"),
	("api: create stack", "allowed_registries"),
	("api: change a stack", "allowed_registries"),
	("clone", "allowed_registries"),
	("custom model engine", "allowed_registries"),
	("scheduled task", "allowed_registries"),
	("sandbox", "allowed_registries"),
	("static site builder image", "allowed_registries"),
	("git provider", "allowed_git_hosts"),
	(
		"api: create database with a public port",
		"no_public_database_ports",
	),
	("api: publish a database", "no_public_database_ports"),
	("publish a connection pooler", "no_public_database_ports"),
	("make a bucket public", "no_public_database_ports"),
	(
		"attach a folder of the server",
		"no_privileged_container_options",
	),
	("compose capability", "no_privileged_container_options"),
	(
		"domain on an open application",
		"require_access_rules_on_public_apps",
	),
	(
		"put an internal application back online",
		"require_access_rules_on_public_apps",
	),
];

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_entry_point_refuses_with_the_rule_name(db: PgPool) {
	let f = Fx::new(db).await;
	// Made before any rule.
	let shop = f.app("shop", "nginx:1").await;
	let stack = f
		.created(
			"stacks",
			json!({ "name": "old", "server_id": f.server,
				"compose_yaml": "services:\n  w:\n    image: nginx:1\n" }),
		)
		.await;
	let database = f.database().await;
	let volume = f.host_volume().await;
	f.run_sql(
		"INSERT INTO volumes (id, name, environment_id, server_id, label, standalone)
		VALUES (77, 'podkit-vol-77', $1, $2, 'assets-data', TRUE)",
		&[f.environment, f.server],
	)
	.await;
	f.run_sql(
		"INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
			access_key_id, secret_key, rpc_secret, web_alias)
		VALUES (78, $1, $2, 77, 'assets', 10, 'k', 'x', 'x', 'w')",
		&[f.environment, f.server],
	)
	.await;
	seed_model(&f.db, f.team, f.project, "seed", "stopped", None).await;
	let model_files: i64 = sqlx::query_scalar("SELECT id FROM model_files")
		.fetch_one(&f.db)
		.await
		.unwrap();
	let site = f
		.created(
			"applications",
			json!({ "name": "site", "slug": "site", "server_id": f.server,
				"container_port": 80, "repo_url": "https://git.elsewhere.test/site.git" }),
		)
		.await;
	let internal = f.app("inner", "nginx:1").await;
	crate::access_rules::service::set_internal(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(internal),
		true,
	)
	.await
	.unwrap();
	let upload = f
		.created(
			"applications",
			json!({ "name": "up", "slug": "up", "server_id": f.server, "container_port": 80,
				"upload": true, "build_strategy": "static" }),
		)
		.await;
	let staging = staging_app(&f).await;
	let bundle = bundle(&f).await;
	let prepared = Prepared {
		upload,
		staging,
		bundle,
		app: shop,
		site,
		internal,
		stack,
		database,
		bucket: 78,
		volume,
		model_files: ModelFileId(model_files).0,
		source: f.environment,
	};
	f.every_rule().await;

	for (entry, rule) in ENTRY_POINTS {
		let refusal = attempt(&f, entry, &prepared).await;
		let expected = format!("Blocked by team policy {rule}");
		assert!(refusal.contains(&expected), "{entry}: {refusal}");
	}
}

/// The tables whose new rows a rule judges.
const INSERTED: [&str; 13] = [
	"applications",
	"databases",
	"database_poolers",
	"stacks",
	"models",
	"cron_tasks",
	"git_providers",
	"sandboxes",
	"buckets",
	"volume_mounts",
	"app_static_site",
	"access_rules",
	"access_users",
];

/// The columns facts are read from: a write of one of them can turn something on.
const UPDATED: [(&str, &[&str]); 9] = [
	("applications", &["image", "repo_url", "build_strategy"]),
	("databases", &["public_port"]),
	("database_poolers", &["public_port", "enabled"]),
	("stacks", &["compose_yaml"]),
	("stack_services", &["domain"]),
	("buckets", &["public"]),
	("cron_tasks", &["image", "enabled"]),
	("app_static_site", &["builder_image"]),
	("access_rules", &["internal_only", "allow_cidrs"]),
];

/// Every writer of a judged row or column, and why no rule is skipped there.
const WRITERS: &[(&str, &str)] = &[
	(
		"previews/protect.rs delete access_users",
		"replaced by the source's",
	),
	("applications/mod.rs insert applications", "takes a Cleared"),
	("applications/mod.rs update applications", "takes a Cleared"),
	("databases/mod.rs insert databases", "takes a Cleared"),
	("databases/mod.rs update databases", "takes a Cleared"),
	("stacks/mod.rs insert stacks", "takes a Cleared"),
	("stacks/mod.rs update stacks", "takes a Cleared"),
	(
		"stacks/mod.rs update stack_services",
		"set_domain checks before it",
	),
	("models/mod.rs insert models", "takes a Cleared"),
	(
		"builds/service.rs update applications",
		"a git build strategy; check_builder covers static",
	),
	("builds/mod.rs insert app_static_site", "check_builder"),
	(
		"databases/pooler.rs insert database_poolers",
		"configure checks the port; copy sets none",
	),
	(
		"databases/pooler.rs update database_poolers",
		"turns a pooler off",
	),
	(
		"buckets/service.rs insert buckets",
		"check_mount; a new bucket is not public",
	),
	(
		"buckets/run.rs update buckets",
		"reads `public` in a condition",
	),
	(
		"buckets/service.rs update buckets",
		"expose checks what it opens",
	),
	("cron/store.rs insert cron_tasks", "service::create checks"),
	(
		"cron/store.rs update cron_tasks",
		"service::update checks with check_image",
	),
	(
		"git_providers/mod.rs insert git_providers",
		"the two creates check",
	),
	(
		"sandboxes/service.rs insert sandboxes",
		"create and guard::sandbox check",
	),
	(
		"volumes/mod.rs insert volume_mounts",
		"attach checks; a clone only shares read-only",
	),
	(
		"access_rules/mod.rs insert access_rules",
		"save and set_internal check under the row lock",
	),
	(
		"access_rules/mod.rs insert access_users",
		"a user only protects",
	),
	(
		"access_rules/mod.rs delete access_users",
		"remove_user checks under the row lock",
	),
	(
		"environments/clone/copy.rs insert app_static_site",
		"check_copy",
	),
	(
		"environments/clone/copy.rs insert access_rules",
		"copies the source's protection",
	),
	(
		"environments/clone/copy.rs insert access_users",
		"copies the source's protection",
	),
	(
		"jobs/mod.rs insert databases",
		"a backfill of a column no rule reads",
	),
	(
		"environments/clone/tests/live.rs insert applications",
		"test fixture",
	),
	("networks/tests/live.rs insert models", "test fixture"),
	(
		"tests/infrastructure_ui.rs insert applications",
		"test fixture",
	),
];

/// Whether the SQL `statement` sets `column`.
fn sets(statement: &str, column: &str) -> bool {
	statement.match_indices(column).any(|(at, _)| {
		!statement[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
			&& statement[at + column.len()..].trim_start().starts_with('=')
	})
}

fn writes_of(name: &str, text: &str, found: &mut BTreeSet<String>) {
	let word = |rest: &str| -> String {
		rest.chars()
			.take_while(|c| c.is_ascii_lowercase() || *c == '_')
			.collect()
	};
	for after in text.split("INSERT INTO ").skip(1) {
		let table = word(after);
		if INSERTED.contains(&table.as_str()) {
			found.insert(format!("{name} insert {table}"));
		}
	}
	for after in text.split("DELETE FROM access_users").skip(1) {
		// Deleting one by one takes protection away; a row's cascade does not.
		if after.trim_start().starts_with("WHERE") {
			found.insert(format!("{name} delete access_users"));
		}
	}
	for after in text.split("UPDATE ").skip(1) {
		let table = word(after);
		let statement = after.split('"').next().unwrap_or_default();
		let judged = UPDATED
			.iter()
			.any(|(t, columns)| *t == table && columns.iter().any(|c| sets(statement, c)));
		if judged {
			found.insert(format!("{name} update {table}"));
		}
	}
}

/// A new writer fails here until it is listed with its reason, and one that can turn a fact on
/// is listed once it calls [`super::check`]: add it to [`ENTRY_POINTS`] too.
#[test]
fn every_writer_of_a_judged_row_is_listed() {
	fn walk(dir: &std::path::Path, root: &std::path::Path, found: &mut BTreeSet<String>) {
		for entry in std::fs::read_dir(dir).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				walk(&path, root, found);
				continue;
			}
			let name = path
				.strip_prefix(root)
				.unwrap()
				.to_string_lossy()
				.into_owned();
			if path.extension().is_none_or(|e| e != "rs") || name.starts_with("policies/") {
				continue;
			}
			writes_of(&name, &std::fs::read_to_string(&path).unwrap(), found);
		}
	}
	let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
	let mut found = BTreeSet::new();
	walk(&root, &root, &mut found);
	let listed: BTreeSet<String> = WRITERS.iter().map(|&(w, _)| w.to_owned()).collect();
	// Seeds of test modules are no entry point.
	found.retain(|w| {
		listed.contains(w)
			|| !(w.starts_with("tests/") || w.contains("/tests") || w.contains("_tests"))
	});
	let unlisted: Vec<_> = found.difference(&listed).collect();
	assert!(unlisted.is_empty(), "unlisted writers: {unlisted:?}");

	// The scan sees an update of a fact's column, however it is written.
	let mut seen = BTreeSet::new();
	writes_of(
		"new.rs",
		r#"sqlx::query("UPDATE applications SET name = $2, image=$3 WHERE id = $1")"#,
		&mut seen,
	);
	assert_eq!(
		seen.into_iter().collect::<Vec<_>>(),
		["new.rs update applications"]
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_can_only_tighten_and_an_exception_lifts_one_resource(db: PgPool) {
	let f = Fx::new(db).await;
	let registries = |list: &[&str]| Setting {
		enabled: true,
		allowed: list.iter().map(|&a| a.to_owned()).collect(),
	};
	let rule = Rule::AllowedRegistries;
	service::set_instance(
		&f.state,
		f.user,
		rule,
		registries(&["docker.io", "ghcr.io"]),
	)
	.await
	.unwrap();
	for looser in [registries(&["docker.io", "quay.io"]), Setting::default()] {
		let refused = service::set_team(&f.state, f.user, f.team(), rule, looser)
			.await
			.unwrap_err();
		assert!(matches!(refused, ServerError::Validation(_)), "{refused}");
	}
	service::set_team(&f.state, f.user, f.team(), rule, registries(&["docker.io"]))
		.await
		.unwrap();
	service::set_team(
		&f.state,
		f.user,
		f.team(),
		rule,
		registries(&["docker.io", "ghcr.io"]),
	)
	.await
	.unwrap();

	// Bob is no instance administrator, however he asks.
	let (bob, _) = user_with_team(&f.app, "bob").await;
	let (status, body) = call(
		&f.app,
		"PUT",
		"/api/v1/instance/policies/allowed_registries",
		Some(&bob),
		Some(json!({ "enabled": false })),
	)
	.await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

	let one = f.app("one", "nginx:1").await;
	let two = f.app("two", "nginx:1").await;
	let change = |app: i64, slug: &str| {
		(
			format!("applications/{app}"),
			json!({ "name": slug, "slug": slug, "container_port": 80, "image": IMAGE }),
		)
	};
	let resource = Resource::new(Kind::Application, one);
	let no_reason = service::grant(&f.state, f.user, f.team(), resource, rule, " ").await;
	assert!(matches!(no_reason, Err(ServerError::Validation(_))));
	service::grant(&f.state, f.user, f.team(), resource, rule, "vendor image")
		.await
		.unwrap();
	let (path, body) = change(one, "one");
	let path = format!("projects/{}/{path}", f.project);
	let (status, answer) = f.send("PATCH", &path, body).await;
	assert_eq!(status, StatusCode::OK, "{answer}");
	let (path, body) = change(two, "two");
	let refused = f.refusal("PATCH", &path, body).await;
	assert!(
		refused.contains("Blocked by instance policy allowed_registries"),
		"{refused}"
	);
	let reason: String = sqlx::query_scalar(
		"SELECT diff->>'reason' FROM audit_events WHERE action = 'policy.exception.grant'",
	)
	.fetch_one(&f.db)
	.await
	.unwrap();
	assert_eq!(reason, "vendor image");
	let view = service::view(&f.state, f.user, f.team()).await.unwrap();
	assert_eq!(view.exceptions.len(), 1);
	assert!(view.violations.is_empty(), "{:?}", view.violations);
}

/// An agent that deploys whatever it is sent, and counts what it was sent.
pub(super) fn serve_agent(state: &AppState) -> Arc<Mutex<Vec<Value>>> {
	let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
	let recorder = seen.clone();
	let agent = Router::new()
		.route(
			"/v1/health",
			get(|| async {
				axum::Json(proto::Health {
					version: "0.1.0".to_owned(),
					podman_version: "6.0.0".to_owned(),
					features: proto::FEATURES.iter().map(|f| (*f).to_owned()).collect(),
					rootless: None,
					egress: None,
					runtimes: Vec::new(),
					default_runtime: None,
					unfiltered_routes: Vec::new(),
				})
			}),
		)
		.route(
			"/v1/deploy",
			post(move |body: axum::body::Bytes| async move {
				let spec: Value = serde_json::from_slice(&body).unwrap();
				let reference = spec["source"]["reference"].as_str().unwrap_or_default();
				// A digest per tag; a local image is what it was sent as.
				let image = match reference {
					r if spec["source"]["pull"] == false => r.to_owned(),
					r if r.ends_with(":2") => "docker.io/library/nginx@sha256:two".to_owned(),
					_ => "docker.io/library/nginx@sha256:one".to_owned(),
				};
				let done = if reference.ends_with(":broken") {
					json!({ "type": "failed", "message": "it did not start" })
				} else {
					json!({ "type": "deployed", "container_id": "c", "image": image,
						"commit_sha": null })
				};
				recorder.lock().unwrap().push(spec);
				(
					[(header::CONTENT_TYPE, "application/x-ndjson")],
					format!("{done}\n"),
				)
					.into_response()
			}),
		)
		.fallback(|| async { axum::Json(json!({ "max_connections": 100 })) });
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
	seen
}

/// Runs the job of the deployment `queued` as the worker does; why it failed, if it did.
pub(super) async fn run(f: &Fx, queued: crate::deployments::Deployment) -> Result<(), String> {
	let job = jobs::latest_for(&f.db, JobKind::Deploy, queued.id.0)
		.await
		.unwrap()
		.unwrap();
	let mut log = f.state.logs.open(job.id).await.unwrap();
	let result =
		crate::deployments::run::run(&f.state, &job, &CancellationToken::new(), &mut log).await;
	log.finish().await;
	if let Err(failure) = &result {
		jobs::fail_target(&f.state, job.kind, job.target_id, failure).await;
	}
	f.run_sql(
		"UPDATE jobs SET status = 'succeeded' WHERE id = $1",
		&[job.id.0],
	)
	.await;
	result.map_err(|e| format!("{e:?}"))
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_running_application_keeps_running_and_refuses_its_next_deploy(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let id = f.app("shop", "nginx:1").await;
	let app = crate::applications::find_by_id(&f.db, ApplicationId(id))
		.await
		.unwrap()
		.unwrap();
	let queue = |reuse| {
		let (state, app) = (&f.state, &app);
		async move {
			crate::deployments::queue(state, app, None, reuse)
				.await
				.unwrap()
		}
	};
	let first = queue(None).await;
	run(&f, first.clone()).await.unwrap();
	f.rule(Rule::AllowedRegistries, &["allowed.test"]).await;

	let refused = run(&f, queue(None).await).await.unwrap_err();
	assert!(
		refused.contains("Blocked by team policy allowed_registries"),
		"{refused}"
	);
	assert_eq!(seen.lock().unwrap().len(), 1, "the agent was asked");

	// A restart puts the image that ran back up.
	let ran = crate::deployments::find_by_id(&f.db, first.id)
		.await
		.unwrap()
		.unwrap();
	run(&f, queue(Some(&ran)).await).await.unwrap();
	assert_eq!(seen.lock().unwrap().len(), 2);

	let view = service::view(&f.state, f.user, f.team()).await.unwrap();
	let listed: Vec<_> = view.violations.iter().map(|v| (v.id, v.rule)).collect();
	assert_eq!(listed, [(id, Rule::AllowedRegistries)]);
}
