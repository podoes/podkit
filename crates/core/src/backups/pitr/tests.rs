use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

use std::collections::HashMap;

use super::*;
use crate::backups::s3::Listed;
use crate::ids::BackupTargetId;
use crate::ids::TeamId;

fn at(day: u8, hour: u8, minute: u8) -> OffsetDateTime {
	PrimitiveDateTime::new(
		Date::from_calendar_date(2026, Month::December, day).unwrap(),
		Time::from_hms(hour, minute, 0).unwrap(),
	)
	.assume_utc()
}

fn target(prefix: &str) -> BackupTarget {
	BackupTarget {
		id: BackupTargetId(1),
		team_id: TeamId(1),
		name: "t".to_owned(),
		endpoint: "http://127.0.0.1:9000".to_owned(),
		region: "us-east-1".to_owned(),
		bucket: "b".to_owned(),
		path_style: true,
		prefix: prefix.to_owned(),
		access_key_id: "k".to_owned(),
		secret_access_key: Vec::new(),
		created_at: OffsetDateTime::UNIX_EPOCH,
	}
}

fn base(id: i64, start: &str, finished: OffsetDateTime) -> Base {
	Base {
		id,
		key: format!("pitr/db-7/base/{id}.tar.gz"),
		start_segment: start.to_owned(),
		finished_at: finished,
		source_tables: None,
	}
}

fn wal(name: &str, completed_at: OffsetDateTime) -> WalObjectInfo {
	WalObjectInfo {
		name: name.to_owned(),
		key: format!("pitr/db-7/wal/{name}.gz"),
		completed_at: Some(completed_at),
	}
}

/// Segments `from..=to` (hex, timeline 1), completed one every half hour from `first`.
fn segments(from: u32, to: u32, first: OffsetDateTime) -> Vec<WalObjectInfo> {
	(from..=to)
		.map(|n| {
			let minutes = i64::from(n - from) * 30;
			wal(
				&format!("00000001000000000000{n:04X}"),
				first + time::Duration::minutes(minutes),
			)
		})
		.collect()
}

#[test]
fn keys_live_under_the_prefix_by_database() {
	assert_eq!(
		wal_key(&target(""), DatabaseId(7), 0, "000000010000000000000003"),
		"pitr/db-7/wal/000000010000000000000003.gz"
	);
	assert_eq!(
		wal_key(
			&target("backups"),
			DatabaseId(7),
			0,
			"000000010000000000000003"
		),
		"backups/pitr/db-7/wal/000000010000000000000003.gz"
	);
	assert_eq!(
		base_key(&target("a/b/"), DatabaseId(7), 0, at(6, 3, 0)),
		"a/b/pitr/db-7/base/20261206T030000Z.tar.gz"
	);
	assert_eq!(
		wal_prefix(&target("x"), DatabaseId(7), 0),
		"x/pitr/db-7/wal/"
	);
	// After an upgrade the new cluster's segments must not overwrite the old one's.
	assert_eq!(
		wal_key(&target("x"), DatabaseId(7), 3, "000000010000000000000003"),
		"x/pitr/db-7/g3/wal/000000010000000000000003.gz"
	);
}

#[test]
fn the_target_time_is_written_as_postgres_reads_it() {
	let t = at(6, 10, 15) + time::Duration::microseconds(1234);
	assert_eq!(target_time_setting(t), "2026-12-06 10:15:00.001234+00");
}

#[test]
fn listed_objects_become_segments_labels_and_never_history_or_junk() {
	let prefix = "pitr/db-7/wal/";
	let listed: Vec<Listed> = [
		"pitr/db-7/wal/000000010000000000000004.gz",
		"pitr/db-7/wal/000000010000000000000003.gz",
		"pitr/db-7/wal/000000010000000000000003.00000028.backup.gz",
		"pitr/db-7/wal/00000002.history.gz",
		"pitr/db-7/wal/notes.txt",
		"pitr/db-7/wal/000000010000000000000005",
	]
	.iter()
	.map(|key| Listed {
		key: (*key).to_owned(),
		last_modified: at(1, 0, 0),
	})
	.collect();
	let names: Vec<String> = wal_objects(prefix, &listed, &HashMap::new())
		.into_iter()
		.map(|w| w.name)
		.collect();
	assert_eq!(
		names,
		[
			"000000010000000000000003",
			"000000010000000000000003.00000028.backup",
			"000000010000000000000004",
		]
	);
}

