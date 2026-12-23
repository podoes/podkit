-- Volumes are canvas nodes: their places go when they do, like the other kinds' (0123).
CREATE TRIGGER volumes_forget_canvas_position AFTER DELETE ON volumes
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('volume');

-- And they are sidebar resources: a favourite, in a folder, or opened lately (0119).
ALTER TABLE sidebar_resources
	ADD COLUMN volume_id BIGINT REFERENCES volumes (id) ON DELETE CASCADE,
	DROP CONSTRAINT sidebar_resources_one_resource,
	ADD CONSTRAINT sidebar_resources_one_resource
		CHECK (num_nonnulls(application_id, database_id, model_id, stack_id, volume_id) = 1);
DROP INDEX sidebar_resources_key;
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0))
);
CREATE INDEX idx_sidebar_resources_volume ON sidebar_resources (volume_id)
	WHERE volume_id IS NOT NULL;
