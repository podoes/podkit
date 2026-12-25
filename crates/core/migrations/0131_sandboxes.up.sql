-- Short-lived containers for code nobody trusts. A row outlives its container, as the record
-- of what ran, until someone deletes it.
CREATE TABLE sandboxes (
	id BIGINT PRIMARY KEY,
	team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	-- A server delete is refused while a sandbox lives on it; finished ones go with the server.
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
	created_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
	via_token BOOLEAN NOT NULL,
	name VARCHAR(60) NOT NULL,
	image VARCHAR(255) NOT NULL,
	runtime VARCHAR(16) NOT NULL,
	network VARCHAR(8) NOT NULL CHECK (network IN ('none', 'open')),
	memory_mb INTEGER NOT NULL CHECK (memory_mb > 0),
	cpu_millis INTEGER NOT NULL CHECK (cpu_millis > 0),
	pids_limit INTEGER NOT NULL CHECK (pids_limit > 0),
	idle_s INTEGER NOT NULL CHECK (idle_s > 0),
	lifetime_s INTEGER NOT NULL CHECK (lifetime_s > 0),
	workspace JSONB NOT NULL,
	-- The names of its variables; the values are only in the container.
	variables TEXT[] NOT NULL DEFAULT '{}',
	-- age-encrypted JSON array of the secret values it was given, to mask them in what it
	-- prints.
	secrets BYTEA,
	-- Whether code in it can read one of them: false when they are only put into requests.
	reads_secrets BOOLEAN NOT NULL DEFAULT FALSE,
	status VARCHAR(8) NOT NULL DEFAULT 'creating'
		CHECK (status IN ('creating', 'running', 'expired', 'killed', 'failed')),
	status_message TEXT,
	-- Whether the server holds no container of it any more.
	removed BOOLEAN NOT NULL DEFAULT FALSE,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	expires_at TIMESTAMPTZ NOT NULL,
	-- When a command, a file write or a file list last used it; in the future while a command
	-- runs.
	last_activity_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	ended_at TIMESTAMPTZ
);
CREATE INDEX idx_sandboxes_team ON sandboxes (team_id, created_at DESC);
CREATE INDEX idx_sandboxes_server ON sandboxes (server_id);
CREATE INDEX idx_sandboxes_open ON sandboxes (status) WHERE NOT removed;

-- The runtime classes a team is limited to; a team without a row may use any.
CREATE TABLE sandbox_team_runtimes (
	team_id BIGINT PRIMARY KEY REFERENCES teams(id) ON DELETE CASCADE,
	runtimes TEXT[] NOT NULL
);

INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'sandbox'
	FROM (VALUES (1, 'create'), (2, 'read'), (3, 'update'), (4, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
-- As applications: Owner, Admin and Developer run them; Member and Viewer see them.
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (1), (3), (4)) AS r (id)
	WHERE p.resource = 'sandbox' ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (2), (5)) AS r (id)
	WHERE p.resource = 'sandbox' AND p.action = 'read' ON CONFLICT DO NOTHING;
