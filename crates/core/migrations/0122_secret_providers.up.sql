-- External secret managers a team's variables may read from (`${{secret.<name>.<ref>}}`).
-- `config` is age-encrypted: the address, the login and the credential.
CREATE TABLE secret_providers (
	id BIGINT PRIMARY KEY,
	team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	name TEXT NOT NULL CHECK (name ~ '^[A-Za-z0-9_-]{1,60}$'),
	kind TEXT NOT NULL CHECK (kind IN ('vault', 'openbao', 'infisical')),
	config BYTEA NOT NULL,
	checked_at TIMESTAMPTZ,
	check_failure TEXT,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	UNIQUE (team_id, name)
);

-- Where a provider may be used; with no row it is usable nowhere. A NULL environment is
-- every environment of the project.
CREATE TABLE secret_provider_assignments (
	provider_id BIGINT NOT NULL REFERENCES secret_providers(id) ON DELETE CASCADE,
	project_id BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
	environment_id BIGINT REFERENCES environments(id) ON DELETE CASCADE,
	UNIQUE NULLS NOT DISTINCT (provider_id, project_id, environment_id)
);

-- What a deployment read: a keyed tag of each value, never the value.
CREATE TABLE deployment_secret_refs (
	deployment_id BIGINT NOT NULL REFERENCES deployments(id) ON DELETE CASCADE,
	provider_id BIGINT NOT NULL REFERENCES secret_providers(id) ON DELETE CASCADE,
	ref TEXT NOT NULL,
	mac TEXT NOT NULL,
	version BIGINT,
	PRIMARY KEY (deployment_id, provider_id, ref)
);

-- The last drift check of an application, and whether a change redeploys it.
CREATE TABLE application_secret_checks (
	application_id BIGINT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
	redeploy BOOLEAN NOT NULL DEFAULT FALSE,
	checked_at TIMESTAMPTZ,
	deployment_id BIGINT,
	changed TEXT[] NOT NULL DEFAULT '{}',
	failed TEXT[] NOT NULL DEFAULT '{}',
	-- A tag of the new values when something changed, and the one a redeploy was already queued
	-- for, so a failing deploy is not repeated.
	signature TEXT,
	redeployed_for TEXT
);

INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'secret_provider'
	FROM (VALUES (1, 'create'), (2, 'read'), (3, 'update'), (4, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
-- Owner and Admin manage providers; Developer, Member and Viewer see their names.
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (1), (3)) AS r (id)
	WHERE p.resource = 'secret_provider' ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (2), (4), (5)) AS r (id)
	WHERE p.resource = 'secret_provider' AND p.action = 'read' ON CONFLICT DO NOTHING;
