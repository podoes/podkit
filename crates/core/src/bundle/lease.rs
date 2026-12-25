//! Who is importing into which team, as a row that expires. No connection is held for as long
//! as an upload or a restore takes, and a process that dies stops renewing its row.

use std::time::Duration;

use sqlx::PgPool;
use tokio::task::JoinHandle;

use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;

/// How long a row lasts unless it is renewed.
const TTL_SECS: f64 = 60.0;
const RENEW_EVERY: Duration = Duration::from_secs(15);
/// Imports, plans included, that this podkit reads at once over all teams.
pub(super) const MAX_AT_ONCE: i64 = 2;

pub(super) struct Lease {
	db: PgPool,
	team: TeamId,
	holder: String,
	renewal: JoinHandle<()>,
	released: bool,
}

async fn renew(db: &PgPool, team: TeamId, holder: &str) -> Result<bool, sqlx::Error> {
	Ok(sqlx::query(
		"UPDATE bundle_import_leases SET expires_at = NOW() + make_interval(secs => $3)
		WHERE team_id = $1 AND holder = $2",
	)
	.bind(team)
	.bind(holder)
	.bind(TTL_SECS)
	.execute(db)
	.await?
	.rows_affected()
		== 1)
}

async fn delete(db: PgPool, team: TeamId, holder: String) {
	if let Err(e) =
		sqlx::query("DELETE FROM bundle_import_leases WHERE team_id = $1 AND holder = $2")
			.bind(team)
			.bind(holder)
			.execute(&db)
			.await
	{
		// It expires by itself.
		tracing::warn!("cannot release a bundle import lease: {e}");
	}
}

impl Lease {
	/// # Errors
	/// `Conflict` while another import runs in the team, or too many run at all.
	pub(super) async fn acquire(db: &PgPool, team: TeamId) -> AppResult<Self> {
		let holder = crate::ids::BackupId::generate().0.to_string();
		let mut tx = db.begin().await?;
		// Counting and taking are one step for every process over this database.
		sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('bundle_import', 0))")
			.execute(&mut *tx)
			.await?;
		sqlx::query("DELETE FROM bundle_import_leases WHERE expires_at <= NOW()")
			.execute(&mut *tx)
			.await?;
		let (in_team, all): (i64, i64) = sqlx::query_as(
			"SELECT COUNT(*) FILTER (WHERE team_id = $1), COUNT(*) FROM bundle_import_leases",
		)
		.bind(team)
		.fetch_one(&mut *tx)
		.await?;
		if in_team > 0 {
			return Err(ServerError::Conflict(
				"another bundle is being imported into this team".to_owned(),
			));
		}
		if all >= MAX_AT_ONCE {
			return Err(ServerError::Conflict(format!(
				"{MAX_AT_ONCE} bundles are being imported already: try again when one is done"
			)));
		}
		sqlx::query(
			"INSERT INTO bundle_import_leases (team_id, holder, expires_at)
			VALUES ($1, $2, NOW() + make_interval(secs => $3))",
		)
		.bind(team)
		.bind(&holder)
		.bind(TTL_SECS)
		.execute(&mut *tx)
		.await?;
		tx.commit().await?;
		let renewal = {
			let (db, holder) = (db.clone(), holder.clone());
			tokio::spawn(async move {
				loop {
					tokio::time::sleep(RENEW_EVERY).await;
					if let Err(e) = renew(&db, team, &holder).await {
						tracing::warn!("cannot renew a bundle import lease: {e}");
					}
				}
			})
		};
		Ok(Self {
			db: db.clone(),
			team,
			holder,
			renewal,
			released: false,
		})
	}

	/// Renews the lease now, before a step that another import must not run next to.
	///
	/// # Errors
	/// `Conflict` when it expired and another import of the team took its place.
	pub(super) async fn check(&self) -> AppResult<()> {
		if renew(&self.db, self.team, &self.holder).await? {
			Ok(())
		} else {
			Err(ServerError::Conflict(
				"this import lost its turn to another one of the team".to_owned(),
			))
		}
	}

	pub(super) async fn release(mut self) {
		self.released = true;
		self.renewal.abort();
		delete(self.db.clone(), self.team, self.holder.clone()).await;
	}
}

/// For a caller that goes away before [`Lease::release`].
impl Drop for Lease {
	fn drop(&mut self) {
		self.renewal.abort();
		if !self.released
			&& let Ok(runtime) = tokio::runtime::Handle::try_current()
		{
			runtime.spawn(delete(
				self.db.clone(),
				self.team,
				std::mem::take(&mut self.holder),
			));
		}
	}
}
