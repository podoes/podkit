ALTER TABLE usage_records DROP COLUMN sandbox_hours;
DROP TABLE sandbox_runs;
ALTER TABLE api_tokens DROP COLUMN sandbox_ceiling;
-- Without a proxy these had no network.
UPDATE sandboxes SET network = 'none' WHERE network = 'allowlist';
ALTER TABLE sandboxes
	DROP COLUMN ran_at,
	DROP COLUMN token_id,
	DROP COLUMN injections,
	DROP COLUMN allow,
	DROP CONSTRAINT sandboxes_network_check,
	ALTER COLUMN network TYPE VARCHAR(8),
	ADD CONSTRAINT sandboxes_network_check CHECK (network IN ('none', 'open'));
