//! What the lists of resources used to forget: storage buckets, sandboxes, stacks and volumes
//! nothing mounts.

use sqlx::{AssertSqlSafe, PgPool};
use time::OffsetDateTime;

use crate::ids::{ApplicationId, EnvironmentId, ServerId, TeamId, UserId};
use crate::metrics::service::busiest;
use crate::notifications::event::Severity;
use crate::notifications::service::{AlertInput, alert_targets, create_alert};
use crate::projects::overview::ResourceKind;
use crate::tests::db_test;
use crate::{infrastructure, moves, placement, projects, quotas, scope, search};

/// Team 1 of the estate, its owner and its local server.
const TEAM: TeamId = TeamId(1);
const OWNER: UserId = UserId(1);
const LOCAL: ServerId = ServerId(1);
/// A server of bob's team, on which team 1 has only what a test puts there.
const BOBS: ServerId = ServerId(20);

/// The estate of `tests::rich`, as rows: nothing here signs in or decrypts.
async fn seed(db: &PgPool, more: &str) {
	let sql = include_str!("tests/rich.sql").replace(":password", "x");
	run(db, sql).await;
	run(
		db,
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
		VALUES (20, 2, 'bobs', 'localhost', '/run/podman.sock', TRUE, 'active')"
			.to_owned(),
	)
	.await;
	run(db, more.to_owned()).await;
}

