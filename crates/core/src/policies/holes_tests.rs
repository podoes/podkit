//! The ways around the guardrails that must stay shut, and what they must never refuse.
//! `cargo test -p podkit-core --lib -- policies`.

use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::tests::{Fx, IMAGE, run, serve_agent};
use super::{Rule, protected};
use crate::applications::Application;
use crate::deployments::{self, Deployment};
use crate::ids::{
	ApplicationId, BucketId, DatabaseId, EnvironmentId, ModelId, PreviewId, ServerId,
};
use crate::jobs::{self, JobKind};
use crate::tests::{db_test, seed_model};

const BLOCKED: &str = "Blocked by team policy ";

fn blocked(text: &str, rule: Rule) {
	assert!(text.contains(&format!("{BLOCKED}{}", rule.key())), "{text}");
}

impl Fx {
	async fn found(&self, app: i64) -> Application {
		crate::applications::find_by_id(&self.db, ApplicationId(app))
			.await
			.unwrap()
			.unwrap()
	}

	/// Queues a deploy and runs it.
	async fn deploy(&self, app: i64) -> (Deployment, Result<(), String>) {
		let queued = deployments::queue(&self.state, &self.found(app).await, None, None)
			.await
			.unwrap();
		let result = run(self, queued.clone()).await;
		let after = deployments::find_by_id(&self.db, queued.id)
			.await
			.unwrap()
			.unwrap();
		(after, result)
	}

	/// What a restart or a rollback to `target` does.
	async fn again(&self, app: i64, target: &Deployment) -> Result<(), String> {
		let queued = deployments::queue(&self.state, &self.found(app).await, None, Some(target))
			.await
			.unwrap();
		run(self, queued).await
	}

	/// A move or a failover: the application stands on a server that has nothing of it.
	async fn moved(&self, app: i64, failover: bool) -> Result<(), String> {
		let found = self.found(app).await;
		let queued = if failover {
			deployments::queue_for_failover(&self.state, &found).await
		} else {
			deployments::queue_for_move(&self.state, &found, None, None).await
		};
		run(self, queued.unwrap()).await
	}

	async fn internal(&self, app: i64, internal: bool) -> Result<(), crate::error::ServerError> {
		crate::access_rules::service::set_internal(
			&self.db,
			self.user,
			self.team(),
			self.project(),
			ApplicationId(app),
			internal,
		)
		.await
	}

	async fn save_access(&self, app: i64, allow: &str, deny: &str) -> Result<(), String> {
		let input = crate::access_rules::service::RulesInput {
			allow: allow.to_owned(),
			deny: deny.to_owned(),
			..Default::default()
		};
		crate::access_rules::service::save(
			&self.db,
			self.user,
			self.team(),
			self.project(),
			ApplicationId(app),
			&input,
		)
		.await
		.map_err(|e| e.to_string())
	}
}

