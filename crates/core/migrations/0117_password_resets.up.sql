-- Emailed password reset links (`auth::password`). The link carries 32 random bytes and only
-- their SHA-256 is kept here, like a session's or an invite's, so the database cannot hand out
-- a working link. A link works once (using it deletes every row of the account), lasts 30
-- minutes, and a successful reset also ends every session of the account. Rows go with the
-- account, and `maintenance` prunes the expired ones.
CREATE TABLE password_resets (
	token_hash BYTEA PRIMARY KEY CHECK (octet_length(token_hash) = 32),
	user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	expires_at TIMESTAMPTZ NOT NULL
);

-- The per-account hourly limit on reset emails counts these.
CREATE INDEX password_resets_user ON password_resets (user_id, created_at);
