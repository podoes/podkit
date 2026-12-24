ALTER TABLE deployments DROP COLUMN predeploy;
ALTER TABLE applications DROP COLUMN predeploy_command, DROP COLUMN predeploy_timeout_secs;
