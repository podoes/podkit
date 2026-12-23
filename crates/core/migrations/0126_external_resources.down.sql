DELETE FROM sidebar_resources WHERE external_id IS NOT NULL;
DROP INDEX idx_sidebar_resources_external;
DROP INDEX sidebar_resources_key;
ALTER TABLE sidebar_resources
	DROP CONSTRAINT sidebar_resources_one_resource,
	DROP COLUMN external_id,
	ADD CONSTRAINT sidebar_resources_one_resource
		CHECK (num_nonnulls(application_id, database_id, model_id, stack_id, volume_id) = 1);
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0))
);

DELETE FROM canvas_positions WHERE node_kind = 'external';
DROP TABLE external_vars;
DROP TABLE external_resources;
DELETE FROM permissions WHERE resource = 'external_resource';
