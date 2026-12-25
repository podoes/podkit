# Builds: layer cache and build server

Applications built from a repository (Dockerfile, Nixpacks, Railpack or a static site) are built by the agent with
Podman. This page says what is kept between builds, where a build can run, and what it may use.
Everything is optional: with nothing configured an application builds on the server it runs on,
reuses layers, has no caps, and the cache is kept under 10 GB.

A directory sent with [`podkit up`](cli.md#up) is built the same way: the agent unpacks the archive
where a clone would be.

## Build strategies

App → Build → "Build strategy". The strategy applies from the next deploy.

| Strategy | What it needs | How it builds |
|---|---|---|
| Dockerfile | a Dockerfile in the repository | Podman builds it |
| Nixpacks | the `nixpacks` CLI on the agent's `PATH` | nixpacks writes `.nixpacks/Dockerfile`, Podman builds it |
| Railpack | nothing on the host; two images, pulled on first use | Railpack plans the build, BuildKit builds the plan |
| Static site | nothing on the host; a builder image and Caddy | a build command in the builder image, then Caddy serves the output directory |

### Railpack

[Railpack](https://railpack.com) detects the language and writes a build plan; it writes no Dockerfile,
so Podman's own build cannot run it. The agent runs both steps as throwaway containers through the
Podman socket, so the host needs no Railpack and no BuildKit:

1. `railpack prepare` (image `ghcr.io/railwayapp/railpack-frontend`) reads the checked-out
   repository and writes the plan.
2. BuildKit (image `docker.io/moby/buildkit`, running `buildctl-daemonless.sh`) builds the plan with
   the Railpack frontend and writes the image to a tar, which the agent loads into Podman as
   `podkit-<service>:<commit>`, where a Dockerfile build puts it.

Both versions are pinned in `agent/src/railpack.rs` and move together.

- **BuildKit runs in a privileged container.** Under rootless Podman that is root inside the
  agent user's own user namespace, not on the host. Under rootful Podman it is real root, and the
  build runs the repository's code, so use Railpack there only for code you trust. For that
  reason a fork's preview is not built with Railpack unless Podman is rootless; the deployment
  fails with a message saying so. Dockerfile and Nixpacks builds do not need privilege.
- **Cache.** BuildKit keeps its layers and the package caches in the volume
  `podkit-railpack-cache`. "Reuse layers" off passes `--no-cache`. The cache size of the server
  (Settings → Builds) is handed to BuildKit as its own garbage-collection budget
  (`--oci-worker-gc-keepstorage`); how well that holds the volume to the size was not measured. It is not part of
  the size the Builds page reports for Podman's layer cache, and "Clear the cache" does not touch it
  (`podman volume rm podkit-railpack-cache` does).
- **Railpack builds on one server take turns.** Each BuildKit locks the cache volume, so a second
  one would exit; the agent runs one at a time and the deployment log says "waiting for another
  Railpack build on this server to finish". Planning and the other strategies are not held up.
- **CPU and memory caps** apply to the BuildKit container.
- **Environment variables** are not passed to the build, as with Nixpacks; they are set when the
  container runs. Railpack settings that are read from the build environment (`RAILPACK_*`) are
  therefore not available. A `railpack.json` in the repository is read.
- The build needs the network: Railpack downloads its toolchains, and BuildKit pulls the frontend
  image.
- An agent older than this feature refuses a Railpack or static build with "update podkit-agent".

### Static site

For a site that is files once a command has run (a single-page app, a generator's output). The Build
tab asks for:

- **Build image**, the image the command runs in (`docker.io/library/node:lts-alpine` to start).
- **Build command**, run with `sh` in the repository root. Empty when the repository already holds
  the files.
- **Output directory**, relative to the repository root; `.` serves the repository itself.
- **Single-page app**, which answers an unknown path with `/index.html` instead of a 404.

podkit writes a two-stage Dockerfile (`.podkit/static.Dockerfile`) and a Caddyfile into the checkout
and builds it with Podman: the build image runs the command, and only the output directory is
copied into `docker.io/library/caddy:2-alpine`. Caddy listens on port 8080 (or on `PORT` when the
container is given one), so set the application's port to 8080. Caddy serves plain HTTP and
compresses with zstd and gzip; TLS is the proxy's job, as for every application. The build command
and the paths are put into the Dockerfile as JSON, so a quote or a newline in them cannot add an
instruction. The checkout is the repository's, so it is not trusted: a symlink at `.podkit`, at
`.podkit/static.Dockerfile` or at `.podkit/Caddyfile` (and at `.nixpacks` for a Nixpacks build) is
removed as the link and replaced, never written through, so a build cannot overwrite a file
outside its tree.

## Pre-deploy command

App → Build → "Pre-deploy command" runs a shell command once per deploy, in the new image, after the
build or pull and before any new container starts. Its job is database migrations. It is also
`predeploy_command` and `predeploy_timeout` in `podkit.toml`, and
`PUT …/applications/{id}/predeploy` in the API (`{"command": "sqlx migrate run", "timeout_secs": 600}`).

The command runs with `sh -c` in a container of its own, so the image needs `sh`. It gets the
application's variables, environment networks, CPU and memory limits and outbound limits. It gets no
published ports, no routing, no health check and **no volumes**: a migration that needs files from a
volume cannot run here. Its output is part of the deployment log, and the container is removed
when it ends, however it ends.

- **It must be safe to run twice.** A retried deploy runs it again for the same release.
- **Use the database's direct URL**, not one that goes through a connection pooler. Migration tools
  take session locks, which a pooler in transaction mode does not keep.
- **Failure.** A non-zero exit, or running longer than the timeout (10 minutes by default, 1 hour at
  most), fails the deploy with the exit code and the last lines of output. The running containers are
  not touched, nothing is rolled back and `deploy_failed` fires. The deploy deadline is extended by
  the timeout.
- **What the output shows.** Values from a secret provider and the passwords of databases the
  variables refer to are masked in the log and in the error. Any other value the command prints is
  shown, to everyone who may read the application. Notifications carry the exit code only, not the
  output.
- **Old and new overlap.** The release that is live keeps serving while the command runs, so a
  migration must leave the database usable by it.

It runs for every deploy that builds or pulls (including pushes, previews with the preview's own
variables, and canaries, once before the canary starts) and for a promotion or any other deploy of
an image the application has never run. It does not run for a restart, a rollback, a redeploy of the
running image (a changed secret, a moved domain), a wake from sleep, a move or a failover. Deploys of
one application are queued, so two never run it at once.

The agent on the server must support it; an older one is refused before anything is sent.

## Layer cache

Podman keeps the layers of every build as untagged intermediate images. A later build with the
same steps and the same files reuses them, so only the steps after the first change run again.
That is the cache; podkit adds no cache service.

- **Per application: on or off.** App → Build → "Reuse layers from earlier builds". Off asks Podman for a clean build
  (`nocache`) every time.
- **Nixpacks** produces a Dockerfile (`.nixpacks/Dockerfile`) and builds it the same way, so it
  is cached by the same layers.
- **Package-manager caches.** Podman builds honour `RUN --mount=type=cache,target=...` in a
  Dockerfile (for example `/var/cache/apk`, `/root/.cache/pip`, `/root/.npm`). What a package
  manager downloaded stays on the server between builds, even when the step itself has to run
  again. The live test builds a Dockerfile that uses one.
- **Pruning, by size, per server.** Settings → Builds shows what the cache takes on each server
  and lets you set its size (default 10 GB; 0 keeps nothing beyond the images in use). After
  every build the agent prunes down to that size. "Prune to the size" and "Clear the cache" do it now.
  - What counts as cache: layers that no tagged image and no container uses. The layers of a
    running app's image are never touched.
  - What goes first: the oldest. Layers are removed newest-first within the plan, so a child goes
    before its parent.

## Build server

By default an application builds where it runs. A team can name a **build server** (Settings →
Builds), and one application can name its own (App → Build), so a build does not compete with
what is serving.

- Choice order: the application's server, else the team's, else the server it runs on.
- The build runs on the build server's agent (`POST /v1/build`), clones the repository there,
  and writes into the same deployment log as a local build, after a line "building on <server>".
- **Delivery.** M1 (`docs/design/cluster.md`, "Image distribution") recommends agent-to-agent
  save/load for v1 over a registry: a registry is a service that has to be running, and
  moving an image is rare enough that sending changed layers only does not pay yet. So the
  control plane relays `podman save` from the build server into `podman load` on the target as
  one stream (never held in memory) and checks that the image on the target has the content id
  of the one sent. A mismatch fails the deploy. The deploy then runs the image without building.
- **Rollback and restart need no build server.** A deployment keeps the name of its image, and
  the image is on the server that runs it, so rolling back (or restarting) runs it there without
  building or sending anything, even with the build server off.
- **The layer cache stays on the build server.** The target receives the built image only, not
  its base images.
- The build server must be active (its agent running) and belong to the team; a server of
  another team is "not found".

## Limits

- **CPU and memory caps** (Settings → Builds, team-wide) go to Podman's build as `cpuperiod` /
  `cpuquota` and `memory` / `memswap` (no swap on top). Both are empty by default.
- **Builds at once** per server (default 2, 1 to 16). The rest wait in the order they came, and
  the deployment log says "waiting for a build place on <server>". The count is in the control
  plane's memory; after a restart it starts from zero (the interrupted deploys are failed or
  requeued as before).

## Time limits, repository addresses and leftovers

- **Each git command** (clone, fetch) is stopped after **10 minutes** (`GIT_STEP_TIMEOUT` in
  `agent/src/source.rs`). Git also gives up on an HTTPS transfer slower than 1000 bytes a second
  for 60 seconds, and `ssh` on a silent server after 30 s to connect and 60 s without an answer.
  The deploy log says `git clone did not finish within 600s and was stopped`.
- **A deploy job** is cancelled when it has run for **60 minutes**, the wait for a build place and
  the build included. The limit is `DEPLOY_DEADLINE_MINUTES` on the control plane
  (`deploy_deadline_minutes` in `config.toml`; 10 to 1440, default 60; podkit refuses to start
  with a value outside it). The job ends as failed with `the deploy ran longer than 60 minutes
  (DEPLOY_DEADLINE_MINUTES) and was stopped`, and the job slot is free again. The job gets 60
  seconds to stop what it started before it is dropped. **A canary rollout extends it**: an
  application with a canary policy gets the deadline plus the policy's own timeout
  (`ceil(100 / step) * interval + 300` seconds, see `docs/canary.md`), because the clone and the
  build come first and the rollout after them; if that is exceeded the message says `the canary
  deploy ran longer than N minutes (the deploy deadline plus the canary timeout)`. The extension
  has a ceiling of 24 hours and 5 minutes, and a canary policy is refused when its ramp is longer
  than 24 hours, so a rollout is never cut by the deadline that stops a stalled build but cannot
  hold a job place for ever either. A canary deploy runs for the whole rollout, so **at most one
  canary deploy runs per server at a time**; a second waits in the queue like any other job and the
  other place stays free for plain deploys. The limit is read when the job starts: a canary
  enabled while a deploy is already running applies from the next deploy.
  Only deploy jobs
  build. A preview, a move, a drain or an environment clone queues deploy jobs and waits for each
  in steps of its own, so it ends when they do.
- **Repository addresses** follow the outbound policy (`docs/outbound.md`) on the agent that
  clones, the build server's included. The host of an `https://`, `ssh://` or `user@host:path`
  address is resolved first; loopback, link-local (the cloud metadata address), reserved and
  multicast addresses are refused, and private addresses (RFC 1918, CGNAT, unique local) are
  refused unless `outbound_private` is `allow`, which is the default except when `REGISTRATION` is
  `open`. An agent that is newer than its control plane (one that does not send the setting) keeps
  allowing private addresses, as before; loopback and link-local are refused either way. A self-hosted git server on a private address therefore needs `outbound_private=allow`;
  there is no per-repository allow. The deploy log says only `the repository address cannot be
  reached from this server`, whatever the reason. Git resolves the name again when it connects, so
  a name that changes its answer in between is not caught. Git does not follow HTTP redirects
  (`http.followRedirects=false`), because a public server could send it to an address the policy
  refuses: use the final address of the repository (for GitLab, with `.git`).
- **Build workspaces** are `<data_dir>/work/deploy-*`. A build removes its own. The agent removes
  every one at start (nothing runs yet) and, before each new workspace, every one that no build of
  this process owns. Age is not used: a directory's own modification time does not move while the
  files in it change, and how long a build may run is a setting, so a build cut off by a crash or a
  restart does not keep its files and a build that is still running never loses them.

## Where it is

| Where | What |
|---|---|
| Settings → Builds | team build server, CPU and memory caps; per server: builds at once, cache size, prune, clear |
| App → Build | strategy, Dockerfile path, reuse layers, build server (git apps only) |
| Migration `0064` | `build_settings` (team), `server_build_settings`, `app_build_settings` |
| Agent | `POST /v1/build`, `GET /v1/build-cache`, `POST /v1/build-cache/prune`, `GET /v1/images/export`, `POST /v1/images/import` |

Every change is in the audit log (`builds.settings`, `builds.server`, `builds.prune`,
`app.build`).

## Measured times

Live test `agent/tests/build_cache.rs`, run on the development machine with rootless Podman
against the real socket (`cargo test -p agent --test build_cache -- --ignored --nocapture`). The
sample Dockerfile is `FROM alpine:3.21` with two steps of `sleep 4` standing in for an install
and a compile (one of them with a cache mount). The base image was already pulled.

| Build | Time |
|---|---|
| Cold (cache off) | 8.62 s |
| Same Dockerfile, cache on (layers reused) | 0.06 s |
| Cache off again | 8.63 s |

These are the best case: nothing changed between the builds. A real application that changes
its source but not its dependencies reuses the layers up to the first changed `COPY`, so the
gain is the time of the steps before it. The numbers are one run, not an average. Not measured:
a Nixpacks app, what the cache saves on a Railpack build, a build on a second server (the delivery steps are tested against stub agents;
the relay itself was not timed on a real network), and the cost of the prune after the build.

## Not done

- No registry: every deploy to another server sends the whole image, not the changed layers.
- Concurrency is per control plane process; two control planes would not see each other's builds.
- Caps are team-wide, not per application.