#[test]
fn a_restore_starts_from_the_newest_base_before_the_time() {
	let bases = [
		base(3, "000000010000000000000070", at(3, 3, 1)),
		base(1, "000000010000000000000010", at(1, 3, 2)),
		base(2, "000000010000000000000040", at(2, 3, 3)),
	];
	let archive = segments(0x10, 0x90, at(1, 3, 0));
	let chosen = plan(&bases, &archive, Some(at(3, 20, 0)), at(2, 12, 0)).unwrap();
	assert_eq!(chosen.base.id, 2);
	assert_eq!(chosen.wal.first().unwrap().name, "000000010000000000000040");
	// Completed every half hour from 01 Dec 03:00: segment 0x52 completes at 12:00 sharp, so
	// 0x53 is the first to complete after the target, and 0x54 follows it.
	assert_eq!(chosen.wal.last().unwrap().name, "000000010000000000000054");
	assert!(!chosen.to_end);
	assert!(
		chosen
			.wal
			.windows(2)
			.all(|pair| pair[0].name < pair[1].name)
	);
}

#[test]
fn a_restore_to_the_instant_a_base_finished_uses_that_base() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	let archive = segments(0x10, 0x20, at(1, 3, 0));
	let chosen = plan(&bases, &archive, Some(at(1, 9, 0)), at(1, 3, 2)).unwrap();
	assert_eq!(chosen.base.id, 1);
	assert_eq!(chosen.wal.first().unwrap().name, "000000010000000000000010");
}

#[test]
fn the_label_of_a_base_is_not_a_segment_to_replay() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	let mut archive = segments(0x10, 0x12, at(1, 3, 0));
	archive.push(wal("000000010000000000000010.00000028.backup", at(1, 3, 1)));
	archive.sort_by(|a, b| a.name.cmp(&b.name));
	let chosen = plan(&bases, &archive, Some(at(1, 9, 0)), at(1, 4, 0)).unwrap();
	assert!(chosen.wal.iter().all(|w| w.name.len() == 24));
}

#[test]
fn a_time_outside_the_archive_is_refused_with_the_edge() {
	let bases = [
		base(1, "000000010000000000000010", at(1, 3, 2)),
		base(2, "000000010000000000000040", at(2, 3, 3)),
	];
	let archive = segments(0x10, 0x60, at(1, 3, 0));
	let until = Some(at(2, 20, 0));
	assert_eq!(
		plan(&bases, &archive, until, at(1, 2, 0)).unwrap_err(),
		PlanError::BeforeFirstBase("2026-12-01T03:02:00Z".to_owned())
	);
	assert_eq!(
		plan(&bases, &archive, until, at(2, 20, 1)).unwrap_err(),
		PlanError::AfterArchive("2026-12-02T20:00:00Z".to_owned())
	);
	assert_eq!(
		plan(&bases, &archive, None, at(2, 4, 0)).unwrap_err(),
		PlanError::NothingArchived
	);
	assert_eq!(
		plan(&[], &archive, until, at(2, 4, 0)).unwrap_err(),
		PlanError::NoBase
	);
}

#[test]
fn a_restore_needs_the_segment_its_base_starts_at() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	// Retention or a lost object took 0x10; the archive starts at 0x11.
	let archive = segments(0x11, 0x20, at(1, 3, 10));
	assert_eq!(
		plan(&bases, &archive, Some(at(1, 9, 0)), at(1, 4, 0)).unwrap_err(),
		PlanError::MissingWal("000000010000000000000010".to_owned())
	);
}

#[test]
fn retention_keeps_the_newest_bases_and_the_wal_they_start_from() {
	let bases = [
		base(1, "000000010000000000000010", at(1, 3, 2)),
		base(2, "000000010000000000000040", at(2, 3, 3)),
		base(3, "000000010000000000000070", at(3, 3, 1)),
	];
	let mut archive = segments(0x10, 0x80, at(1, 3, 0));
	archive.push(wal("00000002.history", at(1, 3, 0)));
	archive.push(wal("000000010000000000000040.00000028.backup", at(2, 3, 0)));
	archive.sort_by(|a, b| a.name.cmp(&b.name));

	let gone = expired(&bases, 2, &archive);
	assert_eq!(gone.bases.iter().map(|b| b.id).collect::<Vec<_>>(), [1]);
	// Base 2 is the oldest kept: everything before segment 0x40 goes, 0x40 and its label stay.
	assert_eq!(gone.wal_keys.len(), 0x30);
	assert_eq!(
		gone.wal_keys.first().unwrap(),
		"pitr/db-7/wal/000000010000000000000010.gz"
	);
	assert_eq!(
		gone.wal_keys.last().unwrap(),
		"pitr/db-7/wal/00000001000000000000003F.gz"
	);
	assert!(gone.wal_keys.iter().all(|k| !k.contains("history")));
}

