ALTER TABLE teams DROP COLUMN suspended_at;
DROP INDEX users_one_instance_admin;
ALTER TABLE users
	DROP CONSTRAINT users_admin_not_suspended,
	DROP COLUMN last_sign_in_at,
	DROP COLUMN suspended_at,
	DROP COLUMN instance_admin;
