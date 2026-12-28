use super::{Deserialize, Serialize};

/// Database engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
	/// `PostgreSQL`.
	Postgres,
	/// `MySQL`.
	Mysql,
	/// `MongoDB`.
	Mongodb,
	/// Redis.
	Redis,
}

impl Engine {
	/// Shell command that writes a logical dump to stdout. `None` for Redis.
	#[must_use]
	pub fn dump_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => {
				Some(r#"pg_dump --clean --if-exists --no-owner -U "$POSTGRES_USER" "$POSTGRES_DB""#)
			}
			Self::Mysql => Some(
				r#"mysqldump -uroot -p"$MYSQL_ROOT_PASSWORD" --single-transaction --set-gtid-purged=OFF --routines --triggers --databases "$MYSQL_DATABASE""#,
			),
			Self::Mongodb => Some(
				r#"mongodump --archive -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin"#,
			),
			Self::Redis => None,
		}
	}

	/// Shell command that restores a dump read from stdin. `None` for Redis.
	#[must_use]
	pub fn restore_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => {
				Some(r#"psql -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB""#)
			}
			Self::Mysql => Some(r#"mysql -uroot -p"$MYSQL_ROOT_PASSWORD""#),
			Self::Mongodb => Some(
				r#"mongorestore --archive --drop -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin"#,
			),
			Self::Redis => None,
		}
	}

	/// Shell command that prints `connections|size|operations|memory` on one line, an empty
	/// field where the engine has no cheap answer. It runs inside the database container, so
	/// it reads the credentials from the container's own environment and sends none over
	/// the wire; every query only reads.
	///
	/// Sources: `PostgreSQL` `pg_stat_database`
	/// (<https://www.postgresql.org/docs/current/monitoring-stats.html>), `MySQL` status
	/// variables (<https://dev.mysql.com/doc/refman/9.0/en/server-status-variables.html>),
	/// `MongoDB` `serverStatus` and `dbStats`
	/// (<https://www.mongodb.com/docs/manual/reference/command/serverStatus/>), Redis `INFO`
	/// (<https://redis.io/docs/latest/commands/info/>).
	#[must_use]
	pub fn stats_cmd(self) -> &'static str {
		match self {
			Self::Postgres => {
				r#"PGOPTIONS='-c default_transaction_read_only=on -c search_path=pg_catalog,pg_temp' psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atq -c "SELECT numbackends || '|' || pg_database_size(datname) || '|' || (xact_commit + xact_rollback) || '|' FROM pg_stat_database WHERE datname = current_database()""#
			}
			Self::Mysql => {
				r#"MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot -N -B -e "SET SESSION TRANSACTION READ ONLY; SELECT CONCAT_WS('|', (SELECT VARIABLE_VALUE FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Threads_connected'), (SELECT COALESCE(SUM(data_length + index_length), 0) FROM information_schema.tables WHERE table_schema = '$MYSQL_DATABASE'), (SELECT VARIABLE_VALUE FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Questions'), '')""#
			}
			Self::Mongodb => {
				r#"mongosh --quiet -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --eval 'const s = db.serverStatus(); const d = db.getSiblingDB(process.env.MONGO_INITDB_DATABASE || "admin").stats(); const ops = Object.values(s.opcounters).reduce((a, b) => a + Number(b), 0); print([s.connections.current, d.dataSize, ops, Number(s.mem.resident) * 1048576].join("|"))'"#
			}
			Self::Redis => {
				r#"REDISCLI_AUTH="$REDIS_PASSWORD" redis-cli INFO | tr -d '\r' | awk -F: '/^connected_clients:/{c=$2} /^used_memory:/{m=$2} /^total_commands_processed:/{o=$2} END{print c "||" o "|" m}'"#
			}
		}
	}

	/// Shell command that writes the dump a project bundle carries, to be restored into a
	/// database with another password: no users, roles or grants. `None` for Redis.
	///
	/// `mongodump` cannot leave one database's collections out of an archive, so the `MongoDB`
	/// dump is a tar of its directory output with `admin.system.*` (users, roles) removed.
	#[must_use]
	pub fn bundle_dump_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => Some(
				r#"pg_dump --clean --if-exists --no-owner --no-privileges -U "$POSTGRES_USER" "$POSTGRES_DB""#,
			),
			Self::Mongodb => Some(
				r#"d=$(mktemp -d) && trap 'rm -rf "$d"' EXIT && mongodump -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --out="$d" >&2 && rm -f "$d"/admin/system.* && tar -cf - -C "$d" ."#,
			),
			Self::Mysql | Self::Redis => self.dump_cmd(),
		}
	}

	/// Shell command that restores what [`Engine::bundle_dump_cmd`] wrote, read from stdin.
	#[must_use]
	pub fn bundle_restore_cmd(self) -> Option<&'static str> {
		match self {
			// A subshell, so that a redirect of stdin after it reaches `tar`.
			Self::Mongodb => Some(
				r#"(d=$(mktemp -d) && trap 'rm -rf "$d"' EXIT && tar -xf - -C "$d" && cat >/dev/null && mongorestore --drop -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin "$d")"#,
			),
			Self::Postgres | Self::Mysql | Self::Redis => self.restore_cmd(),
		}
	}

	/// Object-key extension of a dump.
	#[must_use]
	pub fn dump_ext(self) -> Option<&'static str> {
		match self {
			Self::Postgres | Self::Mysql => Some("sql.gz"),
			Self::Mongodb => Some("archive.gz"),
			Self::Redis => None,
		}
	}

	/// Shell command that prints the number of user tables (collections for `MongoDB`) as
	/// the last line of its output. It only reads, and it runs inside the database
	/// container with the credentials of the container's own environment. `None` for Redis,
	/// which has no backups to compare against.
	///
	/// Sources: `pg_class` (<https://www.postgresql.org/docs/current/catalog-pg-class.html>),
	/// `MySQL` `information_schema.TABLES`
	/// (<https://dev.mysql.com/doc/refman/9.0/en/information-schema-tables-table.html>),
	/// `MongoDB` `listDatabases` and `listCollections`
	/// (<https://www.mongodb.com/docs/manual/reference/command/listDatabases/>).
	#[must_use]
	pub fn count_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => Some(
				r#"PGOPTIONS='-c default_transaction_read_only=on -c search_path=pg_catalog,pg_temp' psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atq -c "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%'""#,
			),
			Self::Mysql => Some(
				r#"mysql -uroot -p"$MYSQL_ROOT_PASSWORD" -N -B -e "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'" "$MYSQL_DATABASE""#,
			),
			Self::Mongodb => Some(
				r#"mongosh --quiet -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --eval 'let n = 0; db.adminCommand({ listDatabases: 1, nameOnly: true }).databases.forEach((d) => { if (!["admin", "local", "config"].includes(d.name)) { n += db.getSiblingDB(d.name).getCollectionNames().filter((c) => !c.startsWith("system.")).length } }); print(n)'"#,
			),
			Self::Redis => None,
		}
	}

	/// Shell command that exits 0 once the engine accepts connections from its final server
	/// process. The official images run a temporary server while they initialise; it listens
	/// on a socket only (Postgres, `MySQL`) or on `127.0.0.1` without `--bind_ip_all`
	/// (`MongoDB`, which reports the flag as `bindIp: "*"`), so asking over TCP, or asking how it was
	/// started, tells the two apart.
	/// `None` for Redis.
	#[must_use]
	pub fn ready_cmd(self) -> Option<&'static str> {
		match self {
			Self::Postgres => {
				Some(r#"pg_isready -q -h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB""#)
			}
			Self::Mysql => {
				Some(r#"mysqladmin ping --silent -h 127.0.0.1 -uroot -p"$MYSQL_ROOT_PASSWORD""#)
			}
			Self::Mongodb => Some(
				r#"mongosh --quiet --host 127.0.0.1 -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin --eval 'const o = db.adminCommand({ getCmdLineOpts: 1 }); quit(o.parsed && o.parsed.net && o.parsed.net.bindIp === "*" ? 0 : 1)'"#,
			),
			Self::Redis => None,
		}
	}
}

