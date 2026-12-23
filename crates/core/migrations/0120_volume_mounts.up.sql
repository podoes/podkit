-- A volume becomes a resource of an environment, and applications mount it. A data volume is a
-- Podman volume on one server; a file volume is a sealed text mounted read only, with no server.
-- The Podman name stays `podkit-vol-{id}`, so no data on a server is touched.
ALTER TABLE volumes
	ADD COLUMN environment_id BIGINT REFERENCES environments(id),
	ADD COLUMN server_id BIGINT REFERENCES servers(id) ON DELETE RESTRICT,
	ADD COLUMN label VARCHAR(255),
	ADD COLUMN kind VARCHAR(10) NOT NULL DEFAULT 'data' CHECK (kind IN ('data', 'file')),
	ADD COLUMN content BYTEA NOT NULL DEFAULT '',
	ADD COLUMN content_size INTEGER NOT NULL DEFAULT 0,
	ADD COLUMN standalone BOOLEAN NOT NULL DEFAULT FALSE,
	-- Set while the volume is being removed from its server: nothing new may mount it.
	ADD COLUMN deleting_since TIMESTAMPTZ;

CREATE TABLE volume_mounts (
	volume_id BIGINT NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
	application_id BIGINT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
	mount_path VARCHAR(255) NOT NULL,
	read_only BOOLEAN NOT NULL DEFAULT FALSE,
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	PRIMARY KEY (volume_id, application_id),
	CONSTRAINT volume_mounts_application_id_mount_path_key UNIQUE (application_id, mount_path)
);

INSERT INTO volume_mounts (volume_id, application_id, mount_path, created_at)
	SELECT id, application_id, mount_path, created_at FROM volumes;

UPDATE volumes v SET environment_id = a.environment_id, server_id = a.server_id,
	label = a.slug || '-' || left(regexp_replace(rtrim(v.mount_path, '/'), '^.*/', ''), 150)
	FROM applications a WHERE a.id = v.application_id;

-- Two paths of one application, or two slugs, can give one label: the clashing ones take their
-- id. Repeated because a suffixed label can itself be another volume's path.
DO $$
BEGIN
	LOOP
		UPDATE volumes v SET label = v.label || '-' || v.id
			WHERE EXISTS (SELECT 1 FROM volumes o
				WHERE o.environment_id = v.environment_id AND o.label = v.label AND o.id <> v.id);
		EXIT WHEN NOT FOUND;
	END LOOP;
END $$;

ALTER TABLE volumes
	ALTER COLUMN environment_id SET NOT NULL,
	ALTER COLUMN label SET NOT NULL,
	ADD CONSTRAINT volumes_server_is_for_data CHECK ((kind = 'data') = (server_id IS NOT NULL)),
	ADD CONSTRAINT volumes_environment_id_label_key UNIQUE (environment_id, label),
	DROP COLUMN application_id,
	DROP COLUMN mount_path;

CREATE INDEX idx_volumes_server_id ON volumes (server_id) WHERE server_id IS NOT NULL;
