DELETE FROM role_permissions WHERE permission_id IN
	(SELECT id FROM permissions WHERE resource = 'database_upgrade');
DELETE FROM permissions WHERE resource = 'database_upgrade';
DROP TABLE database_upgrades;
DELETE FROM pitr_wal_segments WHERE generation <> 0;
ALTER TABLE pitr_wal_segments
	DROP CONSTRAINT pitr_wal_segments_pkey,
	DROP COLUMN generation,
	ADD PRIMARY KEY (database_id, name);
ALTER TABLE pitr_base_backups DROP COLUMN generation;
ALTER TABLE databases DROP COLUMN generation;