async fn run(db: &PgPool, sql: String) {
	sqlx::raw_sql(AssertSqlSafe(sql)).execute(db).await.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn search_finds_a_stack(db: PgPool) {
	seed(&db, "").await;
	let hits = search::service::search(&db, OWNER, TEAM, "observab")
		.await
		.unwrap();
	assert!(hits.iter().any(|h| h.name == "observability"), "{hits:?}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_with_only_a_bucket_on_a_server_still_reaches_it(db: PgPool) {
	seed(
		&db,
		"UPDATE volumes SET server_id = 20 WHERE id = 4; UPDATE buckets SET server_id = 20",
	)
	.await;
	scope::resource_server(&db, TEAM, BOBS).await.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_with_only_a_live_sandbox_on_a_server_still_reaches_it(db: PgPool) {
	seed(&db, "UPDATE sandboxes SET server_id = 20 WHERE id = 2").await;
	// An ended sandbox holds nothing.
	assert!(scope::resource_server(&db, TEAM, BOBS).await.is_err());
	run(
		&db,
		"UPDATE sandboxes SET server_id = 20 WHERE id = 1".to_owned(),
	)
	.await;
	scope::resource_server(&db, TEAM, BOBS).await.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_lender_counts_the_buckets_and_sandboxes_on_its_server(db: PgPool) {
	seed(
		&db,
		"INSERT INTO server_grants (server_id, team_id, granted_by) VALUES (20, 1, 2)",
	)
	.await;
	run(
		&db,
		"UPDATE volumes SET server_id = 20 WHERE id = 4; UPDATE buckets SET server_id = 20;
		UPDATE sandboxes SET server_id = 20"
			.to_owned(),
	)
	.await;
	let grants = placement::grants::list(&db, UserId(2), TeamId(2), BOBS)
		.await
		.unwrap();
	// The bucket and the running sandbox, not the expired one.
	assert_eq!(grants[0].resources, 2);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_alert_can_watch_a_bucket(db: PgPool) {
	seed(&db, "").await;
	let targets = alert_targets(&db, OWNER, TEAM).await.unwrap();
	let bucket = ("bucket".to_owned(), 1, "assets".to_owned());
	assert!(targets.resources.contains(&bucket), "{targets:?}");
	create_alert(
		&db,
		OWNER,
		TEAM,
		AlertInput {
			name: "full".to_owned(),
			scope: "resource".to_owned(),
			server_id: None,
			resource_kind: Some("bucket".to_owned()),
			resource_id: Some(1),
			metric: "vol_mb".to_owned(),
			threshold: 900.0,
			duration_minutes: 5,
			severity: Severity::Warning,
			enabled: true,
		},
	)
	.await
	.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_infrastructure_totals_count_buckets(db: PgPool) {
	seed(&db, "").await;
	let facts = infrastructure::store::facts(&db, TEAM).await.unwrap();
	// 4 applications, 3 databases, 2 models, 2 stacks and 1 bucket.
	assert_eq!(facts.resources, 12);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_project_card_counts_the_state_of_its_bucket(db: PgPool) {
	seed(&db, "").await;
	let failed = async || {
		let cards = projects::overview::cards(&db, OWNER, TEAM).await.unwrap();
		let shop = cards.iter().find(|c| c.project.slug == "shop").unwrap();
		assert!(shop.logos.iter().any(|l| l.name == "assets"));
		shop.health.failed
	};
	let before = failed().await;
	run(&db, "UPDATE buckets SET status = 'failed'".to_owned()).await;
	assert_eq!(failed().await, before + 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_busy_bucket_is_among_the_busiest(db: PgPool) {
	seed(
		&db,
		"INSERT INTO resource_metrics (kind, resource_id, at, cpu, mem)
		VALUES ('bucket', 1, now(), 80, 1000)",
	)
	.await;
	let top = busiest(&db, OWNER, TEAM).await.unwrap();
	assert!(top.by_cpu.iter().any(|r| r.name == "assets"), "{top:?}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_drain_says_it_leaves_sandboxes_and_unmounted_volumes(db: PgPool) {
	seed(
		&db,
		"INSERT INTO volumes (id, environment_id, server_id, name, label, kind, standalone)
		VALUES (30, 1, 1, 'podkit-vol-30', 'orphan', 'data', TRUE)",
	)
	.await;
	let server = crate::servers::find(&db, LOCAL).await.unwrap().unwrap();
	let found = moves::service::inventory(&db, TEAM, &server, None, false)
		.await
		.unwrap();
	let kept: Vec<&str> = found
		.iter()
		.filter(|f| f.item.outcome == moves::Outcome::Kept)
		.map(|f| f.item.name.as_str())
		.collect();
	assert!(kept.contains(&"scratchpad"), "{kept:?}");
	assert!(kept.contains(&"orphan"), "{kept:?}");
	// The expired sandbox is gone already, the bucket speaks for its volume and a mounted volume
	// moves with its application.
	for name in ["old-run", "bucket-data", "uploads"] {
		assert!(!found.iter().any(|f| f.item.name == name), "{name}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_environment_trends_draw_a_bucket(db: PgPool) {
	seed(
		&db,
		"INSERT INTO resource_metrics (kind, resource_id, at, cpu, mem)
		VALUES ('bucket', 1, now() - INTERVAL '1 minute', 1, 1000)",
	)
	.await;
	let trends = projects::trends::load(&db, OWNER, TEAM, EnvironmentId(1))
		.await
		.unwrap();
	assert!(
		trends.memory.contains_key(&(ResourceKind::Bucket, 1)),
		"{:?}",
		trends.memory
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_bucket_is_metered(db: PgPool) {
	// Half of a one thread server for one five minute slot.
	seed(
		&db,
		"INSERT INTO resource_metrics (kind, resource_id, at, cpu, mem)
		VALUES ('bucket', 1, date_trunc('hour', now()) - INTERVAL '2 hours', 50, 1073741824)",
	)
	.await;
	let records = quotas::metering::compute(&db, OffsetDateTime::now_utc())
		.await
		.unwrap();
	let metered: f64 = records
		.iter()
		.filter(|r| r.team_id == TEAM.0)
		.map(|r| r.cpu_seconds)
		.sum();
	assert!((metered - 150.0).abs() < 0.001, "{records:?}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_move_warns_about_the_stacks_it_leaves(db: PgPool) {
	seed(&db, "").await;
	let server = crate::servers::find(&db, LOCAL).await.unwrap().unwrap();
	let app = crate::applications::find_by_id(&db, ApplicationId(1))
		.await
		.unwrap()
		.unwrap();
	let facts = moves::service::facts(&db, &app, Some(&server), None, false, &[])
		.await
		.unwrap();
	assert!(
		facts.peers.iter().any(|p| p == "stack observability"),
		"{:?}",
		facts.peers
	);
}
