-- A service outside podkit that applications use: named variables, no container.
CREATE TABLE external_resources (
	id BIGINT PRIMARY KEY,
	environment_id BIGINT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
	name VARCHAR(60) NOT NULL,
	preset VARCHAR(16) NOT NULL
		CHECK (preset IN ('postgres', 'mysql', 'redis', 'mongodb', 's3', 'custom')),
	-- A word about where it is, such as its host name. Never a credential.
	detail VARCHAR(255) NOT NULL DEFAULT '',
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	CONSTRAINT external_resources_environment_id_name_key UNIQUE (environment_id, name)
);

-- `value` is age-encrypted: the literal, or the `${{secret.…}}` reference.
CREATE TABLE external_vars (
	resource_id BIGINT NOT NULL REFERENCES external_resources(id) ON DELETE CASCADE,
	key VARCHAR(255) NOT NULL,
	source VARCHAR(8) NOT NULL CHECK (source IN ('literal', 'secret')),
	value BYTEA NOT NULL,
	PRIMARY KEY (resource_id, key)
);

CREATE TRIGGER external_resources_forget_canvas_position AFTER DELETE ON external_resources
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('external');

ALTER TABLE sidebar_resources
	ADD COLUMN external_id BIGINT REFERENCES external_resources (id) ON DELETE CASCADE,
	DROP CONSTRAINT sidebar_resources_one_resource,
	ADD CONSTRAINT sidebar_resources_one_resource CHECK (
		num_nonnulls(application_id, database_id, model_id, stack_id, volume_id, external_id) = 1
	);
DROP INDEX sidebar_resources_key;
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0)),
	(COALESCE(external_id, 0))
);
CREATE INDEX idx_sidebar_resources_external ON sidebar_resources (external_id)
	WHERE external_id IS NOT NULL;

INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'external_resource'
	FROM (VALUES (1, 'create'), (2, 'read'), (3, 'update'), (4, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
-- As databases: Owner, Admin and Developer manage them; Member and Viewer see them.
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (1), (3), (4)) AS r (id)
	WHERE p.resource = 'external_resource' ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (2), (5)) AS r (id)
	WHERE p.resource = 'external_resource' AND p.action = 'read' ON CONFLICT DO NOTHING;