fn sent(seen: &std::sync::Mutex<Vec<Value>>) -> usize {
	seen.lock().unwrap().len()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_promotion_is_judged_on_the_image_it_brings(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let source = f.app("src", IMAGE).await;
	let (ran, result) = f.deploy(source).await;
	result.unwrap();
	let target = f.found(f.app("dst", "allowed.test/app:1").await).await;
	// Queued while there was no rule.
	let early = deployments::queue_promotion(&f.state, &target, f.user, &ran, "staging")
		.await
		.unwrap();
	f.rule(Rule::AllowedRegistries, &["allowed.test"]).await;

	let refused = run(&f, early).await.unwrap_err();
	blocked(&refused, Rule::AllowedRegistries);
	assert_eq!(sent(&seen), 1, "the image reached the agent");
	let queued = deployments::queue_promotion(&f.state, &target, f.user, &ran, "staging")
		.await
		.unwrap_err();
	blocked(&queued.to_string(), Rule::AllowedRegistries);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn turning_something_off_or_tighter_is_never_refused(db: PgPool) {
	use crate::cron::service::{CreateInput, create, set_enabled};
	use crate::databases::service::{SettingsInput, update_settings};
	let f = Fx::new(db).await;
	let app = f.app("shop", "nginx:1").await;
	let database = f
		.created(
			"databases",
			json!({ "name": "p", "engine": "postgres", "server_id": f.server, "public_port": 15432 }),
		)
		.await;
	let stack = f
		.created(
			"stacks",
			json!({ "name": "s", "server_id": f.server, "compose_yaml":
				"services:\n  w:\n    image: nginx:1\n    ports: [\"5432:5432\", \"3306:3306\"]\n" }),
		)
		.await;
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
	let task = create(&f.db, f.user, f.team(), f.project(), input)
		.await
		.unwrap();
	f.every_rule().await;

	let pause = |enabled| set_enabled(&f.db, f.user, f.team(), f.project(), task.id, enabled);
	pause(false).await.expect("pausing was refused");
	blocked(
		&pause(true).await.unwrap_err().to_string(),
		Rule::AllowedRegistries,
	);

	// An open application stays open, made stricter or not; closing it is allowed.
	f.save_access(app, "", "192.0.2.0/24").await.unwrap();
	f.internal(app, true).await.unwrap();
	blocked(
		&f.internal(app, false).await.unwrap_err().to_string(),
		Rule::RequireAccessRulesOnPublicApps,
	);

	let settings = |public_port, backup_keep| {
		let body = SettingsInput {
			public_port,
			memory_limit_mb: None,
			cpu_limit: None,
			backup_target_id: None,
			backup_schedule: None,
			backup_keep: Some(backup_keep),
			pitr_enabled: None,
			pitr_base_schedule: None,
		};
		update_settings(
			&f.state,
			f.user,
			f.team(),
			f.project(),
			DatabaseId(database),
			body,
		)
	};
	settings(Some(15432), 3).await.expect("the port was there");
	blocked(
		&settings(Some(15433), 3).await.unwrap_err().to_string(),
		Rule::NoPublicDatabasePorts,
	);
	settings(None, 3)
		.await
		.expect("removing the port was refused");

	let (status, body) = f
		.send(
			"PATCH",
			&format!("projects/{}/stacks/{stack}", f.project),
			json!({ "compose_yaml":
				"services:\n  w:\n    image: nginx:1\n    ports: [\"5432:5432\"]\n" }),
		)
		.await;
	assert!(status.is_success(), "{status} {body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_restart_keeps_what_ran_and_judges_what_was_only_saved(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = f.app("shop", "nginx:1").await;
	f.internal(app, true).await.unwrap();
	let (ran, result) = f.deploy(app).await;
	result.unwrap();
	// Saved and never deployed: a folder of the server, and public again with no access rule.
	let volume = f.host_volume().await;
	crate::volumes::service::attach(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		crate::ids::VolumeId(volume),
		"/media",
		false,
	)
	.await
	.unwrap();
	f.internal(app, false).await.unwrap();
	f.every_rule().await;

	let refused = f.again(app, &ran).await.unwrap_err();
	assert!(refused.contains(BLOCKED), "{refused}");
	assert_eq!(sent(&seen), 1, "the agent was asked");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_rollback_a_move_and_a_failover_of_what_ran_are_never_refused(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = f.app("shop", "nginx:1").await;
	let (first, result) = f.deploy(app).await;
	result.unwrap();
	f.deploy(app).await.1.unwrap();
	f.every_rule().await;

	f.again(app, &first).await.expect("rollback");
	f.moved(app, false).await.expect("move");
	f.moved(app, true).await.expect("failover");
	assert_eq!(sent(&seen), 5);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failover_pulls_the_digest_that_ran(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = f.app("shop", "nginx:1").await;
	f.deploy(app).await.1.unwrap();
	// Saved and never deployed, then the rule.
	f.run_sql(
		"UPDATE applications SET image = 'quay.io/other:1' WHERE id = $1",
		&[app],
	)
	.await;
	f.every_rule().await;

	for failover in [true, false] {
		f.moved(app, failover).await.unwrap();
		let source = seen.lock().unwrap().last().unwrap()["source"].clone();
		assert_eq!(source["reference"], "nginx@sha256:one", "{source}");
		assert_eq!(source["pull"], true);
	}

	// With no digest to pin, the application's image is judged as it is.
	f.run_sql(
		"UPDATE deployments SET image_tag = 'nginx:1' WHERE application_id = $1",
		&[app],
	)
	.await;
	blocked(
		&f.moved(app, true).await.unwrap_err(),
		Rule::AllowedRegistries,
	);
}

/// Runs the job of `kind` for `target` as the worker would, for at most two seconds: what the
/// agent was sent is what counts.
async fn job(f: &Fx, kind: JobKind, target: i64) -> jobs::Job {
	jobs::latest_for(&f.db, kind, target)
		.await
		.unwrap()
		.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_and_its_pooler_keep_the_port_they_ran_with(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let database = f
		.created(
			"databases",
			json!({ "name": "p", "engine": "postgres", "server_id": f.server, "public_port": 15432 }),
		)
		.await;
	let provision = job(&f, JobKind::DatabaseProvision, database).await;
	let run = async || {
		let mut log = f.state.logs.open(provision.id).await.unwrap();
		let cancel = CancellationToken::new();
		let result = crate::databases::run::run(&f.state, &provision, &cancel, &mut log).await;
		log.finish().await;
		result.map_err(|e| format!("{e:?}"))
	};
	run().await.unwrap();
	let input = crate::databases::pooler::PoolerInput {
		mode: crate::databases::pooler::PoolMode::default(),
		pool_size: None,
		max_client_conn: None,
		public_port: Some(16432),
	};
	let (id, user, team) = (DatabaseId(database), f.user, f.team());
	crate::databases::pooler::configure(&f.state, user, team, f.project(), id, input)
		.await
		.unwrap();
	let server = crate::servers::find(&f.db, ServerId(f.server))
		.await
		.unwrap()
		.unwrap();
	let client = f.state.agents.client(&f.state, &server).await.unwrap();
	crate::databases::pooler::converge(&f.state, 1, id, &client)
		.await
		.unwrap();
	f.every_rule().await;

	run().await.expect("the database was taken down");
	crate::databases::pooler::converge(&f.state, 2, id, &client)
		.await
		.expect("the pooler was taken down");

	// A port saved and never run is judged.
	f.run_sql(
		"UPDATE databases SET public_port = 15433 WHERE id = $1",
		&[database],
	)
	.await;
	f.run_sql(
		"UPDATE database_poolers SET public_port = 16433 WHERE database_id = $1",
		&[database],
	)
	.await;
	let before = sent(&seen);
	blocked(&run().await.unwrap_err(), Rule::NoPublicDatabasePorts);
	// The refused job left it `pending`; the container that runs is the old one.
	f.run_sql(
		"UPDATE databases SET status = 'running' WHERE id = $1",
		&[database],
	)
	.await;
	let pooler = crate::databases::pooler::converge(&f.state, 3, id, &client)
		.await
		.unwrap_err();
	blocked(&pooler.to_string(), Rule::NoPublicDatabasePorts);
	assert_eq!(sent(&seen), before);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_model_and_a_bucket_that_ran_keep_running(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let (_, model) = seed_model(&f.db, f.team, f.project, "own", "stopped", None).await;
	f.run_sql(
		"UPDATE models SET engine = 'custom', image = 'quay.io/own:1', environment_id = $2,
			memory_limit_mb = 512 WHERE id = $1",
		&[model, f.environment],
	)
	.await;
	let found = crate::models::find_by_id(&f.db, ModelId(model))
		.await
		.unwrap()
		.unwrap();
	crate::models::enqueue(&f.state, JobKind::ModelStart, &found)
		.await
		.unwrap();
	let start = job(&f, JobKind::ModelStart, model).await;
	let run_model = async || {
		let cancel = CancellationToken::new();
		let stop = cancel.clone();
		tokio::spawn(async move {
			tokio::time::sleep(std::time::Duration::from_secs(1)).await;
			stop.cancel();
		});
		let mut log = f.state.logs.open(start.id).await.unwrap();
		let _ = crate::models::run::run(&f.state, &start, &cancel, &mut log).await;
		log.finish().await;
	};
	let (status, bucket) = f
		.send(
			"POST",
			&format!("projects/{}/buckets", f.project),
			json!({ "name": "assets", "size_limit_mb": 10, "server_id": f.server }),
		)
		.await;
	assert!(status.is_success(), "{status} {bucket}");
	let bucket = bucket["id"].as_i64().unwrap();
	f.run_sql(
		"UPDATE buckets SET public = 'api', domain = 'files.example.com' WHERE id = $1",
		&[bucket],
	)
	.await;
	let deploy = job(&f, JobKind::BucketDeploy, bucket).await;
	let run_bucket = async || {
		let mut log = f.state.logs.open(deploy.id).await.unwrap();
		let cancel = CancellationToken::new();
		let _ = crate::buckets::run::run(&f.state, &deploy, &cancel, &mut log).await;
		log.finish().await;
	};
	run_model().await;
	run_bucket().await;
	assert_eq!(sent(&seen), 2);
	assert!(
		crate::buckets::find(&f.db, BucketId(bucket))
			.await
			.unwrap()
			.is_some()
	);
	f.every_rule().await;

	run_model().await;
	run_bucket().await;
	assert_eq!(sent(&seen), 4, "a rule took a running service down");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_stack_cannot_publish_a_database_or_a_domain(db: PgPool) {
	let f = Fx::new(db).await;
	let plain = f
		.created(
			"stacks",
			json!({ "name": "web", "server_id": f.server,
				"compose_yaml": "services:\n  w:\n    image: nginx:1\n" }),
		)
		.await;
	f.every_rule().await;
	f.rule(Rule::AllowedRegistries, &["docker.io"]).await;

	let create = async |name: &str, compose: &str| {
		f.send(
			"POST",
			&format!("projects/{}/stacks", f.project),
			json!({ "name": name, "server_id": f.server, "compose_yaml": compose }),
		)
		.await
	};
	for compose in [
		"services:\n  db:\n    image: postgres:17\n    ports: [\"5432:5432\"]\n",
		"services:\n  db:\n    image: bitnami/postgresql\n    ports: [\"9999:9999\"]\n",
		"services:\n  db:\n    image: nginx:1\n    ports: [\"9999:6379\"]\n",
	] {
		let (status, body) = create("no", compose).await;
		assert!(!status.is_success(), "{compose}: {body}");
		blocked(&body.to_string(), Rule::NoPublicDatabasePorts);
	}
	let (status, body) = create(
		"local",
		"services:\n  db:\n    image: postgres:17\n    ports: [\"127.0.0.1:5432:5432\"]\n",
	)
	.await;
	assert!(status.is_success(), "{status} {body}");

	let refused = crate::stacks::service::set_domain(
		&f.state,
		f.user,
		f.team(),
		f.project(),
		crate::ids::StackId(plain),
		"w",
		"shop.example.com",
		Some(80),
	)
	.await
	.unwrap_err()
	.to_string();
	blocked(&refused, Rule::RequireAccessRulesOnPublicApps);
	assert!(refused.contains("Use an application instead"), "{refused}");
}

#[test]
fn an_allow_list_that_covers_everything_protects_nothing() {
	let list = |l: &[&str]| l.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
	for open in [
		&[][..],
		&["0.0.0.0/0"],
		&["::/0"],
		&["0.0.0.0/1", "128.0.0.0/1"],
		&["10.0.0.0/8", "::/1", "8000::/1"],
		&["128.0.0.0/1", "0.0.0.0/2", "64.0.0.0/2"],
	] {
		assert!(!protected(&list(open), 0), "{open:?}");
	}
	for closed in [
		&["10.0.0.0/8"][..],
		&["0.0.0.0/1", "128.0.0.0/2"],
		&["128.0.0.0/1"],
		&["2001:db8::/32", "192.0.2.1"],
	] {
		assert!(protected(&list(closed), 0), "{closed:?}");
	}
	assert!(protected(&list(&["0.0.0.0/0"]), 1), "a password still does");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_allow_list_of_everything_is_refused_as_open(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.app("shop", "nginx:1").await;
	f.save_access(app, "10.0.0.0/8", "").await.unwrap();
	f.rule(Rule::RequireAccessRulesOnPublicApps, &[]).await;
	for allow in ["0.0.0.0/0", "0.0.0.0/1, 128.0.0.0/1", "::/0"] {
		let refused = f.save_access(app, allow, "").await.unwrap_err();
		blocked(&refused, Rule::RequireAccessRulesOnPublicApps);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_stack_that_no_longer_plans_does_not_stop_a_clone(db: PgPool) {
	let f = Fx::new(db).await;
	let stack = f
		.created(
			"stacks",
			json!({ "name": "old", "server_id": f.server,
				"compose_yaml": "services:\n  w:\n    image: nginx:1\n" }),
		)
		.await;
	f.run_sql(
		"UPDATE stacks SET compose_yaml = 'services: [' WHERE id = $1",
		&[stack],
	)
	.await;
	f.rule(Rule::NoPublicDatabasePorts, &[]).await;
	clone(&f).await;
}

async fn clone(f: &Fx) -> crate::environments::clone::EnvironmentClone {
	crate::environments::clone::service::clone(
		&f.state,
		f.user,
		f.team(),
		f.project(),
		EnvironmentId(f.environment),
		crate::environments::clone::service::Input {
			name: "copy".to_owned(),
			slug: "copy".to_owned(),
			options: crate::environments::clone::Options::default(),
		},
	)
	.await
	.unwrap()
}

/// The allow list, deny list, internal only and password hash of a copied application.
type Protection = (Vec<String>, Vec<String>, bool, Option<String>);

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_copy_is_protected_like_its_source(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.app("shop", "nginx:1").await;
	f.save_access(app, "10.0.0.0/8", "10.9.0.0/16")
		.await
		.unwrap();
	crate::access_rules::service::set_password(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		"ada",
		"long enough password",
	)
	.await
	.unwrap();
	let hidden = f.app("hidden", "nginx:1").await;
	f.internal(hidden, true).await.unwrap();

	clone(&f).await;

	let copied: Vec<Protection> = sqlx::query_as(
		"SELECT r.allow_cidrs, r.deny_cidrs, r.internal_only, u.password_hash
		FROM applications a JOIN access_rules r ON r.application_id = a.id
		LEFT JOIN access_users u ON u.application_id = a.id
		WHERE a.environment_id <> $1 ORDER BY a.slug DESC",
	)
	.bind(f.environment)
	.fetch_all(&f.db)
	.await
	.unwrap();
	let hash: String =
		sqlx::query_scalar("SELECT password_hash FROM access_users WHERE application_id = $1")
			.bind(app)
			.fetch_one(&f.db)
			.await
			.unwrap();
	let (shop, hidden) = (&copied[0], &copied[1]);
	assert_eq!(shop.0, ["10.0.0.0/8"]);
	assert_eq!(shop.1, ["10.9.0.0/16"]);
	assert_eq!(shop.3.as_deref(), Some(hash.as_str()));
	assert!(hidden.2, "the copy of an internal application is public");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_changes_cannot_each_leave_the_other_as_the_protection(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.app("shop", "nginx:1").await;
	f.save_access(app, "10.0.0.0/8", "").await.unwrap();
	crate::access_rules::service::set_password(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		"ada",
		"long enough password",
	)
	.await
	.unwrap();
	f.rule(Rule::RequireAccessRulesOnPublicApps, &[]).await;

	// Both start while the row is held, so neither sees the other's write unless it waits.
	let mut held = f.db.begin().await.unwrap();
	sqlx::query("SELECT id FROM applications WHERE id = $1 FOR UPDATE")
		.bind(app)
		.execute(&mut *held)
		.await
		.unwrap();
	let remove = crate::access_rules::service::remove_user(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		"ada",
	);
	let empty = f.save_access(app, "", "");
	let release = async {
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
		held.commit().await.unwrap();
	};
	let (removed, emptied, ()) = tokio::join!(remove, empty, release);
	assert!(
		removed.is_ok() != emptied.is_ok(),
		"{removed:?} and {emptied:?}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_rollback_after_a_bad_deploy_is_never_refused(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = f.app("shop", "nginx:1").await;
	let (good, result) = f.deploy(app).await;
	result.unwrap();
	f.run_sql(
		"UPDATE applications SET image = 'nginx:2' WHERE id = $1",
		&[app],
	)
	.await;
	f.deploy(app).await.1.unwrap();
	f.every_rule().await;

	let back = crate::deployments::service::rollback(
		&f.state,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		good.id,
	)
	.await
	.unwrap();
	run(&f, back).await.expect("the rollback was refused");
	assert_eq!(sent(&seen), 3);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_deploy_is_judged_by_its_own_image(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = f.app("shop", "quay.io/own:broken").await;
	let (failed, result) = f.deploy(app).await;
	result.unwrap_err();
	// As after a build on a build server: the image is there, the container never ran.
	f.run_sql(
		"UPDATE deployments SET image_tag = 'podkit/shop:1' WHERE id = $1",
		&[failed.id.0],
	)
	.await;
	f.run_sql(
		"UPDATE applications SET image = 'allowed.test/app:1' WHERE id = $1",
		&[app],
	)
	.await;
	f.rule(Rule::AllowedRegistries, &["allowed.test"]).await;

	let failed = deployments::find_by_id(&f.db, failed.id)
		.await
		.unwrap()
		.unwrap();
	blocked(
		&f.again(app, &failed).await.unwrap_err(),
		Rule::AllowedRegistries,
	);
	assert_eq!(sent(&seen), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_stack_service_is_put_back_with_what_it_ran(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let stack = f
		.created(
			"stacks",
			json!({ "name": "s", "server_id": f.server,
				"compose_yaml": "services:\n  w:\n    image: nginx:1\n" }),
		)
		.await;
	let (id, user, team, project) = (crate::ids::StackId(stack), f.user, f.team(), f.project());
	let run_job = async |_: crate::ids::JobId| {
		// One job of the stack is queued at a time.
		let kinds = [JobKind::StackDeploy, JobKind::StackRestartService];
		let mut latest = None;
		for (kind, target) in [(kinds[0], stack), (kinds[1], 0)] {
			let target = if kind == JobKind::StackRestartService {
				sqlx::query_scalar("SELECT id FROM stack_services WHERE stack_id = $1")
					.bind(stack)
					.fetch_one(&f.db)
					.await
					.unwrap()
			} else {
				target
			};
			if let Some(job) = jobs::latest_for(&f.db, kind, target).await.unwrap()
				&& job.status == jobs::JobStatus::Queued
			{
				latest = Some(job);
			}
		}
		let job = latest.expect("a stack job is queued");
		let mut log = f.state.logs.open(job.id).await.unwrap();
		let cancel = CancellationToken::new();
		let result = crate::stacks::run::run(&f.state, &job, &cancel, &mut log).await;
		log.finish().await;
		f.run_sql(
			"UPDATE jobs SET status = 'succeeded' WHERE id = $1",
			&[job.id.0],
		)
		.await;
		result.map_err(|e| format!("{e:?}"))
	};
	let deploy = async || {
		crate::stacks::service::deploy(&f.state, user, team, project, id)
			.await
			.map_err(|e| e.to_string())
	};
	run_job(deploy().await.unwrap().1).await.unwrap();
	f.rule(Rule::AllowedRegistries, &["allowed.test"]).await;

	let (_, restart) =
		crate::stacks::service::restart_service(&f.state, user, team, project, id, "w")
			.await
			.unwrap();
	run_job(restart).await.expect("the restart was refused");
	// Crashed: a deploy of the same definition puts it back.
	f.run_sql(
		"UPDATE stack_services SET status = 'failed' WHERE stack_id = $1",
		&[stack],
	)
	.await;
	let (_, again) = deploy().await.expect("putting it back was refused");
	run_job(again).await.expect("putting it back was refused");
	assert_eq!(sent(&seen), 3);

	// A changed one is a new deploy.
	f.run_sql(
		"UPDATE stacks SET compose_yaml = 'services:\n  w:\n    image: nginx:2\n' WHERE id = $1",
		&[stack],
	)
	.await;
	blocked(&deploy().await.unwrap_err(), Rule::AllowedRegistries);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_public_bucket_under_another_name_is_newly_public(db: PgPool) {
	use crate::buckets::service::{Exposure, expose};
	let f = Fx::new(db).await;
	serve_agent(&f.state);
	let (status, bucket) = f
		.send(
			"POST",
			&format!("projects/{}/buckets", f.project),
			json!({ "name": "assets", "size_limit_mb": 10, "server_id": f.server }),
		)
		.await;
	assert!(status.is_success(), "{status} {bucket}");
	let bucket = bucket["id"].as_i64().unwrap();
	f.run_sql(
		"UPDATE buckets SET public = 'api', domain = 'a.example.com' WHERE id = $1",
		&[bucket],
	)
	.await;
	f.rule(Rule::NoPublicDatabasePorts, &[]).await;
	let to = async |domain: &str| {
		let exposure = Exposure {
			public: crate::buckets::Public::Api,
			domain: domain.to_owned(),
			prefix: String::new(),
		};
		expose(
			&f.state,
			f.user,
			f.team(),
			f.project(),
			BucketId(bucket),
			exposure,
		)
		.await
		.map_err(|e| e.to_string())
	};
	blocked(
		&to("b.example.com").await.unwrap_err(),
		Rule::NoPublicDatabasePorts,
	);
	// Under the same name it is what it was; other checks may still say no.
	let same = to("a.example.com").await;
	assert!(
		!same.as_ref().is_err_and(|e| e.contains(BLOCKED)),
		"{same:?}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_from_a_template_is_known_under_any_name(db: PgPool) {
	let f = Fx::new(db).await;
	f.rule(Rule::NoPublicDatabasePorts, &[]).await;
	// As a template deploy does: the stack keeps where it came from.
	let create = async |name: &str, source: Option<&str>| {
		let input = crate::stacks::service::CreateInput {
			name: name.to_owned(),
			server: crate::placement::Where::Server(ServerId(f.server)),
			compose_yaml: "services:\n  couchdb:\n    image: registry.example.com/own/store\n    \
				ports: [\"9999:9999\"]\n"
				.to_owned(),
			env: std::collections::BTreeMap::new(),
			files: std::collections::BTreeMap::new(),
			source: source.map(str::to_owned),
			registry: None,
			environment_id: None,
			deploy: false,
		};
		crate::stacks::service::create(&f.state, f.user, f.team(), f.project(), input)
			.await
			.map(|_| ())
			.map_err(|e| e.to_string())
	};
	create("own", None).await.unwrap();
	let refused = create("known", Some("template:couchdb@latest"))
		.await
		.unwrap_err();
	blocked(&refused, Rule::NoPublicDatabasePorts);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_fork_preview_never_holds_the_applications_passwords(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f
		.created(
			"applications",
			json!({ "name": "site", "slug": "site", "server_id": f.server,
				"container_port": 80, "repo_url": "https://git.example.test/site.git" }),
		)
		.await;
	f.save_access(app, "10.0.0.0/8", "").await.unwrap();
	for user in ["ada", "bob"] {
		crate::access_rules::service::set_password(
			&f.db,
			f.user,
			f.team(),
			f.project(),
			ApplicationId(app),
			user,
			"long enough password",
		)
		.await
		.unwrap();
	}
	let fork = preview_of(&f, app, 601, 1, true).await;
	let own = preview_of(&f, app, 602, 2, false).await;

	let users = async |copy: ApplicationId| -> Vec<(String, String)> {
		sqlx::query_as(
			"SELECT username, password_hash FROM access_users WHERE application_id = $1
			ORDER BY username",
		)
		.bind(copy)
		.fetch_all(&f.db)
		.await
		.unwrap()
	};
	let production = users(ApplicationId(app)).await;
	assert_eq!(users(own.1).await, production);
	let forked = users(fork.1).await;
	assert_eq!(forked.len(), 1, "{forked:?}");
	assert_eq!(forked[0].0, crate::previews::PREVIEW_USER);
	let password = crate::previews::service::reveal_password(
		&f.state,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		fork.0,
	)
	.await
	.unwrap();
	assert!(bcrypt::verify(&password, &forked[0].1).unwrap());
	let allow: Vec<String> =
		sqlx::query_scalar("SELECT allow_cidrs[1] FROM access_rules WHERE application_id = $1")
			.bind(fork.1)
			.fetch_all(&f.db)
			.await
			.unwrap();
	assert_eq!(allow, ["10.0.0.0/8"]);

	// The next deploy of each takes the rules as they are then.
	crate::access_rules::service::remove_user(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		"bob",
	)
	.await
	.unwrap();
	for copy in [fork.1, own.1] {
		crate::previews::protect_again(&f.state, copy)
			.await
			.unwrap();
	}
	assert_eq!(users(own.1).await, users(ApplicationId(app)).await);
	let again = users(fork.1).await;
	assert_eq!(again.len(), 1);
	assert!(
		bcrypt::verify(&password, &again[0].1).unwrap(),
		"it changed"
	);
}

/// Makes the preview of pull request `number` of `app`: its id and its application.
async fn preview_of(
	f: &Fx,
	app: i64,
	id: i64,
	number: i64,
	fork: bool,
) -> (PreviewId, ApplicationId) {
	sqlx::query(
		"INSERT INTO previews (id, team_id, project_id, application_id, number, from_fork, state)
		VALUES ($1, $2, $3, $4, $5::INTEGER, $6, 'queued')",
	)
	.bind(id)
	.bind(f.team)
	.bind(f.project)
	.bind(app)
	.bind(number)
	.bind(fork)
	.execute(&f.db)
	.await
	.unwrap();
	let preview = crate::previews::find_by_id(&f.db, PreviewId(id))
		.await
		.unwrap()
		.unwrap();
	let found = f.found(app).await;
	let settings = crate::previews::Settings {
		enabled: true,
		max_concurrent: 5,
		..crate::previews::Settings::default()
	};
	assert!(
		crate::previews::build::make(&f.state, &preview, &found, &settings)
			.await
			.unwrap()
	);
	let made = crate::previews::find_by_id(&f.db, PreviewId(id))
		.await
		.unwrap()
		.unwrap();
	(made.id, made.preview_application_id.unwrap())
}

/// Runs the backfill of the migration, as an upgrade does over what is already there.
async fn upgrade(f: &Fx) {
	let migration = include_str!("../../migrations/0143_policies.up.sql");
	let backfill = &migration[migration.find("-- Backfill").unwrap()..];
	sqlx::raw_sql(sqlx::AssertSqlSafe(backfill.to_owned()))
		.execute(&f.db)
		.await
		.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn upgrading_remembers_everything_that_ran(db: PgPool) {
	let f = Fx::new(db).await;
	let crashed = f.app("crashed", "nginx:1").await;
	let deployment =
		deployments::insert(&f.db, ApplicationId(crashed), None, None, Some("nginx:1"))
			.await
			.unwrap();
	f.run_sql(
		"UPDATE deployments SET status = 'crashed' WHERE id = $1",
		&[deployment.id.0],
	)
	.await;
	// Internal when it was last deployed; made public and given another image since.
	let edited = f.app("edited", "nginx:2").await;
	let deployment = deployments::insert(&f.db, ApplicationId(edited), None, None, Some("nginx:1"))
		.await
		.unwrap();
	f.run_sql(
		"UPDATE deployments SET status = 'running', deployed_config = '{\"source\": \"nginx:1\",
			\"env\": {}, \"settings\": {\"domains\": \"not routed\"}}' WHERE id = $1",
		&[deployment.id.0],
	)
	.await;
	let database = f.database().await;
	f.run_sql(
		"UPDATE databases SET status = 'stopped' WHERE id = $1",
		&[database],
	)
	.await;
	let (_, model) = seed_model(&f.db, f.team, f.project, "own", "stopped", None).await;
	let stack = f
		.created(
			"stacks",
			json!({ "name": "s", "server_id": f.server,
				"compose_yaml": "services:\n  Web_1:\n    image: nginx:1\n" }),
		)
		.await;
	f.run_sql(
		"UPDATE stack_services SET container_id = 'c' WHERE stack_id = $1",
		&[stack],
	)
	.await;
	let volume = f.host_volume().await;
	f.run_sql(
		"INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
			access_key_id, secret_key, rpc_secret, web_alias, status)
		VALUES (78, $1, $2, $3, 'assets', 10, 'k', 'x', 'x', 'w', 'stopped')",
		&[f.environment, f.server, volume],
	)
	.await;
	// Made and never run.
	f.app("fresh", "nginx:1").await;

	upgrade(&f).await;

	let ran: std::collections::BTreeMap<String, Vec<String>> =
		sqlx::query_as("SELECT service, facts FROM policy_ran")
			.fetch_all(&f.db)
			.await
			.unwrap()
			.into_iter()
			.collect();
	let everything = vec!["*".to_owned()];
	let expected = [
		(format!("app-{crashed}"), everything.clone()),
		(format!("app-{edited}"), vec!["image:nginx:1".to_owned()]),
		("bucket-78".to_owned(), everything.clone()),
		(format!("db-{database}"), everything.clone()),
		(format!("model-{model}"), everything.clone()),
		(format!("stack-{stack}-web-1"), everything),
	];
	assert_eq!(ran, expected.into_iter().collect());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn what_ran_before_records_is_kept_once_and_recorded(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = f.app("shop", "nginx:1").await;
	let (ran, result) = f.deploy(app).await;
	result.unwrap();
	f.run_sql("DELETE FROM policy_ran WHERE service LIKE 'app-%'", &[])
		.await;
	f.run_sql(
		"UPDATE deployments SET policy_facts = NULL, policy_origin = NULL,
			deployed_config = NULL",
		&[],
	)
	.await;
	upgrade(&f).await;
	f.every_rule().await;

	f.again(app, &ran).await.expect("restart");
	f.moved(app, true).await.expect("failover");
	assert_eq!(sent(&seen), 3);
	let recorded: Vec<String> =
		sqlx::query_scalar("SELECT unnest(facts) FROM policy_ran WHERE service = $1")
			.bind(format!("app-{app}"))
			.fetch_all(&f.db)
			.await
			.unwrap();
	assert!(!recorded.contains(&"*".to_owned()), "{recorded:?}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_release_from_before_records_keeps_only_its_image_once_there_are_some(db: PgPool) {
	let f = Fx::new(db).await;
	serve_agent(&f.state);
	let app = f.app("shop", "nginx:1").await;
	let (old, result) = f.deploy(app).await;
	result.unwrap();
	f.run_sql("DELETE FROM policy_ran", &[]).await;
	f.run_sql(
		"UPDATE deployments SET policy_facts = NULL, policy_origin = NULL, deployed_config = NULL",
		&[],
	)
	.await;
	upgrade(&f).await;
	f.run_sql(
		"UPDATE applications SET image = 'nginx:2' WHERE id = $1",
		&[app],
	)
	.await;
	f.deploy(app).await.1.unwrap();
	// Saved while there was no rule, and never deployed.
	let volume = f.host_volume().await;
	crate::volumes::service::attach(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		crate::ids::VolumeId(volume),
		"/media",
		false,
	)
	.await
	.unwrap();
	f.rule(Rule::NoPrivilegedContainerOptions, &[]).await;

	let old = deployments::find_by_id(&f.db, old.id)
		.await
		.unwrap()
		.unwrap();
	blocked(
		&f.again(app, &old).await.unwrap_err(),
		Rule::NoPrivilegedContainerOptions,
	);
	f.run_sql(
		"DELETE FROM volume_mounts WHERE application_id = $1",
		&[app],
	)
	.await;
	f.again(app, &old).await.expect("rollback");
}

async fn usernames(f: &Fx, app: ApplicationId) -> Vec<String> {
	crate::access_rules::usernames(&f.db, app).await.unwrap()
}

/// A git application with an allow list and the user `ada`.
async fn protected_site(f: &Fx) -> i64 {
	let app = f
		.created(
			"applications",
			json!({ "name": "site", "slug": "site", "server_id": f.server,
				"container_port": 80, "repo_url": "https://git.example.test/site.git" }),
		)
		.await;
	f.save_access(app, "10.0.0.0/8", "").await.unwrap();
	crate::access_rules::service::set_password(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		"ada",
		"long enough password",
	)
	.await
	.unwrap();
	app
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_refused_deploy_leaves_a_previews_protection(db: PgPool) {
	let f = Fx::new(db).await;
	let seen = serve_agent(&f.state);
	let app = protected_site(&f).await;
	let (_, copy) = preview_of(&f, app, 601, 1, false).await;
	// The source opens to everyone, and a rule refuses an open preview.
	crate::access_rules::service::remove_user(
		&f.db,
		f.user,
		f.team(),
		f.project(),
		ApplicationId(app),
		"ada",
	)
	.await
	.unwrap();
	f.save_access(app, "", "").await.unwrap();
	f.rule(Rule::RequireAccessRulesOnPublicApps, &[]).await;

	let refused = f.deploy(copy.0).await.1.unwrap_err();
	blocked(&refused, Rule::RequireAccessRulesOnPublicApps);
	assert_eq!(sent(&seen), 0);
	assert_eq!(usernames(&f, copy).await, ["ada"]);
	let rules = crate::access_rules::rules(&f.db, copy).await.unwrap();
	assert_eq!(rules.unwrap().allow_cidrs, ["10.0.0.0/8"]);

	// An admitted one takes the source's rules.
	f.run_sql("DELETE FROM policy_rules", &[]).await;
	f.deploy(copy.0).await.1.unwrap();
	assert_eq!(usernames(&f, copy).await, Vec::<String>::new());
	assert_eq!(sent(&seen), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_preview_that_is_no_longer_a_forks_offers_no_login(db: PgPool) {
	let f = Fx::new(db).await;
	let app = protected_site(&f).await;
	let (id, copy) = preview_of(&f, app, 601, 1, true).await;
	let offered = async || {
		crate::previews::find_by_id(&f.db, id)
			.await
			.unwrap()
			.unwrap()
			.has_password
	};
	assert!(offered().await);
	f.run_sql(
		"UPDATE previews SET from_fork = FALSE WHERE id = $1",
		&[id.0],
	)
	.await;

	crate::previews::protect_again(&f.state, copy)
		.await
		.unwrap();

	assert!(!offered().await, "a login that opens nothing is offered");
	assert_eq!(usernames(&f, copy).await, ["ada"]);
}
