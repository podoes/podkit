-- The old shape has no sources and no tmpfs. Keeping a sourced row would turn it into an empty
-- named volume, so the step refuses and names what has to be deleted first.
DO $$
DECLARE
	blocking TEXT;
BEGIN
	SELECT string_agg(label || ' (' || id || ')', ', ' ORDER BY id) INTO blocking
	FROM volumes WHERE source_id IS NOT NULL OR kind = 'tmpfs';
	IF blocking IS NOT NULL THEN
		RAISE EXCEPTION 'cannot drop volume sources, delete these volumes first: %', blocking;
	END IF;
END $$;

ALTER TABLE volumes
	DROP CONSTRAINT volumes_source_is_for_data,
	DROP CONSTRAINT volumes_size_is_for_tmpfs,
	DROP CONSTRAINT volumes_kind_check,
	ADD CONSTRAINT volumes_kind_check CHECK (kind IN ('data', 'file')),
	DROP COLUMN source_id,
	DROP COLUMN subpath,
	DROP COLUMN size_mb;

DROP TABLE volume_source_grants;
DROP TABLE volume_sources;
