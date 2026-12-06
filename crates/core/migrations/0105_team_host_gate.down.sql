-- Nothing to restore. The rows the up migration deleted were `local` servers that nothing
-- referred to, and the code before this migration works for a team that has no server: it
-- adds one or is lent one. Re-creating them would also invent a Podman socket path.
SELECT 1;
