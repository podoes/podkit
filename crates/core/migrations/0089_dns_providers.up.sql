-- DNS providers: how an ACME challenge gets answered by DNS (RFC 2136 or a webhook). Per team,
-- like the servers whose proxies use them. `config` is the tagged `proto::DnsConfig` (no secret);
-- `secret` is the TSIG secret or bearer token, sealed like every other secret. `version` counts
-- up on every change, and travels with the provider so a proxy and a server can tell a rotated
-- credential from the one they hold.
CREATE TABLE dns_providers (
	id         BIGINT PRIMARY KEY,
	team_id    BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	name       VARCHAR(60) NOT NULL,
	config     JSONB NOT NULL,
	zones      TEXT[] NOT NULL CHECK (cardinality(zones) >= 1),
	secret     BYTEA,
	version    BIGINT NOT NULL DEFAULT 1,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	UNIQUE (team_id, name)
);
