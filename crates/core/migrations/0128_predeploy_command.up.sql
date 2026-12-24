-- A command run once per deploy, in the new image, before any new container starts.
ALTER TABLE applications
	ADD COLUMN predeploy_command TEXT
		CHECK (predeploy_command <> '' AND char_length(predeploy_command) <= 4096),
	ADD COLUMN predeploy_timeout_secs INTEGER NOT NULL DEFAULT 600
		CHECK (predeploy_timeout_secs BETWEEN 1 AND 3600);

-- What the deployment does with that command: 'skip' when it must not run (a move, a
-- failover), 'pending' once the deploy knows it will run it, then 'running' and 'done'.
ALTER TABLE deployments
	ADD COLUMN predeploy TEXT CHECK (predeploy IN ('skip', 'pending', 'running', 'done'));
