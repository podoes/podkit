//! Postgres pool construction, migrations, and error helpers.

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// Connections the pool may hold at most.
pub(crate) const MAX_CONNECTIONS: u32 = 5;

pub async fn connect(url: &str) -> Result<PgPool, sqlx::Error> {
	// Every Postgres backend costs the database server a few MB, so the pool is
	// small and gives idle connections back after half a minute.
	PgPoolOptions::new()
		.max_connections(MAX_CONNECTIONS)
		.min_connections(0)
		.idle_timeout(std::time::Duration::from_secs(30))
		.connect(url)
		.await
}

/// The migrations under `migrations/`, embedded. Every `#[sqlx::test]` and `#[db_test]` must
/// name it (`migrator = "crate::db::MIGRATOR"`, or `podkit_core::db::MIGRATOR` outside this
/// crate). Without it the attribute expands every migration into the test, about 280 KB of
/// code per test: it made one rustc run on this crate take 12 GB. Clippy's
/// `large_stack_arrays` fails on such a test, so do not allow that lint.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

pub async fn migrate(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
	MIGRATOR.run(pool).await
}

/// True when `e` is a unique violation (`23505`) on `constraint`.
pub fn is_unique_violation(e: &sqlx::Error, constraint: &str) -> bool {
	e.as_database_error()
		.is_some_and(|d| d.code().as_deref() == Some("23505") && d.constraint() == Some(constraint))
}

/// True when `e` is a write for a row whose parent (a server, a project, a team, ...) was
/// deleted meanwhile: the violation [`crate::error::vanished_parent`] answers 404. A background
/// writer that finds its server gone has nothing to report, so it asks this before it warns.
pub fn is_vanished_parent(e: &sqlx::Error) -> bool {
	e.as_database_error().is_some_and(|d| {
		crate::error::vanished_parent(d.code().as_deref(), d.constraint()).is_some()
	})
}

/// True when `e` says a row is still referenced: a foreign key violation
/// (`23503`) or a `RESTRICT` one (`23001`).
pub fn is_reference_violation(e: &sqlx::Error) -> bool {
	e.as_database_error()
		.is_some_and(|d| matches!(d.code().as_deref(), Some("23503" | "23001")))
}
