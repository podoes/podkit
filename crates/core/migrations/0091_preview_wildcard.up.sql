-- Wildcard previews: an application's previews get `<preview slug>.<wildcard_domain>`, served
-- with one wildcard certificate (`*.<wildcard_domain>`) that a DNS provider proves, instead of
-- one order per pull request. Both or neither. RESTRICT: a provider previews use cannot be
-- deleted from under them.
ALTER TABLE preview_settings
	ADD COLUMN wildcard_domain VARCHAR(253),
	ADD COLUMN dns_provider_id BIGINT REFERENCES dns_providers(id) ON DELETE RESTRICT,
	ADD CONSTRAINT preview_settings_wildcard_with_provider
		CHECK ((wildcard_domain IS NULL) = (dns_provider_id IS NULL));

-- The wildcard certificate (`*.preview.example.com`) that already covers a domain, for the
-- domains previews make: the proxy asks for that certificate and never orders one for the host.
ALTER TABLE custom_domains
	ADD COLUMN wildcard VARCHAR(255),
	ADD CONSTRAINT custom_domains_wildcard_needs_provider
		CHECK (wildcard IS NULL OR dns_provider_id IS NOT NULL);
