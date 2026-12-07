-- What each agent said about the outbound limits of limited teams on its server (#297). Kept in
-- its own table so the servers table and its queries stay as they are.
CREATE TABLE server_egress (
    server_id BIGINT PRIMARY KEY REFERENCES servers (id) ON DELETE CASCADE,
    status JSONB NOT NULL,
    seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Teams the administrator exempted from the outbound limits even though they have a CPU or
-- memory limit.
CREATE TABLE egress_exempt_teams (
    team_id BIGINT PRIMARY KEY REFERENCES teams (id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
