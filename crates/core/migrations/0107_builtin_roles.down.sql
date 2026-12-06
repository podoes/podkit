DROP INDEX IF EXISTS roles_team_lower_name;
-- Whoever holds one of the roles goes back to Member; open invites for them go with the role.
UPDATE team_members SET role_id = 2 WHERE role_id IN (3, 4, 5);
DELETE FROM roles WHERE id IN (3, 4, 5) AND team_id IS NULL;
