-- How reachable a server is, as the status sync sees it over time (#245). `status` still says
-- what it always did (pending, active, unreachable); this adds a state that does not flip on
-- one failed check, so something can later react to a server being down.
ALTER TABLE servers
	-- NULL until the server has answered once.
	ADD COLUMN health TEXT CHECK (health IN ('healthy', 'suspect', 'down', 'recovering')),
	ADD COLUMN health_since TIMESTAMPTZ,
	-- The last check that succeeded.
	ADD COLUMN last_seen_at TIMESTAMPTZ,
	-- When a server that would be down is kept `suspect` because most of its team is out of reach
	-- at once (the fault may be podkit's own network).
	ADD COLUMN health_held_since TIMESTAMPTZ,
	-- How long without a success before `suspect` becomes `down`.
	ADD COLUMN failover_grace_s INTEGER NOT NULL DEFAULT 180
		CHECK (failover_grace_s BETWEEN 60 AND 1800),
	-- The address other servers reach this one at (LAN or VPC). NULL: none given.
	ADD COLUMN private_address TEXT CHECK (private_address IS NULL OR length(private_address) <= 45);

-- Two servers of a team cannot share an address: routes to one would reach the other.
CREATE UNIQUE INDEX servers_team_private_address_key
	ON servers (team_id, private_address) WHERE private_address IS NOT NULL;

UPDATE servers SET health = 'healthy', health_since = NOW(), last_seen_at = NOW()
	WHERE status = 'active';
UPDATE servers SET health = 'suspect', health_since = NOW()
	WHERE status = 'unreachable' AND agent_version IS NOT NULL;
