ALTER TABLE servers
	DROP COLUMN IF EXISTS podgate_events_seq,
	DROP COLUMN IF EXISTS podgate_events_boot_id;
ALTER TABLE applications
	DROP COLUMN IF EXISTS sleeping,
	DROP COLUMN IF EXISTS wake_timeout_s,
	DROP COLUMN IF EXISTS sleep_after_s;
