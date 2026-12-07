-- Built-in Admin, Developer and Viewer roles next to Owner (1) and Member (2), and one
-- case-insensitive name per team for the roles a team defines itself.
--
-- Permissions are looked up by action and resource: their ids depend on the order the
-- seeds ran in. docs/roles.md is generated from these rows by a test, which also asserts that
-- Viewer holds exactly what Member does. A later migration that gives Member a permission
-- must give it to Viewer too.
INSERT INTO roles (id, team_id, name, is_default) VALUES
	(3, NULL, 'Admin', FALSE),
	(4, NULL, 'Developer', FALSE),
	(5, NULL, 'Viewer', FALSE)
ON CONFLICT DO NOTHING;

-- Admin: everything Owner holds except what ends the team. `create team` is no team's to
-- hand out (only the instance administrator makes teams), so it is left out too.
INSERT INTO role_permissions (role_id, permission_id)
SELECT 3, id FROM permissions
WHERE NOT (resource = 'team' AND action IN ('create', 'delete'))
ON CONFLICT DO NOTHING;

-- Developer: reads what Member reads, and works with what a team deploys: projects,
-- applications, deployments, environment variables, domains, databases, volumes, models,
-- stacks, scheduled tasks and uptime checks in full; creates backups (a manual backup, a
-- restore, a target) but does not delete them; runs image scans and saves log searches; opens
-- terminals. Servers, SSH keys, registries, git providers and notification channels are
-- read only, and members, roles, team settings, audit and limits are out.
INSERT INTO role_permissions (role_id, permission_id)
SELECT 4, p.id FROM permissions p
WHERE p.id IN (SELECT permission_id FROM role_permissions WHERE role_id = 2)
	OR p.resource IN (
		'project', 'application', 'deployment', 'env_var', 'domain', 'database', 'volume',
		'model_file', 'model', 'stack', 'cron', 'uptime'
	)
	OR (p.resource = 'backup' AND p.action = 'create')
	OR (p.resource = 'scan' AND p.action IN ('create', 'update'))
	OR (p.resource = 'logs' AND p.action = 'update')
	OR (p.resource = 'terminal' AND p.action = 'create')
ON CONFLICT DO NOTHING;

-- Viewer: what Member holds, named for what it is for. Member stays the default for invites.
INSERT INTO role_permissions (role_id, permission_id)
SELECT 5, permission_id FROM role_permissions WHERE role_id = 2
ON CONFLICT DO NOTHING;

CREATE UNIQUE INDEX roles_team_lower_name ON roles (team_id, lower(name)) WHERE team_id IS NOT NULL;
