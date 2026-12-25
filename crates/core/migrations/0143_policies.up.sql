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

-- Where the image of a deployment came from (a reused image does not say), and what its
-- container ran with: going back to it may keep that.
ALTER TABLE deployments ADD COLUMN policy_origin TEXT[];
ALTER TABLE deployments ADD COLUMN policy_facts TEXT[];

-- A fork's preview has a password of its own, sealed, in place of the application's users.
ALTER TABLE previews ADD COLUMN password BYTEA;

-- What each container last ran with: a re-run of it may keep that. `service` is the
-- container's name (`app-1`, `db-2`); ids are never reused.
CREATE TABLE policy_ran (
	service TEXT PRIMARY KEY,
	facts   TEXT[] NOT NULL
);

-- Backfill. '*' means "ran before there were records": a re-run keeps everything once, and
-- records it. Only this migration writes it.
UPDATE deployments SET policy_facts = '{*}'
WHERE status IN ('running', 'stopped', 'crashed') OR container_id IS NOT NULL
	OR deployed_config IS NOT NULL;

-- Where the last deployment kept what it ran with, the image and whether it was served are
-- known: what was saved since and never deployed is not recorded.
WITH latest AS (
	SELECT DISTINCT ON (application_id) id, application_id, deployed_config AS config
	FROM deployments WHERE deployed_config IS NOT NULL
	ORDER BY application_id, id DESC
), known AS (
	SELECT l.id, array_remove(ARRAY[
			CASE a.source_kind
				WHEN 'image' THEN 'image:' || (l.config->>'source')
				WHEN 'git' THEN 'git:' || regexp_replace(
					split_part(l.config->>'source', ' at ', 1), '^([A-Za-z+]+://)[^/]*@', '\1')
			END,
			CASE WHEN a.source_kind <> 'image' AND a.build_strategy = 'static'
				THEN 'image:' || s.builder_image END
		], NULL) AS origin,
		ARRAY(SELECT 'folder:' || vs.root FROM volume_mounts m
			JOIN volumes v ON v.id = m.volume_id
			JOIN volume_sources vs ON vs.id = v.source_id
			WHERE m.application_id = a.id)
		|| CASE WHEN l.config->'settings'->>'domains' = 'not routed'
				OR COALESCE(cardinality(r.allow_cidrs), 0) > 0
				OR EXISTS (SELECT 1 FROM access_users u WHERE u.application_id = a.id)
			THEN '{}'::TEXT[] ELSE ARRAY['open'] END AS rest
	FROM latest l
	JOIN applications a ON a.id = l.application_id
	LEFT JOIN app_static_site s ON s.application_id = a.id
	LEFT JOIN access_rules r ON r.application_id = a.id
)
UPDATE deployments d SET policy_origin = k.origin, policy_facts = k.origin || k.rest
FROM known k WHERE d.id = k.id;

INSERT INTO policy_ran (service, facts)
SELECT DISTINCT ON (application_id) 'app-' || application_id, policy_facts
FROM deployments WHERE policy_facts IS NOT NULL
ORDER BY application_id, id DESC;

INSERT INTO policy_ran (service, facts)
SELECT 'db-' || id, '{*}' FROM databases
WHERE container_id IS NOT NULL OR status IN ('running', 'stopped', 'upgrading');

INSERT INTO policy_ran (service, facts)
SELECT 'pooler-' || p.database_id, '{*}' FROM database_poolers p
JOIN databases d ON d.id = p.database_id
WHERE p.container_id IS NOT NULL OR d.status = 'stopped';

INSERT INTO policy_ran (service, facts)
SELECT 'bucket-' || id, '{*}' FROM buckets
WHERE container_id IS NOT NULL OR status IN ('running', 'stopped');

INSERT INTO policy_ran (service, facts)
SELECT 'model-' || id, '{*}' FROM models
WHERE container_id IS NOT NULL OR status IN ('running', 'stopped');

INSERT INTO policy_ran (service, facts)
SELECT 'stack-' || stack_id || '-' || btrim(lower(regexp_replace(name, '[^A-Za-z0-9]', '-', 'g')), '-'),
	'{*}'
FROM stack_services WHERE container_id IS NOT NULL OR spec_hash IS NOT NULL
ON CONFLICT DO NOTHING;
