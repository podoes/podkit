-- A project made from a bundle: which bundle, which of its data is already restored (so a
-- second run finishes the work without writing over it), and when it all was.
CREATE TABLE bundle_imports (
	project_id BIGINT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
	bundle_id TEXT NOT NULL,
	restored TEXT[] NOT NULL DEFAULT '{}',
	completed_at TIMESTAMPTZ
);
