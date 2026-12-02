-- Backup of podkit's own Postgres. One settings row at most (`id` is always true); a row means
-- "configured". A deleted server or target nulls its column instead of deleting the row, so the
-- scheduler skips it and the page can say what is missing.
CREATE TABLE control_plane_backup_settings (
	id          BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
	server_id   BIGINT REFERENCES servers(id) ON DELETE SET NULL,
	-- The Postgres container the server's agent execs `pg_dump` in.
	container   TEXT NOT NULL,
	pg_user     TEXT NOT NULL,
	pg_database TEXT NOT NULL,
	target_id   BIGINT REFERENCES backup_targets(id) ON DELETE SET NULL,
	-- Five-field UTC cron, like `databases.backup_schedule`.
	schedule    VARCHAR(100) NOT NULL,
	keep        INTEGER NOT NULL DEFAULT 7 CHECK (keep >= 1),
	next_run_at TIMESTAMPTZ,
	updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE control_plane_backups (
	id             BIGINT PRIMARY KEY,
	-- Null once the target was deleted: the object is then unreachable.
	target_id      BIGINT REFERENCES backup_targets(id) ON DELETE SET NULL,
	status         VARCHAR(20) NOT NULL DEFAULT 'queued',
	object_key     TEXT,
	size_bytes     BIGINT,
	sha256         TEXT,
	error          TEXT,
	podkit_version TEXT NOT NULL,
	-- Null for scheduled backups.
	triggered_by   BIGINT REFERENCES users(id) ON DELETE SET NULL,
	created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	finished_at    TIMESTAMPTZ
);

CREATE INDEX idx_control_plane_backups_created ON control_plane_backups (id DESC);
