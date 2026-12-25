# Moving a project: bundles

A bundle is one file with a project's `podkit.toml`, its secret values and the data of its
volumes and databases. Export it on one podkit, import it on another.

```sh
podkit project export web -o web.podkit --stop
PODKIT_URL=https://new.example.com PODKIT_TOKEN=pk_… \
  podkit project import web.podkit --map-server local=local            # the plan
PODKIT_URL=https://new.example.com PODKIT_TOKEN=pk_… \
  podkit project import web.podkit --map-server local=local --apply --deploy
```

Both podkits need agents new enough to move data; an older one is refused by name and version.

## The key

The whole bundle is encrypted with [age](https://age-encryption.org). Nothing in it is
readable without the key: not the names, not the settings, not the data.

- A passphrase: from `PODKIT_BUNDLE_PASSPHRASE`, or typed when asked. An export needs at least
  12 characters.
- Or a public key: `--recipient age1…` on export, `--identity <file>` with the matching
  `AGE-SECRET-KEY-…` on import.

On import the key is sent to the podkit that imports, which decrypts the bundle.

## What is in it

- The `podkit.toml` of the project ([infrastructure as code](README.md)).
- Every secret value the file names. Database passwords podkit generated are **not** in it:
  the imported databases get new ones. A variable that holds a copy of one is listed as a
  warning, because the copy stops working.
- The data of every data volume (standalone, shared, an application's own, a stack's).
- A dump of every Postgres, MySQL and MongoDB database. A database has to be running to be
  dumped. Redis data is not carried. A dump holds no database users, roles or grants: the
  imported database has its own new password, and users you added yourself are added again.
  A Postgres row level security policy that names a role of your own needs that role: when the
  restore stops on it, create the role in the new database and run the import again. MySQL
  views, triggers and routines that one of your own users defines need that user too.

Images are not in it: applications rebuild or pull them on the other side. Model files are not
either: the model download has to exist on the target server.

The export and the plan list what else stays behind, each with the reason: path routes, git
provider connections, backup targets and schedules, volume sources and tmpfs, external
resources, shared variables, tailnet exposures, secret providers, storage buckets with their
objects, and the application settings
`podkit.toml` does not hold (replicas, health checks, canary, sleep, edge and access rules).

## Consistency

Each volume and database is read at its own moment; this is not one snapshot. With `--stop` the
running applications and stacks of the project are stopped while the data is read and started
again before the download begins, also when the export fails or the client goes away. Each
container gets its own grace period to stop. What is stopped is written down first, so it is
started again when podkit itself restarts. If a container does not start, the export fails and
says which, the audit log records `bundle.restart_failed`, and podkit keeps trying for an hour.
Databases keep running: they are dumped, not copied.

## Importing

Without `--apply` nothing changes. The whole bundle is read and every file checked against the
size and SHA-256 its manifest declares, then the plan shows what is created, which data is
restored, what is left out, and what stands in the way:

- Every server name in the bundle needs `--map-server old=new`, also when the name is the same.
- A project with the same slug must not exist, unless it was made by this same bundle.
- An application's name, a network's name and a database's public port must be free on their
  server.
- Each server needs free space, and the team disk quota room, for the data.
- One import or plan runs in a team at a time, and two on the whole instance. An upload may
  take 6 hours.
- A custom domain another project serves is left out, and said so.

With `--apply`, the data files are first staged on the servers they go to and the whole bundle
is checked; a wrong key or a damaged bundle creates nothing. Then the resources are made (with
scheduled tasks paused), the data is restored, the tasks are switched back on, and with
`--deploy` the applications and stacks are deployed. They do not run before their data is in
place.

If an apply stops half way, run the same command again: data already restored is not written
again, and a finished import does nothing. If an application was deployed by hand before its
data was restored, the import refuses to write over it.

## Permissions

Exporting needs read access to everything in the project and the right to change its variables,
applications, databases, models, stacks and volumes, because the bundle carries their secrets
and data; a
token needs `read:sensitive` (`--stop` also needs `deploy`). Importing needs the right to create
projects, what the file creates, and to change databases and volumes when the bundle holds
data; a token needs `write`, plus `deploy` with `--deploy`. Both are in the audit log.

Import only bundles you trust: a bundle chooses the images and compose files that are deployed,
and a database dump is SQL run as the database's superuser. The plan shows what would be made.

## The API

| | |
|---|---|
| `POST /api/v1/teams/{t}/projects/{p}/bundle-export` | `{"passphrase"` or `"recipient", "stop"}`; answers with the bundle |
| `POST /api/v1/teams/{t}/bundles/plan` | the bundle as the body; answers with the plan |
| `POST /api/v1/teams/{t}/bundles/apply` | the same; answers with progress, one JSON object a line |

Plan and apply take their choices in the `x-podkit-bundle` header: base64 of
`{"passphrase" or "identity", "servers": {"old": "new"}, "deploy": false}`.

## The format

An age file holding a tar with, in this order, `bundle.json` (format, version, sizes, checksums
and what was left out), `podkit.toml`, `secrets.toml` and `data/0`, `data/1`, …. A reader
refuses any other entry, name, type or size.
