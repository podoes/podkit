-- A project made from a bundle: which bundle, which of its data is already restored (so a
-- second run finishes the work without writing over it), and when it all was.
CREATE TABLE bundle_imports (
	project_id BIGINT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
	bundle_id TEXT NOT NULL,
	restored TEXT[] NOT NULL DEFAULT '{}',
	completed_at TIMESTAMPTZ
);
ALTER TABLE bundle_imports ADD COLUMN started_at TIMESTAMPTZ NOT NULL DEFAULT NOW();

-- Who is importing into a team. A lease, not a lock of a connection: an upload may take hours,
-- and a process that dies stops renewing it.
CREATE TABLE bundle_import_leases (
	team_id BIGINT PRIMARY KEY REFERENCES teams(id) ON DELETE CASCADE,
	holder TEXT NOT NULL,
	expires_at TIMESTAMPTZ NOT NULL
);

-- What a bundle export stops, written before it is stopped. A row goes once its container runs
-- again; `restart_id` is the target of the `bundle_restart` jobs that see to it.
CREATE TABLE bundle_stopped (
	restart_id BIGINT NOT NULL,
	seq INTEGER NOT NULL,
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
	container_id TEXT NOT NULL,
	team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	project_id BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
	user_id BIGINT NOT NULL,
	PRIMARY KEY (restart_id, seq)
);
