DROP INDEX custom_domains_dns_provider_idx;
ALTER TABLE custom_domains
	DROP CONSTRAINT custom_domains_wildcard_needs_dns,
	DROP COLUMN dns_provider_id;
