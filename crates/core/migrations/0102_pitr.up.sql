-- Postgres point-in-time recovery (#222): WAL archiving to the backup target, base backups
-- and restore to a timestamp into a new database (see `backups::pitr`).
--
-- `pitr_archived_until`: when the newest WAL segment shipped to the target was completed, so
-- a restore to any earlier time has its WAL. `pitr_base_schedule`: five-field UTC cron of the
-- base backups.
ALTER TABLE databases
	ADD COLUMN pitr_enabled BOOLEAN NOT NULL DEFAULT FALSE,
	ADD COLUMN pitr_base_schedule VARCHAR(100) NOT NULL DEFAULT '0 3 * * *',
	ADD COLUMN pitr_archived_until TIMESTAMPTZ,
	-- When it was last turned on. Base backups from before are not enough: the WAL between is
	-- missing, so a new one is taken at once.
	ADD COLUMN pitr_enabled_at TIMESTAMPTZ;

-- When each WAL segment shipped to the target was completed (the time the spool saw it), so a
-- restore reads the segments up to its time by sequence, not by when an outage let them upload.
CREATE TABLE pitr_wal_segments (
	database_id BIGINT NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
	name VARCHAR(64) NOT NULL,
	completed_at TIMESTAMPTZ NOT NULL,
	PRIMARY KEY (database_id, name)
);

-- One `pg_basebackup` of a database. `start_segment` is the first WAL segment a restore from
-- it needs; `source_tables` is what the database held when it started, for restore drills.
CREATE TABLE pitr_base_backups (
	id BIGSERIAL PRIMARY KEY,
	database_id BIGINT NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
	status VARCHAR(20) NOT NULL DEFAULT 'queued'
		CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
	key TEXT,
	size BIGINT,
	sha256 TEXT,
	start_segment TEXT,
	source_tables BIGINT,
	error TEXT,
	started_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	finished_at TIMESTAMPTZ
);
CREATE INDEX idx_pitr_base_backups_database_id_id ON pitr_base_backups (database_id, id DESC);

-- A database made by a restore to a time. `recovering` until the server has replayed the WAL
-- and promoted; `done` after, when the WAL volume is gone. The source may be deleted later.
CREATE TABLE pitr_restores (
	database_id BIGINT PRIMARY KEY REFERENCES databases(id) ON DELETE CASCADE,
	source_database_id BIGINT NOT NULL,
	target_time TIMESTAMPTZ NOT NULL,
	state VARCHAR(12) NOT NULL DEFAULT 'recovering' CHECK (state IN ('recovering', 'done'))
);

-- Set on a drill that restores a base backup and WAL to this time instead of a dump.
ALTER TABLE restore_drills ADD COLUMN pitr_target TIMESTAMPTZ;
