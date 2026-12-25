-- Guardrails: what a team, or the instance administrator for every team, forbids.
CREATE TABLE policy_rules (
	-- NULL is the instance's layer.
	team_id    BIGINT REFERENCES teams(id) ON DELETE CASCADE,
	rule       TEXT NOT NULL,
	enabled    BOOLEAN NOT NULL,
	allowed    TEXT[] NOT NULL DEFAULT '{}',
	updated_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
	updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	UNIQUE NULLS NOT DISTINCT (team_id, rule)
);

-- A rule lifted for one resource. The resource may be of several tables, so it is not a key:
-- ids are never reused, and the row of a deleted resource lifts nothing.
CREATE TABLE policy_exceptions (
	team_id       BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	resource_kind TEXT NOT NULL,
	resource_id   BIGINT NOT NULL,
	rule          TEXT NOT NULL,
	reason        TEXT NOT NULL,
	granted_by    BIGINT REFERENCES users(id) ON DELETE SET NULL,
	created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	PRIMARY KEY (resource_kind, resource_id, rule)
);
CREATE INDEX idx_policy_exceptions_team ON policy_exceptions (team_id);
