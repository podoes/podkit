-- Only the instance administrator's teams get the `local` server (this host's Podman) (#293).
-- The administrator is the oldest account, as `quotas::service::is_instance_admin` has it.
--
-- An unused `local` row of any other team is removed. A row anything refers to stays: a
-- delete must never cascade into a team's work or settings, and the RESTRICT foreign keys
-- of applications, databases, models and stacks would refuse it anyway. An operator finds
-- the rows that stayed with
--   SELECT s.id, s.team_id FROM servers s WHERE s.is_local AND NOT EXISTS (
--     SELECT 1 FROM team_members m WHERE m.team_id = s.team_id
--       AND m.user_id = (SELECT id FROM users ORDER BY created_at, id LIMIT 1));
DELETE FROM servers s
WHERE s.is_local
	AND (SELECT id FROM users ORDER BY created_at, id LIMIT 1) IS NOT NULL
	AND NOT EXISTS (
		SELECT 1 FROM team_members m
		WHERE m.team_id = s.team_id
			AND m.user_id = (SELECT id FROM users ORDER BY created_at, id LIMIT 1)
	)
	AND NOT EXISTS (SELECT 1 FROM applications WHERE server_id = s.id OR edge_server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM databases WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM models WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM model_files WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM stacks WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM networks WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM cron_tasks WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM environment_servers WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM server_grants WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM server_drains WHERE server_id = s.id OR target_server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM application_moves WHERE from_server_id = s.id OR to_server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM failover_attempts WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM server_tunnels WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM server_firewalls WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM server_firewall_rules WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM server_build_settings WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM build_settings WHERE build_server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM app_build_settings WHERE build_server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM metric_alerts WHERE server_id = s.id)
	AND NOT EXISTS (SELECT 1 FROM control_plane_backup_settings WHERE server_id = s.id);