/// Reads the output of [`Engine::count_cmd`]: the last non-empty line, a whole number.
///
/// # Errors
/// A message that quotes (a bounded part of) what was printed instead.
pub fn parse_table_count(output: &str) -> Result<u64, String> {
	let line = output
		.lines()
		.map(str::trim)
		.rfind(|l| !l.is_empty())
		.ok_or_else(|| "the table count printed nothing".to_owned())?;
	line.parse::<u64>().map_err(|_| {
		let shown: String = line.chars().take(120).collect();
		format!("the table count printed {shown:?}, not a number")
	})
}

/// `POST /v1/backups/dump` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DumpRequest {
	/// Write [`Engine::bundle_dump_cmd`]'s dump, for a project bundle.
	#[serde(default)]
	pub bundle: bool,
	/// Names the dump file `<data_dir>/backups/{backup_id}.gz`.
	pub backup_id: i64,
	/// Container to exec in.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
	/// Postgres only: dump `access.database` as `access.user` instead of reading
	/// `POSTGRES_USER` and `POSTGRES_DB` from the container's environment.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub access: Option<DumpAccess>,
	/// Public age recipient the agent encrypts the gzip to, so the agent never holds a key that
	/// opens it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub age_recipient: Option<String>,
}

/// Who a Postgres dump runs as, and which database it reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DumpAccess {
	/// Postgres role to connect as.
	pub user: String,
	/// Database to dump.
	pub database: String,
}

