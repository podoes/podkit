-- The environment networks this database had and gave up. The cleanup removes only these:
-- another control plane may use the same agent, and its networks are in no row here.
CREATE TABLE retired_networks (
	podman_name VARCHAR(128) PRIMARY KEY
);

CREATE FUNCTION retire_network() RETURNS trigger AS $$
BEGIN
	INSERT INTO retired_networks (podman_name) VALUES (OLD.podman_name) ON CONFLICT DO NOTHING;
	RETURN OLD;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER networks_retired AFTER DELETE ON networks
	FOR EACH ROW WHEN (OLD.kind = 'environment' AND NOT OLD.imported)
	EXECUTE FUNCTION retire_network();
