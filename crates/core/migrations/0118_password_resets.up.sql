-- Emailed password reset links (`auth::password`). The link carries 32 random bytes and only
-- their SHA-256 is kept here, like a session's or an invite's, so the database cannot hand out
-- a working link. A link works once: a reset or a password change marks every link of the
-- account spent (`spent_at`) rather than deleting it, because the rows also count the mails
-- sent in the last hour. A link lasts 30 minutes; `maintenance` prunes rows an hour after they
-- were made. Rows go with the account.
CREATE TABLE password_resets (
	token_hash BYTEA PRIMARY KEY CHECK (octet_length(token_hash) = 32),
	user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	expires_at TIMESTAMPTZ NOT NULL,
	spent_at TIMESTAMPTZ
);

-- The per-account hourly limit on reset emails counts these.
CREATE INDEX password_resets_user ON password_resets (user_id, created_at);

-- Counts the times the password was set by a change or a reset. A sign-in that checked the
-- password before one of them must not open a session after it: session and second-step
-- creation require the version the password was checked at (`auth::Verified`).
ALTER TABLE users ADD COLUMN password_version BIGINT NOT NULL DEFAULT 0;