/// `POST /v1/backups/upload` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadRequest {
	/// Dump file path returned in [`Event::DumpWritten`].
	pub path: String,
	/// Presigned PUT url.
	pub url: String,
}

/// `POST /v1/backups/restore` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRequest {
	/// Container to exec in.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
	/// Presigned GET url of the gzip dump.
	pub url: String,
}

/// `POST /v1/backups/count` body. Streams [`Event::TablesCounted`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountRequest {
	/// Container to exec in; the command only reads.
	pub container: String,
	/// Engine of the database.
	pub engine: Engine,
}

/// `POST /v1/backups/drill` body: restore a dump into a throwaway container of the
/// database's engine and count what came back. The container is private to the drill: no
/// network, no published port, no named volume, resource limits, and it is removed whatever
/// happens. Streams [`Event::Log`], then [`Event::TablesCounted`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrillRequest {
	/// Names the container `podkit-drill-{drill_id}`.
	pub drill_id: i64,
	/// Engine of the database.
	pub engine: Engine,
	/// The same image (engine and version) the database runs.
	pub image: String,
	/// The engine's environment, as the database gets it, so the dump's owners and users
	/// exist in the copy.
	pub env: Vec<(String, String)>,
	/// Overrides the image command, as for the database.
	pub command: Option<Vec<String>>,
	/// Memory limit in bytes.
	pub memory_bytes: i64,
	/// CPU limit in cores.
	pub cpu_cores: f64,
	/// Seconds to wait for the engine to accept connections.
	pub ready_timeout_s: u32,
	/// Presigned GET url of the gzip dump. Empty for a point-in-time drill, which restores
	/// [`DrillRequest::pitr`] instead.
	pub url: String,
	/// Restore a base backup and WAL to a time into the copy's own volumes.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pitr: Option<PitrPlan>,
}

/// One WAL object a point-in-time restore replays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalObject {
	/// The segment's file name, as Postgres archived it.
	pub name: String,
	/// Presigned GET url of the gzip object.
	pub url: String,
}

/// What a point-in-time restore needs: the base backup, the WAL after it and the time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrPlan {
	/// Presigned GET url of the gzip tar `pg_basebackup` wrote.
	pub base_url: String,
	/// The WAL segments, in order.
	pub wal: Vec<WalObject>,
	/// Where recovery stops, as `YYYY-MM-DD HH:MM:SS.ffffff+00`. `None` replays the whole
	/// archive and promotes at its end.
	#[serde(default)]
	pub target_time: Option<String>,
	/// Where the image keeps the data directory's mount, as for the database.
	pub data_path: String,
}

