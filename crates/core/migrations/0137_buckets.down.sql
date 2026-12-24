DELETE FROM sidebar_resources WHERE bucket_id IS NOT NULL;
DROP INDEX idx_sidebar_resources_bucket;
DROP INDEX sidebar_resources_key;
ALTER TABLE sidebar_resources
	DROP CONSTRAINT sidebar_resources_one_resource,
	DROP COLUMN bucket_id,
	ADD CONSTRAINT sidebar_resources_one_resource CHECK (
		num_nonnulls(application_id, database_id, model_id, stack_id, volume_id, external_id) = 1
	);
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0)),
	(COALESCE(external_id, 0))
);

ALTER TABLE backup_targets DROP COLUMN bucket_id;
DELETE FROM canvas_positions WHERE node_kind = 'bucket';
DROP TABLE buckets;
DELETE FROM permissions WHERE resource = 'bucket';
