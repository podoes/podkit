-- The old shape holds one data volume per application path, mounted read and write. Anything
-- else cannot be written in it, and dropping it would lose files or backups, so the step
-- refuses and names what has to be detached or deleted first: file volumes, volumes nothing
-- mounts, volumes several applications mount and read-only mounts.
DO $$
DECLARE
	blocking TEXT;
BEGIN
	SELECT string_agg(v.label || ' (' || v.id || ')', ', ' ORDER BY v.id) INTO blocking
	FROM volumes v
	WHERE v.kind <> 'data'
		OR (SELECT COUNT(*) FROM volume_mounts m WHERE m.volume_id = v.id) <> 1
		OR EXISTS (SELECT 1 FROM volume_mounts m WHERE m.volume_id = v.id AND m.read_only);
	IF blocking IS NOT NULL THEN
		RAISE EXCEPTION 'cannot go back to one volume per application, detach or delete first: %', blocking;
	END IF;
END $$;

ALTER TABLE volumes
	ADD COLUMN application_id BIGINT REFERENCES applications(id) ON DELETE CASCADE,
	ADD COLUMN mount_path VARCHAR(255);

UPDATE volumes v SET application_id = m.application_id, mount_path = m.mount_path
	FROM volume_mounts m WHERE m.volume_id = v.id;

ALTER TABLE volumes
	ALTER COLUMN application_id SET NOT NULL,
	ALTER COLUMN mount_path SET NOT NULL,
	ADD CONSTRAINT volumes_application_id_mount_path_key UNIQUE (application_id, mount_path),
	DROP COLUMN environment_id,
	DROP COLUMN server_id,
	DROP COLUMN label,
	DROP COLUMN kind,
	DROP COLUMN content,
	DROP COLUMN content_size,
	DROP COLUMN standalone,
	DROP COLUMN deleting_since;

DROP TABLE volume_mounts;
