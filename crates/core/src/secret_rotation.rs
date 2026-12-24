//! `podkit rotate-secrets [--dry-run]`: moves every value sealed with the age identities in
//! `AGE_SECRET_KEY` to the first one, after the operator has put a new identity first.
//!
//! Sealed values sit in `bytea` columns, written from many places, so the columns are read
//! from the database catalog and a value counts when it starts with the age file header.
//! Other `bytea` data (images, SBOMs, transcripts) is never loaded. A value is rewritten
//! only when some identity opens it, and the write is guarded by the old value, so a value
//! changed while the job runs is left for the next run.

use crypto::age::SecretBox;
use futures_util::TryStreamExt;
use sqlx::PgPool;

/// The first bytes of every age file.
pub(crate) const AGE_HEADER: &[u8] = b"age-encryption.org/v1\n";

/// What one run did to one column.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ColumnReport {
	pub table: String,
	pub column: String,
	/// Sealed again to the first identity (with `--dry-run`: would be).
	pub moved: u64,
	/// Already opened by the first identity alone.
	pub current: u64,
	/// No identity opens it; left as it is.
	pub unopenable: u64,
	/// Changed while the job ran; left for the next run.
	pub raced: u64,
}

impl ColumnReport {
	fn touched(&self) -> bool {
		self.moved + self.current + self.unopenable + self.raced > 0
	}
}

