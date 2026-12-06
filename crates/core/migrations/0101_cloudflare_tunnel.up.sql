-- Cloudflare Tunnel ingress (#225). An account is a team's Cloudflare API token and account id;
-- `api_token` is sealed like every other secret and never read back. A server that has a tunnel
-- holds the tunnel's id and its run token (sealed), and keeps the account it was made with: the
-- account cannot be deleted while a tunnel needs it.
CREATE TABLE cloudflare_accounts (
	id         BIGINT PRIMARY KEY,
	team_id    BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	name       VARCHAR(60) NOT NULL,
	account_id TEXT NOT NULL,
	api_token  BYTEA NOT NULL,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	UNIQUE (team_id, name)
);

CREATE TABLE server_tunnels (
	server_id             BIGINT PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
	cloudflare_account_id BIGINT NOT NULL REFERENCES cloudflare_accounts(id) ON DELETE RESTRICT,
	tunnel_id             TEXT NOT NULL,
	tunnel_token          BYTEA NOT NULL,
	created_at            TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- A domain served through the tunnel of its application's server: Cloudflare terminates TLS.
ALTER TABLE custom_domains ADD COLUMN via_tunnel BOOLEAN NOT NULL DEFAULT FALSE;
