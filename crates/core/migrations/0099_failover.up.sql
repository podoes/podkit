-- Automatic failover of stateless applications (#248).

-- `off`: nothing moves it. `auto`: when its server is down, it is rescheduled onto the rest of
-- its environment's pool. `failover_since` is when it became `auto` or last changed server: a
-- server's lease must have listed it after that before it may be rescheduled.
ALTER TABLE applications
	ADD COLUMN failover VARCHAR(4) NOT NULL DEFAULT 'off' CHECK (failover IN ('off', 'auto')),
	ADD COLUMN failover_since TIMESTAMPTZ;

-- `lease_renewed_at`: when an agent last answered a lease renewal (control plane clock, taken
-- after the answer), so the agent's lease has lapsed by then plus the lease length.
-- `lease_listed_at`: when that renewal began; the applications it listed were `auto` by then.
-- Null: the agent never took a lease, so it fences nothing and nothing is rescheduled off it.
ALTER TABLE servers
	ADD COLUMN lease_renewed_at TIMESTAMPTZ,
	ADD COLUMN lease_listed_at TIMESTAMPTZ;

-- `failover_reason`: set on a move the control plane started because the server was down.
-- `stale_removed_at`: when the old server's container of a rebuild move was removed after the
-- server came back. Moves from before this migration count as done.
ALTER TABLE application_moves
	ADD COLUMN failover_reason TEXT,
	ADD COLUMN stale_removed_at TIMESTAMPTZ;
UPDATE application_moves SET stale_removed_at = NOW();

-- One row per application and episode of its server being down: the one writer of the decision.
-- `waiting`: no server could take it yet, tried again every sweep. `moving`: a move was queued,
-- and nothing else is tried for this episode.
CREATE TABLE failover_attempts (
	application_id BIGINT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
	down_since TIMESTAMPTZ NOT NULL,
	outcome VARCHAR(8) NOT NULL CHECK (outcome IN ('waiting', 'moving')),
	detail TEXT NOT NULL DEFAULT '',
	move_id BIGINT REFERENCES application_moves(id) ON DELETE SET NULL,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	PRIMARY KEY (application_id, server_id, down_since)
);
