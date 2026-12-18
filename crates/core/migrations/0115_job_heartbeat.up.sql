-- When the process that runs a job last said it was alive. A process that starts, or a peer that
-- sweeps, fails the jobs of a process only when that process's liveness lock is free and this is
-- old, so a dropped liveness connection alone no longer fails a job that is still running.
ALTER TABLE jobs ADD COLUMN heartbeat_at TIMESTAMPTZ;
