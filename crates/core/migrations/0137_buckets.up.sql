-- A storage bucket: one Garage container, with its objects and metadata on a volume.
CREATE TABLE buckets (
	id BIGINT PRIMARY KEY,
	environment_id BIGINT NOT NULL REFERENCES environments(id),
	server_id BIGINT NOT NULL REFERENCES servers(id) ON DELETE RESTRICT,
	volume_id BIGINT NOT NULL CONSTRAINT buckets_volume_id_key UNIQUE REFERENCES volumes(id),
	-- Also the S3 bucket name applications see.
	name VARCHAR(63) NOT NULL,
	size_limit_mb INTEGER NOT NULL CHECK (size_limit_mb > 0),
	access_key_id VARCHAR(32) NOT NULL,
	-- age-encrypted.
	secret_key BYTEA NOT NULL,
	rpc_secret BYTEA NOT NULL,
	-- The only name anonymous reads resolve: random, so only the proxy knows it.
	web_alias VARCHAR(40) NOT NULL,
	status VARCHAR(10) NOT NULL DEFAULT 'pending'
		CHECK (status IN ('pending', 'running', 'stopped', 'failed', 'deleting')),
	status_message TEXT,
	container_id VARCHAR(128),
	used_bytes BIGINT,
	-- When the engine was last asked, so that looking at a bucket asks it once a minute.
	used_at TIMESTAMPTZ,
	public VARCHAR(8) NOT NULL DEFAULT 'off' CHECK (public IN ('off', 'api', 'read')),
	domain VARCHAR(255) CONSTRAINT buckets_domain_key UNIQUE,
	public_prefix VARCHAR(128) NOT NULL DEFAULT '',
	-- A domain the running engine may still serve although the row has since moved or closed
	-- public access: cleared once a deploy, a stop or the removal of the engine has applied it.
	former_domain VARCHAR(255),
	keys_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
	CONSTRAINT buckets_environment_id_name_key UNIQUE (environment_id, name),
	CONSTRAINT buckets_public_needs_domain CHECK ((public = 'off') = (domain IS NULL)),
	CONSTRAINT buckets_read_needs_prefix CHECK ((public = 'read') = (public_prefix <> ''))
);
CREATE INDEX idx_buckets_server_id ON buckets (server_id);

CREATE TRIGGER buckets_forget_canvas_position AFTER DELETE ON buckets
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('bucket');

-- A target that is a bucket of this install, with a key of its own.
ALTER TABLE backup_targets ADD COLUMN bucket_id BIGINT
	CONSTRAINT backup_targets_bucket_id_fkey REFERENCES buckets(id);
CREATE INDEX idx_backup_targets_bucket_id ON backup_targets (bucket_id) WHERE bucket_id IS NOT NULL;

ALTER TABLE sidebar_resources
	ADD COLUMN bucket_id BIGINT REFERENCES buckets (id) ON DELETE CASCADE,
	DROP CONSTRAINT sidebar_resources_one_resource,
	ADD CONSTRAINT sidebar_resources_one_resource CHECK (
		num_nonnulls(application_id, database_id, model_id, stack_id, volume_id, external_id,
			bucket_id) = 1
	);
DROP INDEX sidebar_resources_key;
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0)),
	(COALESCE(external_id, 0)), (COALESCE(bucket_id, 0))
);
CREATE INDEX idx_sidebar_resources_bucket ON sidebar_resources (bucket_id)
	WHERE bucket_id IS NOT NULL;

INSERT INTO permissions (id, action, resource)
	SELECT (SELECT COALESCE(MAX(id), 0) FROM permissions) + n, a, 'bucket'
	FROM (VALUES (1, 'create'), (2, 'read'), (3, 'update'), (4, 'delete')) AS v (n, a)
	ON CONFLICT DO NOTHING;
-- As databases: Owner, Admin and Developer manage them; Member and Viewer see them.
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (1), (3), (4)) AS r (id)
	WHERE p.resource = 'bucket' ON CONFLICT DO NOTHING;
INSERT INTO role_permissions (role_id, permission_id)
	SELECT r.id, p.id FROM permissions p, (VALUES (2), (5)) AS r (id)
	WHERE p.resource = 'bucket' AND p.action = 'read' ON CONFLICT DO NOTHING;
