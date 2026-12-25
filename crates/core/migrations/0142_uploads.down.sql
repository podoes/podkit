DROP TABLE IF EXISTS upload_attempts;
ALTER TABLE deployments DROP COLUMN IF EXISTS upload_id;
DROP TABLE IF EXISTS app_uploads;
DELETE FROM applications WHERE source_kind = 'upload';
ALTER TABLE applications
	DROP CONSTRAINT applications_source_check,
	ADD CONSTRAINT applications_source_check CHECK (
		(source_kind = 'git' AND repo_url IS NOT NULL AND image IS NULL)
		OR (source_kind = 'image' AND image IS NOT NULL AND repo_url IS NULL)
	);
