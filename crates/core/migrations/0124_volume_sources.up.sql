-- A folder an administrator registered on a server, for the volumes of the teams it is granted
-- to. tmpfs is a third kind of volume: a size-capped memory filesystem with no server.
CREATE TABLE volume_sources (
	id BIGINT PRIMARY KEY,
	name VARCHAR(60) NOT NULL UNIQUE,
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE RESTRICT,
	root VARCHAR(1024) NOT NULL,
	isolation VARCHAR(10) NOT NULL DEFAULT 'per_team' CHECK (isolation IN ('per_team', 'whole')),
	read_only BOOLEAN NOT NULL DEFAULT FALSE,
	relabel VARCHAR(10) NOT NULL DEFAULT 'none' CHECK (relabel IN ('none', 'shared')),
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE volume_source_grants (
	source_id BIGINT NOT NULL REFERENCES volume_sources(id) ON DELETE CASCADE,
	team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	PRIMARY KEY (source_id, team_id)
);

ALTER TABLE volumes
	ADD COLUMN source_id BIGINT REFERENCES volume_sources(id) ON DELETE RESTRICT,
	ADD COLUMN subpath VARCHAR(255) NOT NULL DEFAULT '',
	ADD COLUMN size_mb INTEGER CHECK (size_mb > 0),
	DROP CONSTRAINT volumes_kind_check,
	ADD CONSTRAINT volumes_kind_check CHECK (kind IN ('data', 'file', 'tmpfs')),
	ADD CONSTRAINT volumes_source_is_for_data CHECK (source_id IS NULL OR kind = 'data'),
	ADD CONSTRAINT volumes_size_is_for_tmpfs CHECK ((kind = 'tmpfs') = (size_mb IS NOT NULL));

CREATE INDEX idx_volumes_source_id ON volumes (source_id) WHERE source_id IS NOT NULL;
