-- Where a team's limit came from: `default` (copied from the instance's defaults when the team
-- was created), `admin` (set by the instance administrator) or `billing` (set by a plan). Rows
-- that exist already were set by someone, so they read as `admin`. The defaults themselves are
-- instance settings (`quota_default.*`, `container_default.*`) and need no table.
ALTER TABLE team_quotas
	ADD COLUMN source VARCHAR(8) NOT NULL DEFAULT 'admin'
	CHECK (source IN ('default', 'admin', 'billing'));

-- What a stack's services reserve, as the compose file last planned them: CPU in thousandths of
-- a core and memory in MB, per service (a service runs one container). They count toward the
-- team's CPU and memory limits like an application's do. NULL: the service names no limit.
ALTER TABLE stack_services
	ADD COLUMN cpu_millis BIGINT,
	ADD COLUMN memory_mb BIGINT;

-- What a one-shot container of a scheduled run reserved while it runs, for the same counting.
ALTER TABLE cron_runs
	ADD COLUMN cpu_millis BIGINT,
	ADD COLUMN memory_mb BIGINT;
