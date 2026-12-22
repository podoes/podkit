-- Removing a member from a team (`members::remove`), and an Owner's view of their tokens.
--
-- Someone a team's Owner removed stays out of it even when the team's identity provider would
-- add them again at their next sign-in (`sso::signin::apply_groups`). The row is the Owner's
-- decision; adding them again, by hand or by an invite, ends it (`members::insert`).
--
-- Keyed on the address in lower case, not on the account: a provider that spells the address
-- differently, or an account deleted and made again, is the same person here, and the row
-- outlives the account.
CREATE TABLE removed_team_members (
	team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	email VARCHAR(100) NOT NULL CHECK (email = lower(email)),
	removed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	removed_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
	PRIMARY KEY (team_id, email)
);

-- Seeing and revoking other members' API tokens is the Owner's, and no one can hand it to a role
-- they do not hold themselves (a role holds only what its author holds).
INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'api_token'
	FROM (VALUES (1, 'read'), (2, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT 1, id FROM permissions WHERE resource = 'api_token' ON CONFLICT DO NOTHING;
