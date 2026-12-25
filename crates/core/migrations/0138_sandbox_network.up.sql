-- The allowlist network, the ceilings of a sandbox token, and the hours sandboxes ran.
ALTER TABLE sandboxes DROP CONSTRAINT sandboxes_network_check;
ALTER TABLE sandboxes
	ALTER COLUMN network TYPE VARCHAR(16),
	ADD CONSTRAINT sandboxes_network_check CHECK (network IN ('none', 'allowlist', 'open')),
	-- The allow list of an allowlist sandbox.
	ADD COLUMN allow TEXT[] NOT NULL DEFAULT '{}',
	-- Which variable is put into which header of which host; never a value.
	ADD COLUMN injections JSONB NOT NULL DEFAULT '[]',
	-- The API token that made it, for that token's count of sandboxes.
	ADD COLUMN token_id BIGINT,
	-- When its container ran; NULL when it never did, which costs nothing.
	ADD COLUMN ran_at TIMESTAMPTZ;

-- What a token with the `sandbox` scope may ask for at most; NULL for no ceiling.
ALTER TABLE api_tokens ADD COLUMN sandbox_ceiling JSONB;

-- The runs of sandboxes whose records were deleted, until they are metered.
CREATE TABLE sandbox_runs (
	sandbox_id BIGINT PRIMARY KEY,
	team_id BIGINT NOT NULL,
	started_at TIMESTAMPTZ NOT NULL,
	ended_at TIMESTAMPTZ NOT NULL
);

ALTER TABLE usage_records ADD COLUMN sandbox_hours DOUBLE PRECISION NOT NULL DEFAULT 0;