fn quote(ident: &str) -> String {
	format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Every `bytea` column of the current schema.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub async fn bytea_columns(db: &PgPool) -> Result<Vec<(String, String)>, sqlx::Error> {
	sqlx::query_as::<_, (String, String)>(
		"SELECT c.relname::text, a.attname::text
		 FROM pg_attribute a
		 JOIN pg_class c ON c.oid = a.attrelid
		 WHERE c.relnamespace = current_schema()::regnamespace
		   AND c.relkind = 'r'
		   AND a.attnum > 0
		   AND NOT a.attisdropped
		   AND a.atttypid = 'bytea'::regtype
		 ORDER BY 1, 2",
	)
	.fetch_all(db)
	.await
}

/// Moves what is sealed to the first identity of `secrets`. With `dry_run` nothing is
/// written and `moved` counts what would be.
///
/// # Errors
/// Returns an error if the database fails.
pub async fn rotate(
	db: &PgPool,
	secrets: &SecretBox,
	dry_run: bool,
) -> Result<Vec<ColumnReport>, sqlx::Error> {
	let mut reports = Vec::new();
	for (table, column) in bytea_columns(db).await? {
		let (t, c) = (quote(&table), quote(&column));
		let select = format!(
			"SELECT ctid::text, {c} FROM {t} WHERE substring({c} from 1 for {}) = $1",
			AGE_HEADER.len()
		);
		let update = format!("UPDATE {t} SET {c} = $1 WHERE ctid = $2::text::tid AND {c} = $3");
		let mut report = ColumnReport {
			table,
			column,
			..ColumnReport::default()
		};
		let mut rows = sqlx::query_as::<_, (String, Vec<u8>)>(sqlx::AssertSqlSafe(select.as_str()))
			.bind(AGE_HEADER)
			.fetch(db);
		while let Some((ctid, sealed)) = rows.try_next().await? {
			match secrets.reseal(&sealed) {
				Ok(None) => report.current += 1,
				Err(_) => report.unopenable += 1,
				Ok(Some(_)) if dry_run => report.moved += 1,
				Ok(Some(fresh)) => {
					let done = sqlx::query(sqlx::AssertSqlSafe(update.as_str()))
						.bind(fresh)
						.bind(&ctid)
						.bind(&sealed)
						.execute(db)
						.await?;
					if done.rows_affected() > 0 {
						report.moved += 1;
					} else {
						report.raced += 1;
					}
				}
			}
		}
		if report.touched() {
			reports.push(report);
		}
	}
	Ok(reports)
}

/// `podkit rotate-secrets [--dry-run]`. `None` when that is not the command.
///
/// The exit code is 0 when every sealed value now opens under the first identity, 1 when
/// some value opens under none of the identities or changed while the job ran (so the old
/// identity must stay), and 2 for a usage or database error.
pub async fn cli(database_url: &str, secrets: &SecretBox) -> Option<i32> {
	let args: Vec<String> = std::env::args().collect();
	if args.get(1).map(String::as_str) != Some("rotate-secrets") {
		return None;
	}
	let dry_run = match args.get(2).map(String::as_str) {
		None => false,
		Some("--dry-run") if args.len() == 3 => true,
		Some(_) => {
			eprintln!("usage: podkit rotate-secrets [--dry-run]");
			return Some(2);
		}
	};
	let db = match crate::db::connect(database_url).await {
		Ok(db) => db,
		Err(e) => {
			eprintln!("cannot connect to the database: {e}");
			return Some(2);
		}
	};
	let reports = match rotate(&db, secrets, dry_run).await {
		Ok(reports) => reports,
		Err(e) => {
			eprintln!("rotation failed: {e}");
			return Some(2);
		}
	};
	let verb = if dry_run { "would move" } else { "moved" };
	let (mut moved, mut current, mut unopenable, mut raced) = (0, 0, 0, 0);
	for r in &reports {
		println!(
			"{}.{}: {verb} {}, already current {}, unopenable {}, changed meanwhile {}",
			r.table, r.column, r.moved, r.current, r.unopenable, r.raced
		);
		moved += r.moved;
		current += r.current;
		unopenable += r.unopenable;
		raced += r.raced;
	}
	println!(
		"{verb} {moved}, already current {current}, unopenable {unopenable}, changed meanwhile {raced}"
	);
	if unopenable > 0 {
		eprintln!(
			"{unopenable} sealed value(s) open under none of the identities in AGE_SECRET_KEY; \
			 keep every identity you have until they are accounted for"
		);
	}
	if raced > 0 {
		eprintln!("{raced} value(s) changed while this ran; run it again");
	}
	Some(i32::from(unopenable > 0 || raced > 0))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tests::{PgPool, db_test};
	use crypto::age::generate_identity;

	/// A classic `AGE-SECRET-KEY-1...` identity, standing for the key of an existing install.
	const CLASSIC: &str =
		"AGE-SECRET-KEY-1QYPQXPQ9QCRSSZG2PVXQ6RS0ZQG3YYC5Z5TPWXQERGD3C8G7RUSQGPQYEE";

	type Row<'a> = (Option<&'a [u8]>, Option<&'a [u8]>);

	async fn scratch(db: &PgPool, rows: &[Row<'_>]) {
		sqlx::query("CREATE TABLE rotation_scratch (id serial, sealed bytea, other bytea)")
			.execute(db)
			.await
			.unwrap();
		for (sealed, other) in rows {
			sqlx::query("INSERT INTO rotation_scratch (sealed, other) VALUES ($1, $2)")
				.bind(sealed)
				.bind(other)
				.execute(db)
				.await
				.unwrap();
		}
	}

	async fn column(db: &PgPool, name: &str) -> Vec<Option<Vec<u8>>> {
		sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT {name} FROM rotation_scratch ORDER BY id"
		)))
		.fetch_all(db)
		.await
		.unwrap()
	}

	fn counts(reports: &[ColumnReport], column: &str) -> (u64, u64, u64, u64) {
		let r = reports
			.iter()
			.find(|r| r.table == "rotation_scratch" && r.column == column)
			.unwrap_or_else(|| panic!("no report for {column}: {reports:?}"));
		(r.moved, r.current, r.unopenable, r.raced)
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn rotate_moves_old_values_and_leaves_everything_else(db: PgPool) {
		let new = generate_identity();
		let classic = SecretBox::from_identity_str(CLASSIC).unwrap();
		let moved_box = SecretBox::from_identity_str(&format!("{new} {CLASSIC}")).unwrap();
		let only_new = SecretBox::from_identity_str(&new).unwrap();

		let old_a = classic.encrypt("alpha").unwrap();
		let old_b = classic.encrypt("beta").unwrap();
		let current = only_new.encrypt("gamma").unwrap();
		let stranger = SecretBox::from_identity_str(&generate_identity())
			.unwrap()
			.encrypt("lost")
			.unwrap();
		let image: &[u8] = b"\x89PNG not a secret";
		scratch(
			&db,
			&[
				(Some(&old_a), Some(&old_b)),
				(Some(&current), None),
				(Some(&stranger), Some(image)),
				(Some(b"age-encryption.org/v1\nbroken"), None),
				(None, None),
			],
		)
		.await;
		let before = (column(&db, "sealed").await, column(&db, "other").await);

		let dry = rotate(&db, &moved_box, true).await.unwrap();
		assert_eq!(counts(&dry, "sealed"), (1, 1, 2, 0));
		assert_eq!(counts(&dry, "other"), (1, 0, 0, 0));
		assert_eq!(
			(column(&db, "sealed").await, column(&db, "other").await),
			before,
			"a dry run writes nothing"
		);

		let run = rotate(&db, &moved_box, false).await.unwrap();
		assert_eq!(counts(&run, "sealed"), (1, 1, 2, 0));
		assert_eq!(counts(&run, "other"), (1, 0, 0, 0));
		let (sealed, other) = (column(&db, "sealed").await, column(&db, "other").await);
		assert_eq!(
			only_new.decrypt(sealed[0].as_ref().unwrap()).unwrap(),
			"alpha"
		);
		assert_eq!(
			only_new.decrypt(other[0].as_ref().unwrap()).unwrap(),
			"beta"
		);
		assert_eq!(sealed[1], before.0[1], "a current value is not rewritten");
		assert_eq!(sealed[2], before.0[2], "a value nobody opens is left");
		assert_eq!(sealed[3], before.0[3]);
		assert_eq!(other[2].as_deref(), Some(image), "other data is untouched");
		assert_eq!(sealed[4], None);

		let again = rotate(&db, &moved_box, false).await.unwrap();
		assert_eq!(counts(&again, "sealed"), (0, 2, 2, 0));
		assert_eq!(counts(&again, "other"), (0, 1, 0, 0));
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn rotate_covers_every_column_that_holds_sealed_values(db: PgPool) {
		let found = bytea_columns(&db).await.unwrap();
		for (table, column) in [
			("env_vars", "value"),
			("external_vars", "value"),
			("ssh_keys", "private_key"),
			("git_providers", "credentials"),
			("backup_targets", "secret_access_key"),
			("databases", "credentials"),
			("database_poolers", "password"),
			("notification_channels", "secret"),
			("stacks", "env"),
			("auth_providers", "client_secret"),
			("image_scans", "sbom"),
		] {
			assert!(
				found.contains(&(table.to_owned(), column.to_owned())),
				"{table}.{column} is not scanned: {found:?}"
			);
		}
	}
}
