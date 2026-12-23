-- Volumes and domains are canvas nodes: their places go when they do, like the other kinds'
-- (0123).
CREATE TRIGGER volumes_forget_canvas_position AFTER DELETE ON volumes
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('volume');
CREATE TRIGGER custom_domains_forget_canvas_position AFTER DELETE ON custom_domains
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('domain');

-- A domain pointed at another application is still served by the one it left, until a
-- deployment of the new one runs with it.
ALTER TABLE custom_domains
	ADD COLUMN moved_from BIGINT CONSTRAINT custom_domains_moved_from_application_id_fkey
		REFERENCES applications (id) ON DELETE SET NULL;
CREATE INDEX idx_custom_domains_moved_from ON custom_domains (moved_from)
	WHERE moved_from IS NOT NULL;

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
