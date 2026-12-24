# Connection pooling

A Postgres database can run [PgBouncer](https://www.pgbouncer.org/) beside it. Applications connect to the pooler, and the pooler shares a small number of real connections between them. Turn it on under **Pooling** on the database's Overview, or with `PUT …/databases/{id}/pooler`. It is off by default and only for Postgres.

The pooler joins the environment's network as `podkit-pooler-{id}` on port 6432. It reserves 64 MB of memory and 0.25 CPU of the team's quota.

## Two URLs

| Reference | Goes to | Use it for |
|---|---|---|
| `${{db.<name>.url}}` | Postgres, port 5432 | migrations, pre-deploy commands, administration, session features |
| `${{db.<name>.pooled_url}}` | PgBouncer, port 6432 | applications |

A deploy that refers to `pooled_url` while pooling is off fails and says so. Turning pooling off is refused while a variable uses the pooled URL; the answer names the applications.

On the project canvas, a wire to a pooled database offers **Use the pooled URL**.

Run migrations over the direct URL. Backups, point-in-time recovery, restore drills, statistics and the terminal always connect to Postgres directly.

## What transaction mode breaks

The pool mode is `transaction` unless you pick `session`. In transaction mode a server connection is yours only for one transaction. The bundled version is PgBouncer 1.26.2, and its [SQL feature map](https://www.pgbouncer.org/features.html#sql-feature-map-for-pooling-modes) lists these as never working in transaction mode:

- `SET` and `RESET`
- `LISTEN` (`NOTIFY` works)
- `WITH HOLD` cursors
- SQL `PREPARE` and `DEALLOCATE`
- temporary tables with `PRESERVE ROWS` or `DELETE ROWS` (`ON COMMIT DROP` works)
- `LOAD`
- session-level advisory locks

Protocol-level prepared statements, the ones database drivers make, do work: podkit sets [`max_prepared_statements`](https://www.pgbouncer.org/config.html#max_prepared_statements) to 200.

Startup parameters other than those PgBouncer tracks are refused; `extra_float_digits` is ignored.

`session` mode keeps a server connection for as long as the client is connected. Everything works, and the pool size limits the number of clients at work at once.

## Sizes

| Setting | Default | Limit |
|---|---|---|
| `pool_size`: server connections per database and user | 20 | `max_connections` − 10 |
| `max_client_conn`: client connections | 200 | 50 × `max_connections`, 10000 at most |

All pools of one database together never take more than `max_connections` − 10 server connections. The other 10 stay free for direct connections. podkit reads `max_connections` from the running server when you save the settings.

## Public port

The pooler is not published, even when the database has a public port. Set **Public port of the pooler** to publish it. The rules are those of the database's port, and one port is used once per server. Its traffic is not encrypted by podkit, as with the database's own port.

## Authentication

podkit creates the login role `podkit_pooler` in the database. The role can call one function, `podkit_pooler.lookup`, which returns the SCRAM verifier of the user who is connecting. Clients authenticate with their own password, which the pooler passes through, so a password change needs no restart.

The lookup answers for no superuser except the database's own user (`podkit`), whose password your applications already hold.

A user whose password is stored as an md5 hash cannot connect through the pooler. If that is the database's own user, turning pooling on fails until you set the password again with `password_encryption = scram-sha-256`.

## Lifecycle

The pooler stops, starts, restarts and is deleted with its database. A copy of the environment (clone or preview) pools what the source pools, with no public port. A point-in-time restore makes a new database with pooling off. The status sync brings back a pooler that disappeared, and finishes a removal that a crash interrupted. A forced delete of a database on a server that does not answer leaves the pooler's container there, as it does the database's.

The server's agent must support pooling; update `podkit-agent` if podkit says it is too old. The image is `ghcr.io/cloudnative-pg/pgbouncer`, pinned by digest: PgBouncer is [ISC licensed](https://github.com/pgbouncer/pgbouncer/blob/pgbouncer_1_26_2/COPYRIGHT) and the image build is [Apache-2.0](https://github.com/cloudnative-pg/pgbouncer-containers).

## API

```sh
D=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/databases/$DB
# Turn on, or replace the settings; a field left out takes its default.
curl -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"mode":"transaction","pool_size":20,"max_client_conn":200}' $D/pooler
# Turn off.
curl -X DELETE -H "Authorization: Bearer $PK_TOKEN" $D/pooler
```

Both need `update database`. `GET $D` shows `pooler`, and `connection.pooled_url` to a token with `read:sensitive`.

In a project file:

```toml
[projects.shop.environments.production.databases.pg]
server = "node-01"
engine = "postgres"
pooler = { mode = "transaction", pool_size = 20, max_client_conn = 200 }
```