#[test]
fn retention_with_fewer_bases_than_kept_removes_no_base_and_the_wal_before_the_oldest() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	let archive = segments(0x0C, 0x20, at(1, 2, 0));
	let gone = expired(&bases, 7, &archive);
	assert!(gone.bases.is_empty());
	assert_eq!(
		gone.wal_keys,
		[
			"pitr/db-7/wal/00000001000000000000000C.gz",
			"pitr/db-7/wal/00000001000000000000000D.gz",
			"pitr/db-7/wal/00000001000000000000000E.gz",
			"pitr/db-7/wal/00000001000000000000000F.gz",
		]
	);
	assert_eq!(expired(&[], 7, &archive), Expired::default());
}

#[test]
fn a_database_without_a_base_backup_gets_one_at_once_and_retries_a_failure_after_a_while() {
	let daily = "0 3 * * *";
	assert!(base_due(daily, None, None, false, at(6, 10, 0)));
	// Started yesterday at 03:00 and succeeded: next is today 03:00.
	assert!(base_due(daily, Some(at(5, 3, 0)), None, true, at(6, 3, 0)));
	assert!(!base_due(
		daily,
		Some(at(5, 3, 0)),
		None,
		true,
		at(6, 2, 59)
	));
	// Never succeeded: 15 minutes between tries, whatever the schedule.
	assert!(!base_due(
		daily,
		Some(at(6, 10, 0)),
		None,
		false,
		at(6, 10, 14)
	));
	assert!(base_due(
		daily,
		Some(at(6, 10, 0)),
		None,
		false,
		at(6, 10, 15)
	));
}

#[test]
fn a_drill_replays_the_whole_archive() {
	let bases = [base(1, "000000010000000000000010", at(6, 3, 2))];
	assert_eq!(
		drill_target(&bases, Some(at(6, 11, 59))).unwrap(),
		at(6, 11, 59),
		"to the end, so it never asks for a time after the last commit"
	);
	let archive = segments(0x10, 0x20, at(6, 3, 0));
	let chosen = plan(&bases, &archive, Some(at(6, 11, 59)), at(6, 11, 59)).unwrap();
	assert!(chosen.to_end, "the drill's server gets no target time");
	assert_eq!(chosen.wal.len(), 17);
	assert_eq!(
		drill_target(&bases, Some(at(6, 3, 1))).unwrap_err(),
		PlanError::NotYet("2026-12-06T03:02:00Z".to_owned())
	);
	assert_eq!(
		drill_target(&bases, None).unwrap_err(),
		PlanError::NothingArchived
	);
	assert_eq!(
		drill_target(&[], Some(at(6, 11, 0))).unwrap_err(),
		PlanError::NoBase
	);
}

#[test]
fn a_drill_reads_the_archive_as_it_is_when_it_runs_not_as_it_was_when_queued() {
	let bases = [base(1, "000000010000000000000010", at(6, 3, 2))];
	let archive = segments(0x10, 0x1A, at(6, 3, 0));
	// Queued when the archive reached 05:00 (drill row: 05:00); by the time it runs the last
	// segment, 0x1A, completed at 08:00 and was shipped.
	let queued = drill_target(&bases, Some(at(6, 5, 0))).unwrap();
	assert_eq!(queued, at(6, 5, 0));
	let run = drill_plan(&bases, &archive, Some(at(6, 8, 0))).unwrap();
	assert!(
		run.to_end,
		"no target time, so no commit has to be found after it"
	);
	assert_eq!(run.wal.last().unwrap().name, "00000001000000000000001A");
	assert_eq!(run.wal.len(), 11);
}

#[test]
fn a_target_at_the_end_of_the_archive_has_no_target_time_and_one_before_it_does() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	let archive = segments(0x10, 0x14, at(1, 3, 0));
	let until = at(1, 5, 0);
	assert!(plan(&bases, &archive, Some(until), until).unwrap().to_end);
	assert!(
		!plan(
			&bases,
			&archive,
			Some(until),
			until - time::Duration::seconds(1)
		)
		.unwrap()
		.to_end
	);
}

