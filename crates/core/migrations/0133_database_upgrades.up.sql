-- Postgres major version upgrades.
--
-- `databases.generation` names the copy of the data that serves: 0 is the one the database was
-- created with, an upgrade writes a new one numbered by its own row, whose generated id a restored control plane
-- never hands out again. The data volume, the WAL
-- spool volume and the path of the point-in-time archive all follow it, so no two clusters ever
-- write the same place.
ALTER TABLE databases ADD COLUMN generation BIGINT NOT NULL DEFAULT 0;

ALTER TABLE pitr_base_backups ADD COLUMN generation BIGINT NOT NULL DEFAULT 0;
ALTER TABLE pitr_wal_segments
	ADD COLUMN generation BIGINT NOT NULL DEFAULT 0,
	DROP CONSTRAINT pitr_wal_segments_pkey,
	ADD PRIMARY KEY (database_id, generation, name);

-- One upgrade, from the request to the end of the retention of the copy that does not serve.
-- `phase` is written before the step it names, so a restart knows what may have happened.
-- `kept_until` is set while a second copy is on the server: the old one of a `done` upgrade,
-- the new one of a `failed` or `rolled_back` one. `bytes` is its size, counted as disk.
CREATE TABLE database_upgrades (
	id BIGINT PRIMARY KEY,
	database_id BIGINT NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
	from_version VARCHAR(20) NOT NULL,
	to_version VARCHAR(20) NOT NULL,
	from_generation BIGINT NOT NULL,
	phase VARCHAR(16) NOT NULL DEFAULT 'queued' CHECK (phase IN
		('queued', 'preparing', 'copying', 'swapped', 'reverting', 'rolling_back', 'done',
		'failed', 'rolled_back')),
	error TEXT,
	requested_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
	-- The archive of the old cluster, for a roll back.
	pitr_archived_until TIMESTAMPTZ,
	bytes BIGINT NOT NULL DEFAULT 0,
	kept_until TIMESTAMPTZ,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	finished_at TIMESTAMPTZ
);
CREATE INDEX idx_database_upgrades_database_id_id ON database_upgrades (database_id, id DESC);
CREATE UNIQUE INDEX database_upgrades_one_at_a_time ON database_upgrades (database_id)
	WHERE phase IN ('queued', 'preparing', 'copying', 'swapped', 'reverting', 'rolling_back');

-- Its own permission: an upgrade rewrites a database and takes it offline.
INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'database_upgrade'
	FROM (VALUES (1, 'create'), (2, 'read'), (3, 'update'), (4, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
-- As databases: Owner, Admin and Developer upgrade; Member and Viewer see.
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (1), (3), (4)) AS r (id)
	WHERE p.resource = 'database_upgrade' ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (2), (5)) AS r (id)
	WHERE p.resource = 'database_upgrade' AND p.action = 'read' ON CONFLICT DO NOTHING;
