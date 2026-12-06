-- Canary rollouts (#223): the policy podgate judges a new revision by, `{step_percent,
-- interval_secs, max_error_permille}`; NULL rolls out the way it always did.
ALTER TABLE applications
	ADD COLUMN canary JSONB CHECK (canary IS NULL OR jsonb_typeof(canary) = 'object');

-- What a deployment ran with, for the deploy diff: environment variable names with a keyed hash of
-- each value (never a value), and the settings that shape the deploy. Set when it reaches `running`.
ALTER TABLE deployments
	ADD COLUMN deployed_config JSONB;
