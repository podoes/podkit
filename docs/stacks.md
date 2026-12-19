# Compose stacks

A stack is a docker-compose file that podkit runs as one unit. The file is
stored as written (`stacks.compose_yaml`) and **translated at deploy time** into
one `DeploySpec` per service, so what runs is always what the file and the
stack variables say now. The design and the supported subset are in
`docs/spikes/compose.md`.

## API

`/api/v1/teams/{t}/projects/{p}/stacks`

| Method and path | What |
| --- | --- |
| `POST /` | create from `{name, compose_yaml, server_id, env?}` |
| `GET /` | list |
| `GET /{id}` | stack with services, variable names (never values), warnings, missing variables |
| `PATCH /{id}` | `name`, `compose_yaml`, `env` (set), `unset_env` |
| `POST /{id}/deploy` | queue a deploy, 202 |
| `POST /{id}/stop` | stop the services, dependents first |
| `DELETE /{id}?purge_volumes=true` | remove containers and the network; volumes only with `purge_volumes`. For a server that does not answer, `?force=true&confirm=<slug>` deletes the row and leaves everything on the server (docs/api.md) |
| `GET /{id}/services/{name}/logs` | SSE logs of one service |
| `POST /{id}/services/{name}/restart` | recreate one service |
| `PUT` / `DELETE /{id}/services/{name}/domain` | route a hostname to a service (`{hostname, port?}`) |

An unsupported compose file is **422** with `issues: [{service, path, key, message}]`,
every problem at once.

## Rules

- One private network per stack, `podkit-stack-<id>`; services resolve each
  other by compose name. A service with a domain also joins the shared `podkit`
  network under a name unique to the stack so Traefik can reach it.
- Named volumes are `podkit-stack-<id>-<volume>`.
- `depends_on` orders starts; `service_healthy` waits on the container's health
  check (a dependency without one fails the deploy instead of waiting).
- A redeploy replaces only services whose translated spec changed.
- The agent refuses to join or remove any network not named `podkit-stack-*`
  and refuses `ALL`, `SYS_ADMIN`, `SYS_MODULE`, `SYS_PTRACE`, `SYS_RAWIO`.
- Variables are encrypted at rest and write-only over the API.

## How a compose file is read

A compose file is small and what it becomes is not: variables are filled in, anchors are
replayed, files are mounted. Limits on each of those places have been found short again
and again (#77, #79). So the server does not read a file from a user in its own process.
It starts itself again as `server parse-compose`, hands the child the file and the stack's
variables, and takes back the result.

- The child sets its own limits before it parses the file: 512 MiB of heap and other
  anonymous memory (`RLIMIT_DATA`), 5 s of CPU, no core file. (It first reads the request
  the server built, which is capped, so that read is not under them.) It is one thread with
  no async runtime, so the limits mean what they say. The server waits at most 10 s.
- A file that needs more, runs longer, or overflows the stack ends the child. It is refused
  with one problem saying so; the server is not affected.
- At most four children run at once; further files wait for a turn, up to the 10 s, and are
  then refused as "reading other compose files".
- The same code reads the file in the child and, for the catalog, in the server: the child
  answers exactly what `parse` would. All 489 catalog files read in a median of 2 ms.
- Stacks, template deploys and imports, deploy planning and volume backups read this way.
  The template catalog, which is the operator's own, is read in-process, and so are
  `server check-templates` and the tests.
- On Linux the child is started from `/proc/self/exe`, so an upgrade that replaces the
  binary while the server runs does not stop it from reading files.

## Tests

- `cargo test -p podkit-core --all-features -- stacks::` (the corpus subset is in `crates/core/src/stacks/fixtures/dokploy`)
- `cargo test -p agent -- stack`
- All 433 fully supported Dokploy templates:
  `PODKIT_COMPOSE_CORPUS=<checkout of Dokploy/templates> cargo test -p podkit-core --all-features -- --ignored every_fully_supported`
- Live (real podman, ports 8088/8443): `cargo test -p podkit-core --all-features -- --ignored stack_live`
