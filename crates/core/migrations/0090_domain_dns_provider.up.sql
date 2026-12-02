-- A custom domain whose certificate is answered over DNS (DNS-01) instead of HTTP-01: the
-- provider that answers it. Null is HTTP-01, as before. A wildcard host (`*.example.com`) can
-- only be proven over DNS. RESTRICT: a provider a domain uses cannot be deleted out from under
-- it.
ALTER TABLE custom_domains
	ADD COLUMN dns_provider_id BIGINT REFERENCES dns_providers(id) ON DELETE RESTRICT,
	ADD CONSTRAINT custom_domains_wildcard_needs_dns
		CHECK (hostname NOT LIKE '*.%' OR dns_provider_id IS NOT NULL);
CREATE INDEX custom_domains_dns_provider_idx ON custom_domains (dns_provider_id)
	WHERE dns_provider_id IS NOT NULL;
