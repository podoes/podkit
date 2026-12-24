-- A PgBouncer container beside a Postgres database. A row with `enabled` false is one whose
-- container and role still have to be removed.
CREATE TABLE database_poolers (
	database_id BIGINT PRIMARY KEY REFERENCES databases(id) ON DELETE CASCADE,
	enabled BOOLEAN NOT NULL DEFAULT TRUE,
	mode VARCHAR(16) NOT NULL DEFAULT 'transaction' CHECK (mode IN ('transaction', 'session')),
	pool_size INTEGER NOT NULL CHECK (pool_size >= 1),
	max_client_conn INTEGER NOT NULL CHECK (max_client_conn >= 1),
	public_port INTEGER,
	-- The lookup role's password, age-encrypted.
	password BYTEA NOT NULL,
	-- The server's max_connections when it was last read.
	max_connections INTEGER,
	container_id VARCHAR(255),
	status_message TEXT,
	updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- A published port is one per server, over both tables. The lock makes two writers of the
-- same server take turns, so neither misses the other's port.
CREATE FUNCTION database_public_port_is_free() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
	server BIGINT;
BEGIN
	IF NEW.public_port IS NULL THEN
		RETURN NEW;
	END IF;
	IF TG_TABLE_NAME = 'databases' THEN
		server := NEW.server_id;
	ELSE
		SELECT server_id INTO server FROM databases WHERE id = NEW.database_id;
	END IF;
	PERFORM pg_advisory_xact_lock(hashtext('database_public_port'), hashint8(server));
	IF EXISTS (
		SELECT 1 FROM database_poolers p JOIN databases d ON d.id = p.database_id
		WHERE d.server_id = server AND p.public_port = NEW.public_port
	) THEN
		-- A pooler's own row is found when an update keeps its port.
		IF TG_TABLE_NAME = 'databases' THEN
			RAISE unique_violation USING CONSTRAINT = 'databases_server_id_public_port_key';
		ELSIF EXISTS (
			SELECT 1 FROM database_poolers p JOIN databases d ON d.id = p.database_id
			WHERE d.server_id = server AND p.public_port = NEW.public_port
				AND p.database_id <> NEW.database_id
		) THEN
			RAISE unique_violation USING CONSTRAINT = 'databases_server_id_public_port_key';
		END IF;
	END IF;
	IF TG_TABLE_NAME = 'database_poolers' THEN
		IF EXISTS (SELECT 1 FROM databases d WHERE d.server_id = server AND d.public_port = NEW.public_port) THEN
			RAISE unique_violation USING CONSTRAINT = 'databases_server_id_public_port_key';
		END IF;
	END IF;
	RETURN NEW;
END $$;

CREATE TRIGGER databases_public_port_free BEFORE INSERT OR UPDATE OF public_port ON databases
	FOR EACH ROW EXECUTE FUNCTION database_public_port_is_free();
CREATE TRIGGER database_poolers_public_port_free BEFORE INSERT OR UPDATE OF public_port ON database_poolers
	FOR EACH ROW EXECUTE FUNCTION database_public_port_is_free();
