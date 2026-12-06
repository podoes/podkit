ALTER TABLE team_quotas DROP COLUMN source;
DELETE FROM instance_settings WHERE key LIKE 'quota_default.%' OR key LIKE 'container_default.%';
