# Data view

The **Data** tab of a Postgres or MySQL database lists its tables, shows their rows and runs one SQL statement at a time. It runs inside the database's container, so no port is opened and no password reaches the browser. It goes to the database itself, never through the connection pooler.

## Who may do what

| Action | Permission | API token scope |
|---|---|---|
| List tables, browse and filter rows | `read database` | `read:sensitive` as well |
| Run a statement | `update database` | `write` and `read:sensitive` |
| Edit, add or delete a row | `update database`, and the team's write mode | `write` and `read:sensitive` |
| Change the team's data view settings | `update team` | `write` |

Row data is as sensitive as the password that reads it, so a token needs `read:sensitive`, as it does to reveal that password.

## What read only means

Reads never run as the database's own user. podkit makes a login called `podkit_ro` the first time it needs one, in databases that already exist too.

- **Postgres.** `podkit_ro` is not a superuser, has no password, is a member of `pg_read_all_data` only and has `default_transaction_read_only = on`. A statement also runs inside a `READ ONLY` transaction that is rolled back. The server takes it as exactly one statement, so it cannot end the transaction and go on.
- **MySQL.** `podkit_ro` has `SELECT` on the database and nothing else, and can only log in from inside the container. The statement is prepared by the server, which takes exactly one.

The statement reaches the database encoded, so `psql` and `mysql` never see it: `\!`, `\copy`, `\o`, `\c`, `system`, `source` and `tee` are syntax errors, not commands.

The read-only setting is not what protects your data. `podkit_ro` has no right to write, so `SET default_transaction_read_only = off` changes nothing.

### What podkit changes in a Postgres database

The read-only transaction refuses every write but one: `pg_logical_emit_message`, which puts a message into the write-ahead log. podkit takes `EXECUTE` on it from `PUBLIC` and grants it to nobody. Superusers keep it, so the database's own user does. **If another role of yours sends logical messages, grant it back**: `GRANT EXECUTE ON FUNCTION pg_logical_emit_message(boolean, text, text, boolean) TO worker;` (on Postgres 16 and older, without the last `boolean`). Such a grant names the role in your dumps, like any grant of yours.

podkit changes no other right, so opening the tab adds no role's name to a dump.

`podkit_ro` reads everything the database's own user reads, **password hashes included** (`SELECT rolpassword FROM pg_authid`): `pg_read_all_data` covers the system catalogs and Postgres cannot take single tables out of it. Running a statement needs `update database`, which also reveals the database's password.

podkit refuses to read when `podkit_ro` could still write: a table that grants `INSERT`, `UPDATE`, `DELETE` or `TRUNCATE` to `PUBLIC`, or a role you made it a member of. The message names it.

### Limit of the guarantee

A `SECURITY DEFINER` function of yours that `PUBLIC` may execute runs with its owner's rights. Inside the data view it still runs in the read-only transaction, so it cannot write tables. It can do what a read-only transaction allows, such as reading a file if its owner may. Revoke `EXECUTE` from `PUBLIC` on functions that should not be called.

## Limits

- A statement runs for at most 10 seconds. A team can set 1 to 60 under **Settings → Team**. A statement that is too slow, or whose request is given up, is ended in the database too.
- A result holds at most 1,000 rows and 5 MB. A longer one is flagged `truncated`.
- A value longer than 10,000 characters is cut and marked.
- One user may make 120 data view requests a minute.
- Binary values are shown as hexadecimal. `NULL` and an empty string are shown apart.
- A result with no rows has no column names.

## What is recorded

Each statement is audited as `database.query`, with its text cut at 500 characters, and the number of rows or that it failed. The database's password is masked in that text. Rows are never stored or logged, and Postgres is told not to log these statements.

A filter value and the page position are part of the tab's address, so they stay in your browser's history.

## Write mode

Off by default. A team turns it on under **Settings → Team**. While it is off, there is no way to edit, in the page or through the API.

With it on, the rows of a table with a primary key can be edited, added and deleted, one at a time. You type the table's name to confirm. A change applies only while the row still reads as it was shown. If someone changed it in between, nothing happens and you are told.

**Writes run as the database's own user** (`POSTGRES_USER`, a superuser, or `MYSQL_USER`), never as `podkit_ro`. Triggers run as they would for that user: a role that owns a table, or may add a trigger to it, has that trigger run as a superuser when someone edits a row of it here. Changes are audited as `database.row.insert`, `database.row.update` and `database.row.delete`, with the table and column names and no values.

Binary columns, Postgres arrays and generated columns cannot be set. A row with a value too long to show cannot be edited. A table without a primary key is read only.

## API

All paths are under `/api/v1/teams/{team}`.

| Request | Body or query |
|---|---|
| `GET …/projects/{project}/databases/{id}/data/tables` | |
| `GET …/databases/{id}/data/rows` | `schema`, `table`, optionally `column` and `value`, and one of `after`, `before`, `offset` as the previous answer gave it |
| `POST …/databases/{id}/data/query` | `{"sql": "select 1"}` |
| `POST …/databases/{id}/data/rows` | `{"schema", "table", "kind": "insert"\|"update"\|"delete", "old": {…}, "set": {…}, "confirm": "<table>"}` |
| `GET` and `PUT /database-data` | `{"write_mode": false, "timeout_s": 10}` |

Values are strings or `null`. `old` holds every column of the row as `rows` gave it.

An agent older than this feature is refused with a message naming the server: update `podkit-agent`.
