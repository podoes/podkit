-- The instance administrator becomes an explicit marker instead of "the oldest account"
-- (#296), so it can be handed to someone else, and the console can suspend people and teams.
--
-- `instance_admin`: at most one row is TRUE, the database refuses a second. The oldest account
-- is the administrator today, so it gets the flag and nothing changes on upgrade. A fresh
-- instance has no administrator until the first account exists: the setup sign-up sets it.
ALTER TABLE users
	ADD COLUMN instance_admin BOOLEAN NOT NULL DEFAULT FALSE,
	ADD COLUMN suspended_at TIMESTAMPTZ,
	ADD COLUMN last_sign_in_at TIMESTAMPTZ,
	-- The administrator cannot be suspended: transfer the role first.
	ADD CONSTRAINT users_admin_not_suspended CHECK (NOT (instance_admin AND suspended_at IS NOT NULL));

CREATE UNIQUE INDEX users_one_instance_admin ON users ((TRUE)) WHERE instance_admin;

UPDATE users SET instance_admin = TRUE
WHERE id = (SELECT id FROM users ORDER BY created_at, id LIMIT 1);

-- A suspended team keeps what runs and stays readable; deploys, creates and changes are refused.
ALTER TABLE teams ADD COLUMN suspended_at TIMESTAMPTZ;
