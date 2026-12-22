//! The read-only queries behind the projects grid and the environment page.

use time::OffsetDateTime;

use super::overview::{self, Health, ProjectEnvironment, ResourceKind};
use super::trends;
use crate::ids::{DatabaseId, EnvironmentId, TeamId, UserId};
use crate::tests::grid::seed_resource_sample;
use crate::tests::{
	PgPool, app, call, db_test, insert_deployment, join_as_project_reader, project_id,
	seed_app_and_database, seed_deployment, user_id, user_with_team,
};

/// Alice's project `shop` with an application, a database and a `staging` environment.
async fn shop(db: &PgPool) -> (i64, i64, i64) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let base = format!("/api/v1/teams/{team}/projects");
	for (path, body) in [
		(
			base.clone(),
			serde_json::json!({ "name": "shop", "slug": "shop" }),
		),
		(
			String::new(),
			serde_json::json!({ "name": "Staging", "slug": "staging" }),
		),
	] {
		let path = if path.is_empty() {
			format!("{base}/{}/environments", project_id(db, "shop").await)
		} else {
			path
		};
		let (s, body) = call(&app, "POST", &path, Some(&token), Some(body)).await;
		assert!(s.is_success(), "{body}");
	}
	let project = project_id(db, "shop").await;
	seed_app_and_database(db, team, project).await;
	let environment: i64 =
		sqlx::query_scalar("SELECT environment_id FROM applications WHERE id = 5001")
			.fetch_one(db)
			.await
			.unwrap();
	(team, user_id(db, "alice").await, environment)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn cards_say_how_the_resources_are_doing(db: PgPool) {
	let (team, user, _) = shop(&db).await;
	insert_deployment(&db, 5001, 4001, "failed", None, None).await;
	sqlx::query("UPDATE databases SET status = 'running'")
		.execute(&db)
		.await
		.unwrap();

	let cards = overview::cards(&db, UserId(user), TeamId(team))
		.await
		.unwrap();
	let [card] = cards.as_slice() else {
		panic!("one project: {cards:?}");
	};
	assert_eq!(card.default_environment.as_deref(), Some("production"));
	assert_eq!(
		card.environments,
		[
			ProjectEnvironment {
				name: "production".to_owned(),
				preview: false
			},
			ProjectEnvironment {
				name: "Staging".to_owned(),
				preview: false
			},
		]
	);
	assert_eq!(card.logos.len(), 2);
	assert_eq!(
		card.health,
		Health {
			running: 1,
			deploying: 0,
			failed: 1,
			stopped: 0
		}
	);
	assert!(card.failed_at.is_some());

	// A newer deployment on its way takes over from the failure.
	seed_deployment(&db, 5001, "building").await;
	let cards = overview::cards(&db, UserId(user), TeamId(team))
		.await
		.unwrap();
	assert_eq!(cards[0].health.deploying, 1);
	assert_eq!(cards[0].health.failed, 0);

	// Someone who may only read projects sees no resources and no state of them.
	let router = app(db.clone()).await;
	user_with_team(&router, "dave").await;
	let dave = user_id(&db, "dave").await;
	join_as_project_reader(&db, team, dave, 9001).await;
	let cards = overview::cards(&db, UserId(dave), TeamId(team))
		.await
		.unwrap();
	assert!(cards[0].logos.is_empty());
	assert_eq!(cards[0].health, Health::default());
	assert_eq!(cards[0].failed_at, None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn trends_are_the_environments_own_and_only_what_the_role_may_read(db: PgPool) {
	let (team, user, environment) = shop(&db).await;
	seed_resource_sample(&db, "application", 5001, None, 100, 1).await;
	seed_resource_sample(&db, "database", 6001, None, 200, 1).await;
	// Older than the window.
	seed_resource_sample(&db, "application", 5001, None, 999, 25 * 60).await;
	sqlx::query(
		"INSERT INTO resource_extra_metrics (kind, resource_id, at, req_rate)
		 VALUES ('application', 5001, now() - interval '1 second', 2.0)",
	)
	.execute(&db)
	.await
	.unwrap();
	for (id, status) in [(1_i64, "succeeded"), (2, "failed")] {
		sqlx::query(
			"INSERT INTO backups (id, database_id, status, finished_at) VALUES ($1, 6001, $2, now())",
		)
		.bind(id)
		.bind(status)
		.execute(&db)
		.await
		.unwrap();
	}
	let env = EnvironmentId(environment);

	let t = trends::load(&db, UserId(user), TeamId(team), env)
		.await
		.unwrap();
	let application = &t.memory[&(ResourceKind::Application, 5001)];
	assert_eq!(application.iter().map(|p| p.1).collect::<Vec<_>>(), [100.0]);
	assert_eq!(t.memory[&(ResourceKind::Database, 6001)].len(), 1);
	assert_eq!(t.requests.iter().map(|p| p.1).collect::<Vec<_>>(), [2.0]);
	assert!(t.backups.unwrap().contains_key(&DatabaseId(6001)));
	assert_eq!(t.servers.len(), 1);

	// Another team's user is refused, and naming the environment under their team finds nothing.
	let router = app(db.clone()).await;
	let (_, other) = user_with_team(&router, "mallory").await;
	let mallory = user_id(&db, "mallory").await;
	assert!(
		trends::load(&db, UserId(mallory), TeamId(team), env)
			.await
			.is_err()
	);
	let t = trends::load(&db, UserId(mallory), TeamId(other), env)
		.await
		.unwrap();
	assert!(t.memory.is_empty() && t.requests.is_empty() && t.servers.is_empty());

	// Reading projects alone gives nothing about what is in them.
	user_with_team(&router, "dave").await;
	let dave = user_id(&db, "dave").await;
	join_as_project_reader(&db, team, dave, 9001).await;
	let t = trends::load(&db, UserId(dave), TeamId(team), env)
		.await
		.unwrap();
	assert!(t.memory.is_empty() && t.requests.is_empty() && t.servers.is_empty());
	assert_eq!(t.backups, None);
}

#[test]
fn a_request_total_counts_only_the_time_that_has_passed() {
	let now = OffsetDateTime::from_unix_timestamp(1_800_000_000 + 600).unwrap();
	// A whole bucket at 1 req/s, and the current one, 600 s old, at 2 req/s.
	let series = [(1_800_000_000 - 1800, 1.0), (1_800_000_000, 2.0)];
	assert!((trends::request_total(&series, now) - 3000.0).abs() < 1e-9);
}
