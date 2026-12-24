-- What the agent's health check last said it is and can do. The status sync writes these every
-- sweep so pages need not call the agent; no refusal is decided from them. An older agent reports
-- no features and no runtime classes.
ALTER TABLE servers ADD COLUMN reported_version VARCHAR(40);
ALTER TABLE servers ADD COLUMN features TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE servers ADD COLUMN runtimes TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE servers ADD COLUMN default_runtime VARCHAR(40);
