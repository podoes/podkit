# Point-in-time recovery of Postgres

A Postgres database can be restored to any moment, not only to the time of its last dump. It is
**off by default**, for Postgres 17 and 18 only. MySQL, MongoDB and Redis are not covered: they keep
the daily-dump backups described in `docs/api.md`.

## What it does

Turn it on in the database's Backups tab ("Point-in-time recovery"), or with
`PUT /api/v1/teams/{team}/projects/{project}/databases/{db}/settings` and `"pitr_enabled": true`.
Unlike the other fields of that request, which a missing field resets, `pitr_enabled` and
`pitr_base_schedule` stay as they are when left out; send `"pitr_enabled": false` to turn it off.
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
  base backup gets one on the first minute after it is turned on, and so does one that is turned on
  again after being off: the WAL in between was never archived, so the older base backups do not reach
  the new WAL. Until the new base backup finishes, a restore to a time after the gap is refused with
  `the WAL archive has a gap after <segment>`. A failed base backup is tried again every 15 minutes
  until one succeeds.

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
- **Deleting a database with its data removes its archive.** Purging the data ("Also delete the data",
  `purge_data=true`) deletes every object under `<prefix>/pitr/db-<id>/` from the target, besides the
  data and WAL spool volumes: that path is podkit's own, and an archive without its database has no use
  and grows the bill. The job's log says how many objects went. A target that cannot be reached does not
  hold the deletion back: the log says the archive was not removed, and the objects stay for you to
  remove. A delete that keeps the data keeps the archive too. The dumps of a deleted database stay in the
  target as before.
- **The backup target is never `localhost`.** podkit's outbound policy (`docs/outbound.md`) does not
  connect to loopback addresses, so a target on `localhost`, `127.0.0.0/8` or `::1` would save and then
  fail at its first restore or retention. Saving one is refused with `422`
  (`podkit never connects to localhost, …`). Use the storage's hostname, or its private address with
  private networks allowed in Settings → Registration.
- **The WAL needs the same Postgres.** A restore uses the database's own image and major version.
- **The destination is fixed while it is on.** Its archive lives in the destination, so changing a
  database's destination is refused until point-in-time recovery is off, and a destination cannot be
  deleted while a database archives its WAL there (the message names the databases).
- **One timeline.** Restoring to a time creates a new database; it does not rewind the source, so
  there are no branching timelines to follow.

## Retention

`backup_keep` (default 7) is the number of **base backups** kept. After each base backup, podkit
deletes the older ones and every WAL object that orders before the oldest kept base backup's start
segment, so the archive covers from the oldest kept base to now. The start of a base backup is the
`START WAL LOCATION` of its `backup_label`, which the agent reads as the archive is written.

A restore to a time earlier than the oldest kept base backup finished is refused, and so is one
later than the newest WAL that was shipped, and so is one on a server that is being drained (`409`,
like creating a database there).

Failed base backup rows do not pile up: podkit keeps the newest 10 per database, as it does for failed
dump backups and for podkit's own backups.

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

1. Picks the newest base backup that finished by `target_time`, and the WAL from its start segment
   through the segment the target falls in (the first one Postgres completed after `target_time`) and
   the one after it. Segments are chosen by their sequence and the completion time recorded when they
   were shipped, never by when they reached the destination, so an outage that uploaded them late does
   not drop one. A missing start segment fails the restore with its name, and a missing segment in the
   middle fails it with `the WAL archive has a gap after <segment>`.
2. Has the agent unpack the base into the new database's data volume, put the WAL in a temporary
   volume mounted at `/wal-restore`, and write `recovery.signal` and, in `postgresql.auto.conf`,
   `restore_command = 'cp /wal-restore/%f %p'`, `recovery_target_time = '<t>'` and
   `recovery_target_action = 'promote'`. When `target_time` is at or past the end of the archive
   (`restorable_until`), no target time is written: the server replays all of the archive and promotes
   at its end.
3. Starts the container, waits until `pg_is_in_recovery()` is false, and resets those settings.
4. Recreates the container without the WAL volume and removes the volume.

The server stops replaying at `target_time`: a transaction that committed at or before it is in the
copy and a later one is not.

**A stalled archive.** The completion time of a segment is the modification time of its file in the
spool, which is when Postgres archived it. While the spool is full (`WAL archive is behind`) segments
wait in `pg_wal` and are archived late, so their recorded time is later than their real one, and the
segments chosen for a target can end before the WAL that holds it. The restore then notices that the
server stopped short of the target, adds the WAL that follows in the archive and replays on, with the
target kept, until the target is reached or the archive has no more.

**A time after the last commit.** `restorable_until` is when the last segment was completed, which
is later than the last commit in it on a quiet database. A `target_time` between the two is not
"reached" for Postgres, which stops with `recovery ended before configured recovery target was
reached`. The job then adds any WAL the archive holds beyond what was fetched (above). When there is
none, it removes the target from the new database's configuration, but only when the server's log
says that is the reason it stopped (no server to read the log from is a failure, not a go-ahead), and
starts it again to replay to the end of the archive. Nothing in the archive committed after the target,
so the result is the state at the target. The job's log says when the last transaction of the archive
committed, so a restore of a time well after it shows that the database is as of then. If the archive
itself stopped early (a database that was down or whose archiving stalled for good), it is that last
commit you get, and the log is where it says so.

## Restore drills

A database with point-in-time recovery on is drilled differently from the others (see "Restore
drills" in `docs/api.md`): the drill rebuilds the newest base backup and all the WAL after it, replays
to the end of the archive as it is when the drill runs (its log says "the newest base backup of <db> and all the WAL archived after it", not a time), in a throwaway container with no network, counts the tables, and compares
them with the count taken when that base backup started, as for a dump. It tests the whole archive,
base and WAL, not only the dump. The drill's `pitr_target` is the time the archive reaches.

## Where it is not proven

- The live test (`PODKIT_LIVE_PODMAN_SOCKET=… cargo test -p podkit-core --lib -- --ignored
  pitr_live`, with `PODKIT_LIVE_PG_VERSION=18` for Postgres 18) runs on rootless Podman with Garage as
  the S3 server. Other S3 servers are not covered by it.
- It was not run on a remote server, through the SSH tunnel to its agent.
