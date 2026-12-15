-- The process that claimed a running job, so that a process that starts does not fail the jobs
-- of another one that is still running over the same database.
ALTER TABLE jobs ADD COLUMN claimed_by BIGINT;

-- Why the last attempt to finish a reverse-proxy switch failed, when, and how many attempts in
-- a row have: the status sync stops after a few and the server's page shows the reason.
ALTER TABLE servers
	ADD COLUMN ingress_proxy_error TEXT,
	ADD COLUMN ingress_proxy_failed_at TIMESTAMPTZ,
	ADD COLUMN ingress_proxy_failures INTEGER NOT NULL DEFAULT 0;

-- Days a finished image scan is kept once no resource shows it any more.
ALTER TABLE servers
	ADD COLUMN scan_retention_days INTEGER NOT NULL DEFAULT 30
		CHECK (scan_retention_days BETWEEN 1 AND 3650);

-- Set while an application is being deleted: no deploy of it is accepted meanwhile. A delete
-- that died leaves it set, and it stops counting after ten minutes.
ALTER TABLE applications ADD COLUMN deleting_since TIMESTAMPTZ;
