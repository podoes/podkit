-- `podkit up`: applications whose source is an archive the CLI uploads. The archive itself is a
-- file in the control plane's data directory, named by its SHA-256.
ALTER TABLE applications
	DROP CONSTRAINT applications_source_check,
	ADD CONSTRAINT applications_source_check CHECK (
		(source_kind = 'git' AND repo_url IS NOT NULL AND image IS NULL)
		OR (source_kind = 'image' AND image IS NOT NULL AND repo_url IS NULL)
		OR (source_kind = 'upload' AND image IS NULL AND repo_url IS NULL)
	);

CREATE TABLE app_uploads (
	id             BIGSERIAL PRIMARY KEY,
	application_id BIGINT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
	sha256         TEXT NOT NULL,
	size_bytes     BIGINT NOT NULL,
	uploaded_by    BIGINT REFERENCES users(id) ON DELETE SET NULL,
	created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX idx_app_uploads_application ON app_uploads (application_id, id);
CREATE INDEX idx_app_uploads_sha256 ON app_uploads (sha256);

-- The archive a deployment builds, or built its image from.
ALTER TABLE deployments ADD COLUMN upload_id BIGINT REFERENCES app_uploads(id) ON DELETE SET NULL;
CREATE INDEX idx_deployments_upload ON deployments (upload_id) WHERE upload_id IS NOT NULL;

-- One row per upload, for the per-team rate limit; `expires_at` is in the future while the body
-- is still being read.
CREATE TABLE upload_attempts (
	id         BIGSERIAL PRIMARY KEY,
	team_id    BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
	started_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX idx_upload_attempts_team ON upload_attempts (team_id, started_at);
