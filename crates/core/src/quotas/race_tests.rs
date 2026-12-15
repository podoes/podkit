//! A limit holds when requests of one team arrive together.
//! `cargo test -p podkit-core --lib -- quotas::race_tests`.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use super::QuotaKind;
use super::tests::fx;
use crate::tests::{call, count, db_test};

const PARALLEL: usize = 8;

/// `PARALLEL` requests at once; how many were accepted and how many answered 402.
async fn together<F, Fut>(send: F) -> (usize, usize)
where
	F: Fn(usize) -> Fut,
	Fut: std::future::Future<Output = StatusCode> + Send + 'static,
{
	let tasks: Vec<_> = (0..PARALLEL).map(|i| tokio::spawn(send(i))).collect();
	let (mut accepted, mut refused) = (0, 0);
	for task in tasks {
		match task.await.unwrap() {
			s if s.is_success() => accepted += 1,
			StatusCode::PAYMENT_REQUIRED => refused += 1,
			other => panic!("neither accepted nor refused by the limit: {other}"),
		}
	}
	(accepted, refused)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_parallel_application_creates_stop_at_the_limit(db: PgPool) {
	let f = fx(db).await;
	f.limit(&[(QuotaKind::Applications, Some(1))]).await;
	let (accepted, refused) = together(|i| {
		let (app, token, base, project, server) = (
			f.app.clone(),
			f.token.clone(),
			f.base(),
			f.project,
			f.server,
		);
		async move {
			call(
				&app,
				"POST",
				&format!("{base}/projects/{project}/applications"),
				Some(&token),
				Some(json!({
					"name": format!("app{i}"), "slug": format!("app{i}"), "server_id": server,
					"repo_url": "https://github.com/traefik/whoami", "git_ref": "master",
					"container_port": 80,
				})),
			)
			.await
			.0
		}
	})
	.await;
	assert_eq!((accepted, refused), (1, 7));
	assert_eq!(count(&f.db, "applications").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_parallel_database_creates_stop_at_the_limit(db: PgPool) {
	let f = fx(db).await;
	f.limit(&[(QuotaKind::Databases, Some(2))]).await;
	let (accepted, refused) = together(|i| {
		let (app, token, base, project, server) = (
			f.app.clone(),
			f.token.clone(),
			f.base(),
			f.project,
			f.server,
		);
		async move {
			call(
				&app,
				"POST",
				&format!("{base}/projects/{project}/databases"),
				Some(&token),
				Some(
					json!({ "name": format!("db{i}"), "engine": "postgres", "server_id": server }),
				),
			)
			.await
			.0
		}
	})
	.await;
	assert_eq!((accepted, refused), (2, 6));
	assert_eq!(count(&f.db, "databases").await, 2);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_parallel_stack_creates_stop_at_the_limit(db: PgPool) {
	let f = fx(db).await;
	f.limit(&[(QuotaKind::Stacks, Some(1))]).await;
	let (accepted, refused) = together(|i| {
		let (app, token, base, project, server) = (
			f.app.clone(),
			f.token.clone(),
			f.base(),
			f.project,
			f.server,
		);
		async move {
			call(
				&app,
				"POST",
				&format!("{base}/projects/{project}/stacks"),
				Some(&token),
				Some(json!({
					"name": format!("stack{i}"),
					"compose_yaml": "services:\n  web:\n    image: busybox:1\n",
					"env": {}, "server_id": server,
				})),
			)
			.await
			.0
		}
	})
	.await;
	assert_eq!((accepted, refused), (1, 7));
	assert_eq!(count(&f.db, "stacks").await, 1);
}

/// With the CPU limit at one application's worth, however the requests interleave.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_parallel_creates_cannot_reserve_more_cpu_than_the_limit(db: PgPool) {
	let f = fx(db).await;
	f.limit(&[(QuotaKind::CpuMillis, Some(500))]).await;
	let (accepted, refused) = together(|i| {
		let (app, token, base, project, server) = (
			f.app.clone(),
			f.token.clone(),
			f.base(),
			f.project,
			f.server,
		);
		async move {
			call(
				&app,
				"POST",
				&format!("{base}/projects/{project}/applications"),
				Some(&token),
				Some(json!({
					"name": format!("app{i}"), "slug": format!("app{i}"), "server_id": server,
					"repo_url": "https://github.com/traefik/whoami", "git_ref": "master",
					"container_port": 80, "cpu_limit": 0.5,
				})),
			)
			.await
			.0
		}
	})
	.await;
	assert_eq!((accepted, refused), (1, 7));
}

/// The deterministic form of the same race: a create that is already past its first look at
/// the limit waits for a create of the team that has the quota lock and counts it.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_create_waits_for_the_team_lock_and_then_counts_what_it_found(db: PgPool) {
	let f = fx(db).await;
	f.limit(&[(QuotaKind::Applications, Some(1))]).await;
	let mut first = f.db.begin().await.unwrap();
	sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('team_quota', $1))")
		.bind(f.team)
		.execute(&mut *first)
		.await
		.unwrap();
	let second = tokio::spawn({
		let (app, token, base, project, server) = (
			f.app.clone(),
			f.token.clone(),
			f.base(),
			f.project,
			f.server,
		);
		async move {
			call(
				&app,
				"POST",
				&format!("{base}/projects/{project}/applications"),
				Some(&token),
				Some(json!({
					"name": "second", "slug": "second", "server_id": server,
					"repo_url": "https://github.com/traefik/whoami", "git_ref": "master",
					"container_port": 80,
				})),
			)
			.await
		}
	});
	// The second request passes its first look (nothing exists) and stops at the lock.
	for _ in 0..100 {
		let waiting: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND wait_event = 'advisory'",
		)
		.fetch_one(&f.db)
		.await
		.unwrap();
		if waiting == 1 {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
		 VALUES (5002, $1, $2, 'Pinned', 'pinned', 'https://example.com/r.git', 3000)",
	)
	.bind(f.project)
	.bind(f.server)
	.execute(&mut *first)
	.await
	.unwrap();
	first.commit().await.unwrap();
	let (status, body) = second.await.unwrap();
	assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert_eq!(count(&f.db, "applications").await, 1);
}
