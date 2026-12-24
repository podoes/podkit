-- Who may see and change everything on a server's host, podkit's or not
-- (`Resource::HostContainer`). Owner and Admin only: it reaches what the team did not make with
-- podkit.
INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'host_container'
	FROM (VALUES (1, 'create'), (2, 'read'), (3, 'update'), (4, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (1), (3)) AS r (id)
	WHERE p.resource = 'host_container' ON CONFLICT DO NOTHING;
