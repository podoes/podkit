ALTER TABLE stacks DROP COLUMN placement_why, DROP COLUMN placement;
ALTER TABLE databases DROP COLUMN placement_why, DROP COLUMN placement;
ALTER TABLE applications DROP COLUMN placement_why, DROP COLUMN placement;
DROP TABLE server_grants;
DROP TABLE environment_servers;
