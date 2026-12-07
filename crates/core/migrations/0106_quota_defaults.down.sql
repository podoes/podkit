ALTER TABLE cron_runs DROP COLUMN cpu_millis, DROP COLUMN memory_mb;
ALTER TABLE stack_services DROP COLUMN cpu_millis, DROP COLUMN memory_mb;
ALTER TABLE team_quotas DROP COLUMN source;
DELETE FROM instance_settings WHERE key LIKE 'quota_default.%' OR key LIKE 'container_default.%';
