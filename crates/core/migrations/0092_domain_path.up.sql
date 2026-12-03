-- Path routing: a custom domain may serve one path prefix of its host, so applications can share
-- a host (`example.com/api` and `example.com/`). The host alone stays unique for the root route
-- (empty prefix); a prefix is `/seg/seg` without a trailing slash, and only exact hosts take one.
ALTER TABLE custom_domains
	ADD COLUMN path_prefix VARCHAR(128) NOT NULL DEFAULT '',
	ADD COLUMN strip_prefix BOOLEAN NOT NULL DEFAULT FALSE,
	DROP CONSTRAINT custom_domains_hostname_key,
	ADD CONSTRAINT custom_domains_host_path_key UNIQUE (hostname, path_prefix),
	ADD CONSTRAINT custom_domains_path_form CHECK (
		path_prefix = ''
		OR (path_prefix ~ '^(/[A-Za-z0-9._~-]+)+$' AND path_prefix !~ '/\.\.?(/|$)')
	),
	ADD CONSTRAINT custom_domains_strip_needs_path CHECK (NOT strip_prefix OR path_prefix <> ''),
	ADD CONSTRAINT custom_domains_wildcard_no_path CHECK (path_prefix = '' OR hostname NOT LIKE '*.%');