/// `POST /v1/pitr/restore` body: builds the data volume of a database from a base backup and
/// WAL, and leaves it set to recover to `plan.target_time` when its container starts. The WAL
/// goes into `wal_volume`, which the container mounts at `/wal-restore` while it recovers.
/// Streams [`Event::Log`], then [`Event::Done`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrRestoreRequest {
	/// The database's image, which has the `tar` and the `postgres` user the data needs.
	pub image: String,
	/// Podman volume that becomes the data directory.
	pub data_volume: String,
	/// Podman volume that receives the WAL.
	pub wal_volume: String,
	/// The base backup, the WAL and the time.
	pub plan: PitrPlan,
}

/// `POST /v1/pitr/relax` body: after a server stopped because the WAL it was given ends before
/// the target time, either add the WAL that follows it (`wal` is not empty) so that the next
/// start can read on, or drop the target from its data directory so that the next start
/// replays what there is and promotes. Refused unless the server's log says that is why it
/// stopped. Streams [`Event::Log`], then [`Event::Done`] or [`Event::Failed`].
///
/// An agent from before `wal` existed ignores it and drops the target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrRelaxRequest {
	/// The database's service name, such as `db-12`.
	pub service: String,
	/// The database's image.
	pub image: String,
	/// Podman volume of the data directory.
	pub data_volume: String,
	/// Where the image mounts it.
	pub data_path: String,
	/// Podman volume that holds the WAL of the restore; needed with `wal`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wal_volume: Option<String>,
	/// WAL to add to `wal_volume`, in order. The target is kept.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub wal: Vec<WalObject>,
}

/// `POST /v1/pitr/{container}/base` body. Streams [`Event::Log`], then
/// [`Event::BaseBackedUp`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrBaseRequest {
	/// Presigned PUT url of the gzip tar.
	pub url: String,
}

/// `POST /v1/pitr/{container}/finish` body: wait until the server has replayed its WAL and
/// promoted, then drop the settings of the recovery. Streams [`Event::Log`], then
/// [`Event::Done`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitrFinishRequest {
	/// Seconds to wait.
	pub timeout_s: u32,
}

/// A WAL file in a database's spool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalSegment {
	/// File name, as Postgres archived it.
	pub name: String,
	/// Unix seconds the file was written, which is when Postgres finished the segment.
	pub modified: i64,
}

/// `GET /v1/pitr/{container}/wal`: the complete files waiting in the spool, by name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalList {
	/// Segments in name order.
	pub segments: Vec<WalSegment>,
}

/// One segment to ship.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalShip {
	/// File name in the spool.
	pub name: String,
	/// Presigned PUT url of the gzip object.
	pub url: String,
}

/// `POST /v1/pitr/{container}/wal/ship` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalShipRequest {
	/// The segments to compress, upload and remove from the spool.
	pub segments: Vec<WalShip>,
}

/// How shipping one segment went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalShipResult {
	/// File name in the spool.
	pub name: String,
	/// Why it was not shipped; `None` when it is stored and gone from the spool.
	pub error: Option<String>,
}

/// The answer to [`WalShipRequest`], one result per segment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalShipped {
	/// In request order.
	pub results: Vec<WalShipResult>,
}

/// `POST /v1/volume-backups/dump` body. Streams [`Event::Log`], then
/// [`Event::VolumeDumped`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeDumpRequest {
	/// Names the archive file `<data_dir>/backups/{backup_id}.tar.gz`.
	pub backup_id: i64,
	/// Podman volume to archive; mounted read-only into a helper container.
	pub volume: String,
}

/// `POST /v1/volume-backups/upload` body: the file is sent as the parts of an
/// S3 multipart upload the control plane created, then deleted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadPartsRequest {
	/// Archive path returned in [`Event::VolumeDumped`].
	pub path: String,
	/// Bytes of every part but the last, which takes the rest.
	pub part_size: u64,
	/// Presigned `UploadPart` urls, in part order.
	pub urls: Vec<String>,
}

/// `POST /v1/volume-backups/restore` body. Streams [`Event::Log`], then
/// [`Event::Done`] or [`Event::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeRestoreRequest {
	/// Podman volume to fill; created when missing.
	pub volume: String,
	/// Presigned GET url of the gzip archive.
	pub url: String,
	/// Hex SHA-256 the downloaded archive must have; checked before anything is
	/// deleted from the volume.
	pub sha256: String,
	/// Empty the volume before extracting.
	pub wipe: bool,
}
