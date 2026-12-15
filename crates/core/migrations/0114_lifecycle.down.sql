ALTER TABLE applications DROP COLUMN deleting_since;
ALTER TABLE servers DROP COLUMN scan_retention_days;
ALTER TABLE servers
	DROP COLUMN ingress_proxy_failures,
	DROP COLUMN ingress_proxy_failed_at,
	DROP COLUMN ingress_proxy_error;
ALTER TABLE jobs DROP COLUMN claimed_by;
