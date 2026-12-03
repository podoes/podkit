DROP INDEX servers_team_private_address_key;
ALTER TABLE servers
	DROP COLUMN health,
	DROP COLUMN health_since,
	DROP COLUMN last_seen_at,
	DROP COLUMN health_held_since,
	DROP COLUMN failover_grace_s,
	DROP COLUMN private_address;
