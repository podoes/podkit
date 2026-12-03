DELETE FROM custom_domains WHERE path_prefix <> '';
ALTER TABLE custom_domains
	DROP CONSTRAINT custom_domains_wildcard_no_path,
	DROP CONSTRAINT custom_domains_strip_needs_path,
	DROP CONSTRAINT custom_domains_path_form,
	DROP CONSTRAINT custom_domains_host_path_key,
	DROP COLUMN strip_prefix,
	DROP COLUMN path_prefix,
	ADD CONSTRAINT custom_domains_hostname_key UNIQUE (hostname);
