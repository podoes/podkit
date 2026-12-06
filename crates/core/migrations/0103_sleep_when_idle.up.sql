-- Sleeping when idle (#224): podgate stops an application's container after `sleep_after_s` seconds
-- without a request and holds the next request for up to `wake_timeout_s` while the agent starts it
-- again. `sleeping` is what the agent last reported through podgate's event feed (#227).
ALTER TABLE applications
	ADD COLUMN sleep_after_s INTEGER CHECK (sleep_after_s BETWEEN 60 AND 86400),
	ADD COLUMN wake_timeout_s INTEGER NOT NULL DEFAULT 30 CHECK (wake_timeout_s BETWEEN 1 AND 3600),
	ADD COLUMN sleeping BOOLEAN NOT NULL DEFAULT FALSE;

-- Where the control plane is in an agent's podgate event log (`GET /v1/podgate/events`).
ALTER TABLE servers
	ADD COLUMN podgate_events_boot_id TEXT,
	ADD COLUMN podgate_events_seq BIGINT;
