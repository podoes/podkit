-- Server pools, a placement policy per resource and server grants (#246).

-- The servers an environment may place resources on. No rows: no pool, a resource goes on
-- the server it was created with, as before.
CREATE TABLE environment_servers (
	environment_id BIGINT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
	PRIMARY KEY (environment_id, server_id)
);
CREATE INDEX idx_environment_servers_server ON environment_servers (server_id);

-- A server's owning team lends it to another team: the grantee can place resources on it, and
-- nothing else (no shell, no firewall, no bootstrap). Only the owning team makes a grant.
CREATE TABLE server_grants (
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
	team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	granted_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
	granted_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	PRIMARY KEY (server_id, team_id)
);
CREATE INDEX idx_server_grants_team ON server_grants (team_id);

-- `pinned`: the server it was created with. `spread` and `binpack`: chosen from the
-- environment's pool at creation (a model stays where its weights were downloaded); `placement_why` keeps the reasons for the resource page.
-- Existing rows stay `pinned`, so nothing moves.
ALTER TABLE applications
	ADD COLUMN placement VARCHAR(8) NOT NULL DEFAULT 'pinned'
		CHECK (placement IN ('pinned', 'spread', 'binpack')),
	ADD COLUMN placement_why TEXT;
ALTER TABLE databases
	ADD COLUMN placement VARCHAR(8) NOT NULL DEFAULT 'pinned'
		CHECK (placement IN ('pinned', 'spread', 'binpack')),
	ADD COLUMN placement_why TEXT;
ALTER TABLE stacks
	ADD COLUMN placement VARCHAR(8) NOT NULL DEFAULT 'pinned'
		CHECK (placement IN ('pinned', 'spread', 'binpack')),
	ADD COLUMN placement_why TEXT;
