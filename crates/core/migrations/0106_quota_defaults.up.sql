-- Where a team's limit came from: `default` (copied from the instance's defaults when the team
-- was created), `admin` (set by the instance administrator) or `billing` (set by a plan). Rows
-- that exist already were set by someone, so they read as `admin`. The defaults themselves are
-- instance settings (`quota_default.*`, `container_default.*`) and need no table.
ALTER TABLE team_quotas
	ADD COLUMN source VARCHAR(8) NOT NULL DEFAULT 'admin'
	CHECK (source IN ('default', 'admin', 'billing'));
