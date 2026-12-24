-- The request log of an application: off unless someone switched it on. The lines themselves
-- stay on the server's disk; `bytes` is what they take there, as the agent last said.
CREATE TABLE request_logs (
	application_id BIGINT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
	enabled BOOLEAN NOT NULL DEFAULT FALSE,
	enabled_at TIMESTAMPTZ,
	retention_hours INTEGER NOT NULL DEFAULT 24 CHECK (retention_hours BETWEEN 1 AND 168),
	keep_query BOOLEAN NOT NULL DEFAULT FALSE,
	client_ip TEXT NOT NULL DEFAULT 'masked' CHECK (client_ip IN ('full', 'masked', 'none')),
	bytes BIGINT NOT NULL DEFAULT 0
);

-- The most the request logs of one server may take.
ALTER TABLE log_settings ADD COLUMN request_max_mb INTEGER NOT NULL DEFAULT 256
	CHECK (request_max_mb >= 16);