#[test]
fn an_outage_that_uploaded_late_segments_does_not_drop_the_one_the_target_needs() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	// Completed every half hour, all uploaded after the target on the 2nd.
	let archive = segments(0x10, 0x20, at(1, 3, 0));
	let chosen = plan(&bases, &archive, Some(at(1, 11, 0)), at(1, 5, 10)).unwrap();
	// 0x15 completes at 05:30, the first after 05:10; 0x16 follows it.
	assert_eq!(chosen.wal.last().unwrap().name, "000000010000000000000016");
	assert_eq!(chosen.wal.len(), 7);
}

/// A spool that stalled records a completion time for every segment that waited when it
/// drained: all of them after the target. The choice stops two segments in, short of the commit
/// the target needs, and what follows must be offered to the restore instead of dropping the
/// target.
#[test]
fn a_stalled_archive_leaves_the_target_in_wal_the_choice_did_not_take() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	// Segments 0x10..=0x20 completed every half hour from 03:00, but the spool stalled after
	// 0x11 and recorded the rest at 11:00, when it drained; the target is 05:10.
	let mut archive = segments(0x10, 0x20, at(1, 3, 0));
	for w in &mut archive[2..] {
		w.completed_at = Some(at(1, 11, 0));
	}
	let chosen = plan(&bases, &archive, Some(at(1, 11, 0)), at(1, 5, 10)).unwrap();
	assert_eq!(chosen.wal.last().unwrap().name, "000000010000000000000013");
	let further = chosen.further_wal(&archive);
	assert_eq!(further.first().unwrap().name, "000000010000000000000014");
	assert_eq!(further.last().unwrap().name, "000000010000000000000020");
	assert_eq!(chosen.wal.len() + further.len(), archive.len());
}

#[test]
fn nothing_follows_a_choice_that_took_the_end_of_the_archive_or_meets_a_gap() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	let mut archive = segments(0x10, 0x14, at(1, 3, 0));
	let until = at(1, 5, 0);
	let chosen = plan(&bases, &archive, Some(until), until).unwrap();
	assert!(chosen.further_wal(&archive).is_empty());

	let chosen = plan(&bases, &archive, Some(until), at(1, 3, 10)).unwrap();
	assert_eq!(chosen.wal.last().unwrap().name, "000000010000000000000012");
	archive.remove(3);
	assert!(
		chosen.further_wal(&archive).is_empty(),
		"a missing segment ends what can be read on"
	);
}

#[test]
fn a_missing_segment_in_the_middle_is_a_gap_with_its_predecessor_named() {
	let bases = [base(1, "0000000100000000000000FD", at(1, 3, 2))];
	let mut archive: Vec<WalObjectInfo> = [
		"0000000100000000000000FD",
		"0000000100000000000000FE",
		"000000010000000100000000",
		"000000010000000100000002",
	]
	.iter()
	.enumerate()
	.map(|(n, name)| {
		wal(
			name,
			at(1, 3, 0) + time::Duration::minutes(30 * i64::try_from(n).unwrap()),
		)
	})
	.collect();
	// 0xFF is skipped by the numbering: FE is followed by the next high word's 0.
	assert_eq!(
		plan(&bases, &archive, Some(at(1, 9, 0)), at(1, 4, 0)).unwrap_err(),
		PlanError::Gap("0000000100000000000000FE".to_owned())
	);
	archive.insert(2, wal("0000000100000000000000FF", at(1, 3, 45)));
	assert_eq!(
		plan(&bases, &archive, Some(at(1, 9, 0)), at(1, 9, 0)).unwrap_err(),
		PlanError::Gap("000000010000000100000000".to_owned()),
		"the roll over to the next high word is not a gap, a missing 1 is"
	);
	assert_eq!(
		next_segment("0000000100000000000000FF").as_deref(),
		Some("000000010000000100000000")
	);
	assert_eq!(
		next_segment("00000001000000000000000F").as_deref(),
		Some("000000010000000000000010")
	);
	assert_eq!(next_segment("000000010000000000000010.backup"), None);
}

