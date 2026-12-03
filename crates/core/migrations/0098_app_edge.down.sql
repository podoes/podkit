DROP INDEX idx_applications_edge_server;
ALTER TABLE servers DROP COLUMN remote_routes_pushed;
ALTER TABLE applications DROP COLUMN edge_server_id;
