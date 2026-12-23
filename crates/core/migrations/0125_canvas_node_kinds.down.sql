DELETE FROM sidebar_resources WHERE volume_id IS NOT NULL;
DROP INDEX idx_sidebar_resources_volume;
DROP INDEX sidebar_resources_key;
ALTER TABLE sidebar_resources
	DROP CONSTRAINT sidebar_resources_one_resource,
	DROP COLUMN volume_id,
	ADD CONSTRAINT sidebar_resources_one_resource
		CHECK (num_nonnulls(application_id, database_id, model_id, stack_id) = 1);
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0))
);

ALTER TABLE custom_domains DROP COLUMN moved_from;
DROP TRIGGER custom_domains_forget_canvas_position ON custom_domains;
DROP TRIGGER volumes_forget_canvas_position ON volumes;
DELETE FROM canvas_positions WHERE node_kind IN ('volume', 'domain');