#[test]
fn a_timeline_change_in_the_archive_is_a_gap() {
	let bases = [base(1, "000000010000000000000010", at(1, 3, 2))];
	let mut archive = segments(0x10, 0x11, at(1, 3, 0));
	archive.push(wal("000000020000000000000012", at(1, 4, 0)));
	assert_eq!(
		plan(&bases, &archive, Some(at(1, 9, 0)), at(1, 9, 0)).unwrap_err(),
		PlanError::Gap("000000010000000000000011".to_owned())
	);
}

#[test]
fn a_base_taken_before_pitr_was_turned_on_again_is_due_again_at_once() {
	let daily = "0 3 * * *";
	// Turned back on at 10:00; the newest base started yesterday and succeeded.
	assert!(base_due(
		daily,
		Some(at(5, 3, 0)),
		Some(at(6, 10, 0)),
		false,
		at(6, 10, 1)
	));
	// The new base started after it was turned on, and has not succeeded: retry after 15 min.
	assert!(!base_due(
		daily,
		Some(at(6, 10, 1)),
		Some(at(6, 10, 0)),
		false,
		at(6, 10, 5)
	));
	assert!(base_due(
		daily,
		Some(at(6, 10, 1)),
		Some(at(6, 10, 0)),
		false,
		at(6, 10, 16)
	));
	assert!(!base_due(
		daily,
		Some(at(6, 10, 1)),
		Some(at(6, 10, 0)),
		true,
		at(6, 10, 16)
	));
}

// --- through the API ---------------------------------------------------------------------

mod api {
	use axum::Router;
	use axum::http::StatusCode;
	use serde_json::{Value, json};
	use sqlx::PgPool;

	use super::at;
	use crate::tests::{
		app, call, db_test, join_as_project_reader, server_id, user_id, user_with_team,
	};

	struct Fx {
		app: Router,
		db: PgPool,
		token: String,
		team: i64,
		project: i64,
		database: i64,
		target: i64,
	}

	impl Fx {
		async fn new(db: PgPool, engine: &str) -> Self {
			let app = app(db.clone()).await;
			let (token, team) = user_with_team(&app, "alice").await;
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
			let server = server_id(&db, team).await;
			let (status, body) = call(
				&app,
				"POST",
				&format!("/api/v1/teams/{team}/projects/{project}/databases"),
				Some(&token),
				Some(json!({ "name": "orders", "engine": engine, "server_id": server })),
			)
			.await;
			assert!(status.is_success(), "{status} {body}");
			let database = body["id"].as_i64().unwrap();
			sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
			sqlx::query(
				"UPDATE databases SET status = 'running', container_id = 'abc' WHERE id = $1",
			)
			.bind(database)
			.execute(&db)
			.await
			.unwrap();
			let target = 9901;
			crate::tests::dbs::add_backup_target(&db, target, team, "s3").await;
			Self {
				app,
				db,
				token,
				team,
				project,
				database,
				target,
			}
		}

		fn url(&self, tail: &str) -> String {
			format!(
				"/api/v1/teams/{}/projects/{}/databases/{}{tail}",
				self.team, self.project, self.database
			)
		}

		async fn settings(&self, body: Value) -> (StatusCode, Value) {
			call(
				&self.app,
				"PUT",
				&self.url("/settings"),
				Some(&self.token),
				Some(body),
			)
			.await
		}

		/// A base backup that finished at `finished` and an archive that reaches `until`.
		async fn archive(&self, finished: time::OffsetDateTime, until: time::OffsetDateTime) {
			sqlx::query(
				"INSERT INTO pitr_base_backups (database_id, status, key, size, sha256,
					start_segment, started_at, finished_at)
				VALUES ($1, 'succeeded', 'pitr/db-1/base/x.tar.gz', 10, 'ab',
					'000000010000000000000010', $2, $2)",
			)
			.bind(self.database)
			.bind(finished)
			.execute(&self.db)
			.await
			.unwrap();
			sqlx::query("UPDATE databases SET pitr_enabled = TRUE, backup_target_id = $2, pitr_archived_until = $3 WHERE id = $1")
				.bind(self.database)
				.bind(self.target)
				.bind(until)
				.execute(&self.db)
				.await
				.unwrap();
		}

