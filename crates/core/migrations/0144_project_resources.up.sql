-- Every resource that lives in an environment, one row each, so a list of them is written once.
-- `label` is what a person reads, `rank` the order the kinds are listed in, and `listed` is
-- false for a volume that only belongs to what mounts it.
CREATE VIEW project_resources AS
	SELECT 'application' AS kind, 'application' AS label, 0 AS rank, id, project_id, environment_id,
		server_id, name::TEXT AS name, TRUE AS listed
		FROM applications
	UNION ALL
	SELECT 'database', 'database', 1, id, project_id, environment_id, server_id, name::TEXT, TRUE
		FROM databases
	UNION ALL
	SELECT 'model', 'model', 2, id, project_id, environment_id, server_id, name::TEXT, TRUE
		FROM models
	UNION ALL
	SELECT 'stack', 'stack', 3, id, project_id, environment_id, server_id, name::TEXT, TRUE
		FROM stacks
	UNION ALL
	SELECT 'volume', 'volume', 4, v.id, e.project_id, v.environment_id, v.server_id, v.label::TEXT,
		v.standalone
		FROM volumes v JOIN environments e ON e.id = v.environment_id
	UNION ALL
	SELECT 'external', 'external resource', 5, x.id, e.project_id, x.environment_id, NULL::BIGINT,
		x.name::TEXT, TRUE
		FROM external_resources x JOIN environments e ON e.id = x.environment_id
	UNION ALL
	SELECT 'bucket', 'storage bucket', 5, b.id, e.project_id, b.environment_id, b.server_id,
		b.name::TEXT, TRUE
		FROM buckets b JOIN environments e ON e.id = b.environment_id;
