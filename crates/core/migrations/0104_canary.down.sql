ALTER TABLE deployments DROP COLUMN IF EXISTS deployed_config;
ALTER TABLE applications DROP COLUMN IF EXISTS canary;
