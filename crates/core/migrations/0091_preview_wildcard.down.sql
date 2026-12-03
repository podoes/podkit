ALTER TABLE custom_domains
	DROP CONSTRAINT custom_domains_wildcard_needs_provider,
	DROP COLUMN wildcard;
ALTER TABLE preview_settings
	DROP CONSTRAINT preview_settings_wildcard_with_provider,
	DROP COLUMN dns_provider_id,
	DROP COLUMN wildcard_domain;
