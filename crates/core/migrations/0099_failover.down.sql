DROP TABLE failover_attempts;
ALTER TABLE application_moves DROP COLUMN stale_removed_at, DROP COLUMN failover_reason;
ALTER TABLE servers DROP COLUMN lease_listed_at, DROP COLUMN lease_renewed_at;
ALTER TABLE applications DROP COLUMN failover_since, DROP COLUMN failover;
