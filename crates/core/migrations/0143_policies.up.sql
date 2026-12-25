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

-- Where the image of a deployment came from: a reused image does not say.
ALTER TABLE deployments ADD COLUMN policy_origin TEXT[];

-- What each container last ran with: a re-run of it may keep that. `service` is the
-- container's name (`app-1`, `db-2`); ids are never reused.
CREATE TABLE policy_ran (
	service TEXT PRIMARY KEY,
	facts   TEXT[] NOT NULL
);

-- Backfill: what runs before there is any rule was allowed, so restarting or moving it keeps
-- working.
UPDATE deployments d SET policy_origin = array_remove(ARRAY[
		CASE WHEN a.source_kind = 'image' THEN 'image:' || a.image END,
		CASE WHEN a.source_kind = 'git' THEN 'git:' || regexp_replace(a.repo_url, '^([A-Za-z+]+://)[^/]*@', '\1') END,
		CASE WHEN a.source_kind <> 'image' AND a.build_strategy = 'static' THEN 'image:' || s.builder_image END
	], NULL)
FROM applications a LEFT JOIN app_static_site s ON s.application_id = a.id
WHERE d.application_id = a.id AND d.status IN ('running', 'stopped');

INSERT INTO policy_ran (service, facts)
SELECT 'app-' || a.id,
	latest.policy_origin
	|| ARRAY(SELECT 'folder:' || vs.root FROM volume_mounts m
		JOIN volumes v ON v.id = m.volume_id
		JOIN volume_sources vs ON vs.id = v.source_id
		WHERE m.application_id = a.id)
	|| CASE WHEN COALESCE(r.internal_only, FALSE)
			OR EXISTS (SELECT 1 FROM mcp_servers x WHERE x.application_id = a.id)
			OR COALESCE(cardinality(r.allow_cidrs), 0) > 0
			OR EXISTS (SELECT 1 FROM access_users u WHERE u.application_id = a.id)
		THEN '{}'::TEXT[] ELSE ARRAY['open'] END
FROM applications a
JOIN LATERAL (SELECT policy_origin FROM deployments d
	WHERE d.application_id = a.id AND d.policy_origin IS NOT NULL
	ORDER BY d.id DESC LIMIT 1) latest ON TRUE
LEFT JOIN access_rules r ON r.application_id = a.id;

INSERT INTO policy_ran (service, facts)
SELECT 'db-' || id, ARRAY['port:' || public_port] FROM databases
WHERE container_id IS NOT NULL AND public_port IS NOT NULL;

INSERT INTO policy_ran (service, facts)
SELECT 'pooler-' || database_id, ARRAY['port:' || public_port] FROM database_poolers
WHERE container_id IS NOT NULL AND public_port IS NOT NULL;

INSERT INTO policy_ran (service, facts)
SELECT 'bucket-' || id, ARRAY['bucket'] FROM buckets
WHERE container_id IS NOT NULL AND public <> 'off';
