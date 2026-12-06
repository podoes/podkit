ALTER TABLE restore_drills DROP COLUMN IF EXISTS pitr_target;
DROP TABLE IF EXISTS pitr_restores;
DROP TABLE IF EXISTS pitr_wal_segments;
DROP TABLE IF EXISTS pitr_base_backups;
ALTER TABLE databases
	DROP COLUMN IF EXISTS pitr_enabled_at,
	DROP COLUMN IF EXISTS pitr_archived_until,
	DROP COLUMN IF EXISTS pitr_base_schedule,
	DROP COLUMN IF EXISTS pitr_enabled;
