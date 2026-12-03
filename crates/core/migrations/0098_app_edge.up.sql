-- The server whose proxy answers an application's custom domains (#247). NULL: the server the
-- application runs on, as before. Another server: its proxy holds the certificates and the
-- access rules, and sends the requests to the application's server over its private address
-- (docs/remote-routing.md). Removing the edge server puts the application back on its own.
ALTER TABLE applications
	ADD COLUMN edge_server_id BIGINT REFERENCES servers(id) ON DELETE SET NULL;
-- Whether the proxy of this server was last sent a table with routes in it, so that it is still
-- sent one (an empty one) after its last application is gone, and a push that failed then is
-- repeated until it lands.
ALTER TABLE servers ADD COLUMN remote_routes_pushed BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX idx_applications_edge_server ON applications (edge_server_id)
	WHERE edge_server_id IS NOT NULL;
