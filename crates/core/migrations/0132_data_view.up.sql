-- The data view of a team's databases: editing rows is off until a team turns it on, and a
-- statement runs for at most this long.
ALTER TABLE teams ADD COLUMN data_write BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE teams ADD COLUMN data_timeout_s INTEGER NOT NULL DEFAULT 10
	CHECK (data_timeout_s BETWEEN 1 AND 60);
