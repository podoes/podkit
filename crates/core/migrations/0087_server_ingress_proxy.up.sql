-- The reverse proxy this server runs, chosen on the server's page. NULL follows the
-- instance default (INGRESS_PROXY); it reaches the server at its next routed deploy.
ALTER TABLE servers ADD COLUMN ingress_proxy VARCHAR(10)
	CHECK (ingress_proxy IN ('traefik', 'podgate'));
