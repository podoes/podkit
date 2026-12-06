# Point-in-time recovery of Postgres

A Postgres database can be restored to any moment, not only to the time of its last dump. It is
**off by default**, for Postgres 17 and 18 only. MySQL, MongoDB and Redis are not covered: they keep
the daily-dump backups described in `docs/api.md`.

## What it does

Turn it on in the database's Backups tab ("Point-in-time recovery"), or with
`PUT /api/v1/teams/{team}/projects/{project}/databases/{db}/settings` and `"pitr_enabled": true`.
It needs a backup target (an S3 destination) and **recreates the container** (the data is kept), so
the database restarts once when it is turned on or off.

While it is on:

- The server runs with `wal_level=replica`, `archive_mode=on` and `archive_timeout=60`. It copies
  each completed WAL segment into a spool volume, `podkit-db-<id>-wal`, mounted at `/wal-spool`. The
  segment is complete when it is full or after 60 seconds of writes, whichever comes first.
- Once a minute the control plane has the server's agent compress each segment, upload it to
  `<prefix>/pitr/db-<id>/wal/<segment>.gz` and remove it from the spool. The agent never holds the
  target's credentials: the control plane gives it a presigned url per segment.
- Once a day at 03:00 UTC (`pitr_base_schedule`, a five-field cron in UTC), a **base backup**
  (`pg_basebackup`, gzip) goes to `<prefix>/pitr/db-<id>/base/<start>.tar.gz`. A database with no
  base backup gets one on the first minute after it is turned on, and a failed first one is tried
  again every 15 minutes.

So a restore to a time can miss up to about **60 seconds plus the shipping tick of one minute** of
the newest writes: those are in a segment that is not complete or not shipped yet. Writes that are
older than that are restorable.

## Limits

- **The spool cap.** Archiving stops while the spool holds 256 files. Postgres then keeps its WAL in
  `pg_wal` (nothing is lost), which fills the server's disk until the spool drains. At 200 waiting
  segments the database's status message says `WAL archive is behind: <n> segments waiting` and a
  `pitr_archive_behind` notification is sent. The usual cause is a backup target that cannot be
  reached.
- **A base backup is one upload.** It is capped at 5 GiB compressed, like a dump. A database whose
  compressed base is bigger fails its base backups with a message that says so.
- **Storage grows with writes.** Every segment is stored until retention removes it (below). A
  database that writes a lot stores a lot, at 16 MiB before compression for each segment.
- **Deleting a database leaves its archive.** The objects under `<prefix>/pitr/db-<id>/` stay in the
  target, as the dumps of a deleted database do; remove them there. Purging the data also removes the
  WAL spool volume.
- **The WAL needs the same Postgres.** A restore uses the database's own image and major version.
- **One timeline.** Restoring to a time creates a new database; it does not rewind the source, so
  there are no branching timelines to follow.

## Retention

`backup_keep` (default 7) is the number of **base backups** kept. After each base backup, podkit
deletes the older ones and every WAL object that orders before the oldest kept base backup's start
segment, so the archive covers from the oldest kept base to now. The start of a base backup is the
`START WAL LOCATION` of its `backup_label`, which the agent reads as the archive is written.

A restore to a time earlier than the oldest kept base backup finished is refused, and so is one
later than the newest WAL that was shipped.

## Restore to a time

A restore makes a **new database** on the same server, with the same engine, version, limits and
credentials as the source and `pitr_enabled` off. The source is not touched, which makes it the way to
clone a database as it was at some point, for staging for instance.

```sh
D=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/databases/$DB/pitr
curl -s -H "Authorization: Bearer $PK_TOKEN" $D                      # window and base backups
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"target_time":"2026-12-06T10:15:00Z","name":"orders-before-the-bad-deploy"}' \
  $D/restore                                                          # → 202 {"database_id": …, "status": "pending"}
```

`GET` answers `enabled`, `base_schedule`, `restorable_from` and `restorable_until` (RFC 3339, `null`
until a base backup and its WAL are stored) and `base_backups`. `restore` needs `create database` and
`update database` (the copy has the source's credentials) and is audited as `database.pitr_restore`.
`target_time` in the future, before `restorable_from` or after `restorable_until` is a `400` that says
which edge it hit. Poll the new database until its `status` leaves `pending`.

What the job does:

1. Picks the newest base backup that finished by `target_time`, and every WAL object from its start
   segment on that was stored up to ten minutes after `target_time` (the segment `target_time` falls
   in is completed and stored a little later). A missing start segment fails the restore with its name.
2. Has the agent unpack the base into the new database's data volume, put the WAL in a temporary
   volume mounted at `/wal-restore`, and write `recovery.signal` and, in `postgresql.auto.conf`,
   `restore_command = 'cp /wal-restore/%f %p'`, `recovery_target_time = '<t>'` and
   `recovery_target_action = 'promote'`.
3. Starts the container, waits until `pg_is_in_recovery()` is false, and resets those settings.
4. Recreates the container without the WAL volume and removes the volume.

The server stops replaying at `target_time`: a transaction that committed at or before it is in the
copy and a later one is not.

## Restore drills

A database with point-in-time recovery on is drilled differently from the others (see "Restore
drills" in `docs/api.md`): the drill rebuilds the newest base backup and the WAL after it, replays to
five minutes ago (or to the newest shipped WAL, whichever is earlier) in a throwaway container with no
network, counts the tables, and compares them with the count taken when that base backup started, as
for a dump. It tests the whole archive, base and WAL, not only the dump. The drill's `pitr_target` is
the time it replayed to.

## Where it is not proven

- The live test (`cargo test -p podkit-core -- --ignored pitr_live`) runs on rootless Podman with
  Garage as the S3 server and Postgres 17. Other S3 servers and Postgres 18 are not covered by it.
- It was not run on a remote server, through the SSH tunnel to its agent.
