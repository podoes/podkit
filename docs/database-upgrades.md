# Postgres major version upgrades

A Postgres database can move to a newer major version that podkit ships, under **Upgrade** on the database's page. Minor versions arrive with image updates; this is only for majors. Upgrades go upwards only.

The database is **offline** while it runs. Clients are refused, so no write is made that the new version would not have.

## Preflight

The preflight changes nothing. Each finding passes, warns or blocks. A block cannot be overridden. A warning needs an acknowledgement. It runs again just before the upgrade starts.

| Checked | Blocks when | Warns when |
|---|---|---|
| Disk space | there is not room for a second copy | the free space cannot be read |
| Extensions | one is installed that the new image does not ship | |
| Data a dump would lose | a database takes no connections, a transaction is prepared, a tablespace exists, or `postgres` or `template1` has `ALTER DATABASE .. SET` | there are replication slots, subscriptions, or settings changed with `ALTER SYSTEM` |
| Encoding and locale | | they are not the image's |
| Connections | | anything is connected |
| Point-in-time recovery | | it is on |
| Backup | | there is no backup target |

The new image is asked which extensions it ships. The downtime shown is an estimate from the size of the data.

## What happens

1. With a backup target, podkit takes a backup and restores it into a throwaway copy. A backup covers the database podkit created; other databases you made are in the dump of the upgrade and in the kept old data.
2. The pooler and the database's containers are removed. The old server starts again with no network at all, and the new one joins it.
3. `pg_dumpall` of the new version writes every database, role, password, grant and setting into a new volume. The first error stops it.
4. Row counts of every table, sequence values, large objects, roles with their password verifiers and database settings are compared. A difference stops the upgrade.
5. The database switches to the new volume and starts. The URL and the passwords do not change. The pooler comes back.

A team with a CPU or memory limit needs both limits set on the database before it can be upgraded or rolled back.

The new volume must not exist yet. One that does is left as it is and the upgrade fails: after a restore of the control plane it can be the only copy of what was written since.

If anything fails before the switch, the old version starts again and the upgrade says why. The server's own error message is in the job log. If the agent or podkit stops in the middle, the upgrade is picked up within about a minute of both being back, and ends on one version or the other.

The pre-upgrade server settings changed with `ALTER SYSTEM` and edits to `pg_hba.conf` are not carried over.

## Rolling back and the kept data

The old volume is not written again after the switch and is kept for 7 days. It counts towards the team's disk limit. **Roll back** starts it again, and **everything written since the upgrade is lost**; type the database's name to confirm. The new data is then kept for 7 days. **Delete now** removes the kept copy. A second upgrade waits until it is gone.

The API: `GET …/databases/{id}/upgrade`, `POST …/upgrade/preflight` and `POST …/upgrade` with `{"version": "18"}` (and `"acknowledge_warnings": true`), `POST …/upgrade/rollback` with `{"confirm": "<name>"}`, `DELETE …/upgrade/kept-copy`. The permissions are `database_upgrade`: create to upgrade, read to look, update to roll back, delete to remove the kept copy.

## After restoring podkit's own database

The restored records can be older than the server. The server records which data volume each database last ran from, and podkit does not delete a volume clients have written to on the word of those records.

- **Backup taken during an upgrade.** The database runs the version the server ran last. The upgrade page shows *Upgraded* or *Rolled back*, and the other copy is kept for 7 days.
- **Backup from before a roll back.** **Roll back** on the upgrade page returns to the data you had rolled back to.
- **Kept copy the server ran last.** It is not deleted, and the upgrade page says so.
- **Backup from before the upgrade.** podkit knows nothing of the upgrade and runs the old version on the old volume. What was written since is in `podkit-db-{id}-data-g{n}` on the server (`podman volume ls`), which podkit never deletes. To read it, run `podman run -d --name rescue -v podkit-db-{id}-data-g{n}:/var/lib/postgresql docker.io/library/postgres:18-alpine`, then `podman exec rescue pg_dumpall -U <user> > rescue.sql`. If the old volume was removed after its 7 days, the old version starts empty: load that dump into it.

## Point-in-time recovery

A new cluster starts a new WAL archive, under `pitr/db-{id}/g{n}/` in the backup target, with a base backup taken right after the upgrade. A restore to a time uses the archive of the version that runs, so it cannot go back before the upgrade.

To recover to a moment before the upgrade, within the 7 days: take a backup of the new version if you need what it has, roll back, and restore to that time. The old archive is kept until the new one holds as many base backups as the database keeps and the old data is gone. Until then it can also be replayed by hand with a Postgres of the old major: unpack a base backup from `pitr/db-{id}/base/` and recover from `pitr/db-{id}/wal/`.

WAL is shipped while the upgrade takes its backup, and once more just before the copy. What the database wrote after that may be missing from the archive: the segment that was not yet full, at most 60 seconds of writes, and whatever was written while the database was being stopped. The kept volume has it.

After an upgrade that failed once the database was stopped, the old archive may miss a stretch of WAL, so podkit takes a new base backup at once. A restore to a time between the upgrade attempt and that backup can fail.
