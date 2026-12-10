-- Backstop for the application's last-Owner checks: a transaction that moves an Owner off the
-- role, or removes one, may not leave a team that still exists with no Owner. The check runs at
-- commit under the team's row lock, so two such transactions meet there one after the other.
-- Deleting the team itself (which cascades its memberships) is fine: the row is gone by then.
CREATE FUNCTION team_keeps_an_owner() RETURNS trigger AS $$
BEGIN
	IF EXISTS (SELECT 1 FROM roles WHERE id = OLD.role_id AND team_id IS NULL AND name = 'Owner') THEN
		PERFORM 1 FROM teams WHERE id = OLD.team_id FOR NO KEY UPDATE;
		IF FOUND AND NOT EXISTS (
			SELECT 1 FROM team_members m JOIN roles r ON r.id = m.role_id
			WHERE m.team_id = OLD.team_id AND r.team_id IS NULL AND r.name = 'Owner'
		) THEN
			RAISE EXCEPTION 'team % would be left without an Owner', OLD.team_id
				USING ERRCODE = 'check_violation';
		END IF;
	END IF;
	RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE CONSTRAINT TRIGGER team_members_keep_an_owner
	AFTER UPDATE OF role_id OR DELETE ON team_members
	DEFERRABLE INITIALLY DEFERRED
	FOR EACH ROW EXECUTE FUNCTION team_keeps_an_owner();