		async fn restore(&self, token: &str, time: &str) -> (StatusCode, Value) {
			call(
				&self.app,
				"POST",
				&self.url("/pitr/restore"),
				Some(token),
				Some(json!({ "target_time": time, "name": "orders-before" })),
			)
			.await
		}
	}

	/// The server that replays the WAL of a restore is replaced once recovery has finished, so the
	/// database is not `running` while it is the one that runs: a client that connects then is
	/// cut off a second later, and the API names a container that is about to be removed.
	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_restore_is_running_only_with_its_final_container(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		let id = crate::ids::DatabaseId(f.database);
		sqlx::query("UPDATE databases SET status = 'pending', container_id = NULL WHERE id = $1")
			.bind(f.database)
			.execute(&db)
			.await
			.unwrap();
		let row = || async {
			sqlx::query_as::<_, (String, Option<String>)>(
				"SELECT status, container_id FROM databases WHERE id = $1",
			)
			.bind(f.database)
			.fetch_one(&db)
			.await
			.unwrap()
		};

		crate::databases::run::mark_deployed(&db, id, "replay", false)
			.await
			.unwrap();
		assert_eq!(
			row().await,
			("pending".to_owned(), Some("replay".to_owned()))
		);

		crate::databases::run::mark_deployed(&db, id, "final", true)
			.await
			.unwrap();
		assert_eq!(
			row().await,
			("running".to_owned(), Some("final".to_owned()))
		);
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn point_in_time_recovery_needs_a_target_and_postgres(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		let (status, body) = f.settings(json!({ "pitr_enabled": true })).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
		assert!(body.to_string().contains("backup target"), "{body}");

		let (status, body) = f
			.settings(json!({
				"pitr_enabled": true, "backup_target_id": f.target, "pitr_base_schedule": "every day",
			}))
			.await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
		assert!(body.to_string().contains("pitr_base_schedule"), "{body}");

		let (status, body) = f
			.settings(json!({ "pitr_enabled": true, "backup_target_id": f.target }))
			.await;
		assert_eq!(
			status,
			StatusCode::ACCEPTED,
			"turning it on recreates the container: {body}"
		);
		assert_eq!(body["pitr_enabled"], true);
		assert_eq!(body["pitr_base_schedule"], "0 3 * * *");
		let kinds = crate::tests::dbs::job_kinds(&db, f.database).await;
		assert_eq!(kinds, ["database_provision"]);

		let mysql = Fx::new_named(&f, "mysql").await;
		let (status, body) = f
			.settings_of(
				mysql,
				json!({ "pitr_enabled": true, "backup_target_id": f.target }),
			)
			.await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
		assert!(body.to_string().contains("Postgres only"), "{body}");
	}

	/// A backup target whose address the outbound policy never reaches would save and then fail
	/// at its first restore, so saving it is refused, with the reason and what to use instead.
	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_backup_target_on_loopback_is_refused_when_it_is_saved(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		let url = format!("/api/v1/teams/{}/backup-targets", f.team);
		let body = |endpoint: &str, name: &str| {
			json!({
				"name": name, "endpoint": endpoint, "region": "us-east-1", "bucket": "b",
				"path_style": true, "prefix": "", "access_key_id": "k", "secret_access_key": "s",
			})
		};
		let before = crate::tests::dbs::target_count(&db).await;
		for endpoint in [
			"http://localhost:9000",
			"https://localhost:9000",
			"http://127.0.0.1:9000",
			"https://127.0.0.1:9000",
			"http://[::1]:9000",
		] {
			let (status, answer) = call(
				&f.app,
				"POST",
				&url,
				Some(&f.token),
				Some(body(endpoint, "loop")),
			)
			.await;
			assert_eq!(
				status,
				StatusCode::UNPROCESSABLE_ENTITY,
				"{endpoint}: {answer}"
			);
			let message = answer["error"].as_str().unwrap();
			assert!(message.contains("never connects to localhost"), "{message}");
			assert!(
				message.contains("private address"),
				"says what to use: {message}"
			);
		}
		assert_eq!(crate::tests::dbs::target_count(&db).await, before);

		let (status, answer) = call(
			&f.app,
			"POST",
			&url,
			Some(&f.token),
			Some(body("https://s3.example.com", "remote")),
		)
		.await;
		assert!(status.is_success(), "{status} {answer}");
	}

	impl Fx {
		/// Another database of the same project and engine `engine`.
		async fn new_named(&self, engine: &str) -> i64 {
			let server = server_id(&self.db, self.team).await;
			let (status, body) = call(
				&self.app,
				"POST",
				&format!(
					"/api/v1/teams/{}/projects/{}/databases",
					self.team, self.project
				),
				Some(&self.token),
				Some(json!({ "name": engine, "engine": engine, "server_id": server })),
			)
			.await;
			assert!(status.is_success(), "{status} {body}");
			body["id"].as_i64().unwrap()
		}

		async fn settings_of(&self, database: i64, body: Value) -> (StatusCode, Value) {
			call(
				&self.app,
				"PUT",
				&format!(
					"/api/v1/teams/{}/projects/{}/databases/{database}/settings",
					self.team, self.project
				),
				Some(&self.token),
				Some(body),
			)
			.await
		}
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_restore_outside_the_archive_is_refused_and_inside_it_makes_a_new_database(
		db: PgPool,
	) {
		let f = Fx::new(db.clone(), "postgres").await;
		let (status, body) = f.restore(&f.token, "2026-12-05T10:00:00Z").await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
		assert!(body.to_string().contains("no base backup"), "{body}");

		f.archive(at(1, 3, 0), at(1, 12, 0)).await;
		for (time, edge) in [
			("2026-12-01T02:59:59Z", "before the oldest base backup"),
			("2026-12-01T12:00:01Z", "after the newest WAL"),
		] {
			let (status, body) = f.restore(&f.token, time).await;
			assert_eq!(status, StatusCode::BAD_REQUEST, "{time}: {body}");
			assert!(body.to_string().contains(edge), "{time}: {body}");
		}
		let (status, body) = f.restore(&f.token, "yesterday").await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
		let databases: i64 = sqlx::query_scalar("SELECT count(*) FROM databases")
			.fetch_one(&db)
			.await
			.unwrap();
		assert_eq!(databases, 1, "a refused restore makes nothing");

		let (status, body) = f.restore(&f.token, "2026-12-01T09:30:00+02:00").await;
		assert_eq!(status, StatusCode::ACCEPTED, "{body}");
		let copy = body["database_id"].as_i64().unwrap();
		assert_eq!(body["status"], "pending");

		let (same_credentials, same_server, pitr, name): (bool, bool, bool, String) =
			sqlx::query_as(
				"SELECT c.credentials = s.credentials, c.server_id = s.server_id, c.pitr_enabled, c.name
				FROM databases c, databases s WHERE c.id = $1 AND s.id = $2",
			)
			.bind(copy)
			.bind(f.database)
			.fetch_one(&db)
			.await
			.unwrap();
		assert!(same_credentials && same_server);
		assert!(!pitr, "the copy does not archive on its own");
		assert_eq!(name, "orders-before");
		let (source, time): (i64, time::OffsetDateTime) = sqlx::query_as(
			"SELECT source_database_id, target_time FROM pitr_restores WHERE database_id = $1",
		)
		.bind(copy)
		.fetch_one(&db)
		.await
		.unwrap();
		assert_eq!((source, time), (f.database, at(1, 7, 30)));
		assert_eq!(
			crate::tests::dbs::job_kinds(&db, copy).await,
			["pitr_restore"],
			"the restore is queued on the new database"
		);
		assert_eq!(crate::tests::dbs::job_kinds(&db, f.database).await.len(), 0);
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_restore_onto_a_draining_server_is_refused_like_a_plain_create(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		f.archive(at(1, 3, 0), at(1, 12, 0)).await;
		sqlx::query("UPDATE servers SET draining_since = NOW()")
			.execute(&db)
			.await
			.unwrap();

		let (status, body) = f.restore(&f.token, "2026-12-01T09:30:00Z").await;
		assert_eq!(status, StatusCode::CONFLICT, "{body}");
		assert_eq!(
			body["error"],
			"local is being drained and takes no new resources. Pick another server."
		);
		let databases: i64 = sqlx::query_scalar("SELECT count(*) FROM databases")
			.fetch_one(&db)
			.await
			.unwrap();
		assert_eq!(databases, 1, "a refused restore makes nothing");

		sqlx::query("UPDATE servers SET draining_since = NULL")
			.execute(&db)
			.await
			.unwrap();
		let (status, body) = f.restore(&f.token, "2026-12-01T09:30:00Z").await;
		assert_eq!(status, StatusCode::ACCEPTED, "{body}");
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn only_someone_who_may_create_and_update_databases_can_restore(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		f.archive(at(1, 3, 0), at(1, 12, 0)).await;
		let (bob_token, _) = user_with_team(&f.app, "bob").await;
		let bob = user_id(&db, "bob").await;
		join_as_project_reader(&db, f.team, bob, 8800).await;

		let (status, _) = f.restore(&bob_token, "2026-12-01T09:00:00Z").await;
		assert_eq!(status, StatusCode::FORBIDDEN);
		let count: i64 = sqlx::query_scalar("SELECT count(*) FROM databases")
			.fetch_one(&db)
			.await
			.unwrap();
		assert_eq!(count, 1);
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn the_overview_says_how_far_a_restore_reaches(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		let (status, body) = call(&f.app, "GET", &f.url("/pitr"), Some(&f.token), None).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		assert_eq!(body["enabled"], false);
		assert_eq!(body["restorable_from"], Value::Null);

		f.archive(at(1, 3, 0), at(1, 12, 0)).await;
		let (_, body) = call(&f.app, "GET", &f.url("/pitr"), Some(&f.token), None).await;
		assert_eq!(body["enabled"], true);
		assert_eq!(body["restorable_from"], "2026-12-01T03:00:00Z");
		assert_eq!(body["restorable_until"], "2026-12-01T12:00:00Z");
		assert_eq!(
			body["base_backups"][0]["start_segment"],
			"000000010000000000000010"
		);
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_destination_that_holds_a_wal_archive_cannot_be_deleted_or_swapped(db: PgPool) {
		let f = Fx::new(db.clone(), "postgres").await;
		let other = 9902;
		crate::tests::dbs::add_backup_target(&db, other, f.team, "other").await;
		let (status, body) = f
			.settings(json!({ "pitr_enabled": true, "backup_target_id": f.target }))
			.await;
		assert_eq!(status, StatusCode::ACCEPTED, "{body}");
		let enabled: bool =
			sqlx::query_scalar("SELECT pitr_enabled_at IS NOT NULL FROM databases WHERE id = $1")
				.bind(f.database)
				.fetch_one(&db)
				.await
				.unwrap();
		assert!(
			enabled,
			"turning it on is recorded, so a new base backup is due"
		);

		let url = format!("/api/v1/teams/{}/backup-targets/{}", f.team, f.target);
		let (status, body) = call(&f.app, "DELETE", &url, Some(&f.token), None).await;
		assert_eq!(status, StatusCode::CONFLICT, "{body}");
		assert!(
			body.to_string().contains("orders"),
			"names the database: {body}"
		);
		assert!(body.to_string().contains("point-in-time"), "{body}");
		let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM backup_targets WHERE id = $1")
			.bind(f.target)
			.fetch_one(&db)
			.await
			.unwrap();
		assert_eq!(kept, 1);

		let (status, body) = f
			.settings(json!({ "pitr_enabled": true, "backup_target_id": other }))
			.await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
		assert!(body.to_string().contains("off before changing"), "{body}");

		let (status, body) = f
			.settings(json!({ "backup_target_id": f.target, "pitr_enabled": false }))
			.await;
		assert_eq!(status, StatusCode::ACCEPTED, "{body}");
		let cleared: bool =
			sqlx::query_scalar("SELECT pitr_enabled_at IS NULL FROM databases WHERE id = $1")
				.bind(f.database)
				.fetch_one(&db)
				.await
				.unwrap();
		assert!(cleared);
		let (status, body) = call(&f.app, "DELETE", &url, Some(&f.token), None).await;
		assert_eq!(status, StatusCode::OK, "{body}");
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_settings_update_that_omits_pitr_leaves_it_on_without_recreating_the_container(
		db: PgPool,
	) {
		let f = Fx::new(db.clone(), "postgres").await;
		let (status, body) = f
			.settings(json!({
				"pitr_enabled": true, "backup_target_id": f.target, "pitr_base_schedule": "0 5 * * *",
			}))
			.await;
		assert_eq!(status, StatusCode::ACCEPTED, "{body}");
		sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();

		let (status, body) = f
			.settings(json!({ "backup_target_id": f.target, "backup_keep": 3 }))
			.await;
		assert_eq!(status, StatusCode::OK, "nothing to recreate: {body}");
		assert_eq!(body["pitr_enabled"], true);
		assert_eq!(body["pitr_base_schedule"], "0 5 * * *");
		assert_eq!(body["backup_keep"], 3);
		assert!(
			crate::tests::dbs::job_kinds(&db, f.database)
				.await
				.is_empty()
		);
	}
}
