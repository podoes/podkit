# Changelog

What changed for the person who runs podkit, newest first. Releases before v0.2.0 are on the
[releases page](https://github.com/podoes/podkit/releases).

## v0.3.3

`podkit apply` can finish what it started and says earlier what it cannot do, and Postgres no longer fails large queries for lack of shared memory.

### Upgrade notes

- **Restart each Postgres database once, with Restart in podkit.** Until then it keeps the old 64 MB of shared memory. Stop and Start is not enough. A restart interrupts the database for a moment.
- **Nothing to do for the agents.** Their code did not change, and podkit updates the ones on other servers by itself. This release has no migrations.

### Changed

- **`podkit apply` names refused hostnames in the plan,** before it creates anything: one that something else already serves, one the file gives out twice, a wildcard, and an invalid one. To move a hostname to a resource that comes earlier in the plan, take it off first and apply, then add it (#632).
- **Behind a proxy podkit does not trust,** the instance administrator's **Sign-in and security** page now says so, and names the address to add to `TRUSTED_PROXIES`. Before, every session showed `127.0.0.1` with no explanation. podkit still trusts no proxy by itself (#605).

### Fixed

- **`podkit apply`** that stopped part way could not be run again when the file had a network: it failed with "A network with that name already exists" (#606).
- **Postgres** failed parallel queries with "could not resize shared memory segment". Its shared memory is now half of the memory limit, or 1 GB without a limit, instead of always 64 MB. This is a cap and reserves nothing (#628).

**Full Changelog**: https://github.com/podoes/podkit/compare/v0.3.2...v0.3.3

## v0.3.2

Menu items and restore drills that did nothing or always failed now work, new databases wait until they are ready, and schedules are picked in words.

### Upgrade notes

- **Update podkit, then the agents.** The fixes for images, memory, new databases and podgate need an agent of this release. This release has no migrations.
- **Old images go at once.** The first deploy of each application removes all its images except the newest three.
- **Memory charts of databases on Podman 5 go up.** The databases do not use more than before: their shared memory was missing.
- **One setting for existing servers:** `exit_command_delay = 10` in `containers.conf`, then `systemctl --user restart podman.service`. Without it, Podman keeps about 100 leftover processes around. The step is in `docs/install.md`.
- **Updating the agent of a server on podgate interrupts every site on it for about 11 seconds,** once. It moves to podgate 0.3.3, which replaces the proxy. Servers on Traefik are not affected.

### Changed

- **Schedules in words:** tasks, backups and restore drills offer "Daily at 03:00" or "Weekly on Mo, We". Custom cron stays possible, and saved schedules do not change (#615).
- **Permissions and notification rules** can be ticked a whole column or section at a time (#615).
- **Page headers, facts, logs, uptime and Quadlet units** look the same on every page. Log levels are written in full, and a log line on a phone shows its time (#616, #618).

### Fixed

- **Promote** and **Move to another server** in an application's menu did nothing (#615).
- **Restore drills of MongoDB backups** always ran out of time, so none could pass (#622).
- **A new Postgres, MySQL or MongoDB database** showed "Running" before it accepted connections (#603).
- **Old images** were never removed, neither after a deploy nor when an application was deleted (#613).
- **The memory of databases** on Podman 5 left out shared memory: a Postgres that used 359 MB showed 109 MB (#614).
- **On podgate,** requests waiting for a container that had just stopped could get `503`, although another one could answer (#626).
- The firewall page no longer scrolls sideways on a phone, and discarding a task's changes also resets its "Next runs" (#615).

**Full Changelog**: https://github.com/podoes/podkit/compare/v0.3.1...v0.3.2

## v0.3.1

Applications on a rootless Podman 5 server can see each visitor's own address. Nothing changes until you set it up.

### Upgrade notes

- **Update podkit, then the agents.** The forwarder needs an agent of this release. This release has no migrations.

### New

- **Visitors' addresses on rootless Podman 5:** an optional forwarder, HAProxy on the server, tells the applications who each visitor is. Without it every visitor has one address, so allow lists match nobody and rate limits are shared. It works with Traefik, not with podgate. Turning it on replaces Traefik once, which interrupts every site on that server for about 10 seconds. The setup is in `docs/trusted-proxies.md` (#610).

### Fixed

- **Databases:** podkit's own checks no longer write `FATAL: role "root" does not exist` to a database's log (#608).

**Full Changelog**: https://github.com/podoes/podkit/compare/v0.3.0...v0.3.1

## v0.3.0

Short-lived sandboxes, storage buckets, Postgres upgrades and pooling, policies for what may be deployed, `podkit up`, and a dashboard rebuilt on one component library.

### Upgrade notes

- **Back up the control plane database first.** This release has 14 migrations.
- **Update podkit, then the agents.** An older agent keeps running what it runs. It refuses the new features and names itself in the message.
- **Containers podkit did not make** are no longer routed by Traefik unless they carry a `podkit.service` label. An agent that finds one keeps the old setting and names it on the server's page. The relay in `docs/dashboard-access.md` needs `--label podkit.service=dashboard`.
- **One machine has one firewall rule set.** If several teams saved one for the same server, the set in force is kept and the others are removed.

### New

- **Sandboxes:** short-lived containers for code nobody has reviewed, with a time limit, no network by default, and an allow list of hosts. From the dashboard, the API, MCP and `podkit sandbox`. podkit does not claim isolation against hostile code yet: read the threat model in `docs/sandboxes.md`.
- **Storage buckets:** S3-compatible storage in an environment, wired to applications on the canvas, private until you publish it.
- **Policies:** a team, or the instance administrator for every team, can forbid public database ports, unlisted registries and git hosts, privileged container options, and public applications without access rules. They hold on every way in. What already runs keeps running.
- **Postgres:** major version upgrades with a preflight and a way back, and PgBouncer connection pooling.
- **Data view:** browse tables and run read-only SQL on Postgres and MySQL. Editing rows is off until the team turns it on.
- **`podkit up`:** deploy the current directory without a git repository. Also new: `run`, `exec`, `shell`, `connect`, `status` and `env set`.
- **Pre-deploy command:** run migrations between the build and the start.
- **Request log:** which requests an application answered, with what status and how fast. Off by default, and query strings are not kept unless you ask.
- **Server containers:** see everything on a host, including what podkit did not make, and prune what nothing uses.
- **Project bundles:** move a project with its data to another podkit, and `podkit export`, `plan` and `apply`.
- **API description:** `GET /api/v1/openapi.json` describes every operation, with a TypeScript client in `sdk/ts`.

### Changed

- Every page of the dashboard is built with [chadcn](https://github.com/podoes/chadcn). Password fields have a show button, and settings pages share one save bar.
- A preview of a pull request from a fork no longer accepts the application's own basic-auth passwords. It gets one of its own, on the Previews page.

### Security

- The AI gateway keys and firewall rules of teams that share a server no longer overwrite each other (#594).
- The import credential and the Hugging Face token could end up in the address bar if you sent their form before the page had finished loading. No form does that now.

### Fixed

- Restoring podkit from a backup taken during a Postgres upgrade could delete the newer data (#593).
- MySQL backups, restores and statistics failed on a server whose host has an AppArmor profile for `mysqld`, which Ubuntu's `mysql-server` package installs. A database made before this release gets the fix when you change its memory limit, CPU limit or public port, which makes its container again.
- Search did not find stacks, and the Ctrl K window dropped external resources.
- Draining a server now names the sandboxes and unmounted volumes that stay.

### Known limits

- A public bucket's domain gets its certificate over HTTP only, so it must be reachable from the internet.
- The control plane backup does not hold the archives of `podkit up`. Run it again after a restore.
- Choosing a sandbox's runtime (`runc` or gVisor's `runsc`) needs Podman 6 on that server. On Podman 5 only the server's default runtime is offered.
- A new Postgres database can show "Running" a few seconds before it accepts connections (#603).

**Full Changelog**: https://github.com/podoes/podkit/compare/v0.2.1...v0.3.0

## v0.2.1

Fixes for v0.2.0. No new features.

### Upgrade notes

- **Update podkit before the agents.** A 0.2.1 agent forwards no logs for an older podkit, because it cannot tell which team a line belongs to. The lines are still stored on the server.
- **Update the agents too.** With an older agent on a server that several teams share, podkit stops forwarding logs from that server. The Logs page names it.
- **Networks of environments you deleted before this release** are no longer removed by podkit. List them with `podman network ls` and remove the ones named `podkit-env-<id>` whose environment is gone with `podman network rm`.
- Back up the control plane database first. This release has one migration.

### Security

- Logs: on a server that several teams share, container logs could be sent to another team's log backend. A line now goes only to the team that owns the resource. Each team also keeps its own retention and size limit (#585).
- A member moved to a lower role kept terminals and log streams that were already open. They now close.
- Two of podkit's own Postgres sessions could run a function that a database user had planted. They now use a fixed search path.
- The agent now limits how much output it keeps from a command it runs in a container.

### Fixed

- **Networks:** two podkit installations that used one agent deleted each other's networks.
- **DNS:** teams that added the same remote server removed each other's DNS provider credentials, so DNS-01 certificates could fail.
- **Failover:** with several teams on one server, a lease covered only one team's applications, so the others could run twice after a failover.
- **Edge:** teams that shared an edge server overwrote each other's routes.
- **Cloudflare Tunnel:** a second team could turn on a tunnel that replaced the first one. podkit now refuses it.

**Full Changelog**: https://github.com/podoes/podkit/compare/v0.2.0...v0.2.1

## v0.2.0

### Highlights

- **New dashboard.** Warm dark design with orange, a sidebar with favourites and folders, and new application pages (#566, #567).
- **Project canvas.** Move nodes and podkit keeps their places. Stage several changes and apply them together, with one redeploy per application. Volumes, domains and external resources are nodes you can wire (#572, #574, #577).
- **Variable references.** A variable can read from a database, a secret provider or an external resource when the application deploys: `${{db.<name>.url}}`, `${{secret.<provider>.<ref>}}`, `${{ext.<name>.<KEY>}}` (#570, #575, #577).
- **Secret providers.** Vault, OpenBao and Infisical (#575).
- **Volumes as resources.** Several applications can mount one volume. New kinds: file, tmpfs, and host folders that the instance administrator registers and grants to teams (#573, #576).
- **Accounts and teams.** Reset a forgotten password by email, remove a team member, revoke members' API tokens, and remove a lost second factor as the instance administrator (#543, #544, #571).

### Upgrade notes

- **Back up the control plane database first.** The upgrade moves each volume's application and path into a new table. An older server does not run on the upgraded database, so going back means restoring the backup. The data in your volumes is not touched.
- **Upgrade the agents too.** Host folders and tmpfs volumes need a 0.2.0 agent.
- **Password reset by email** needs `SMTP_HOST`, `SMTP_FROM` and `PUBLIC_URL`. Without them nothing changes.

### Known limits

- NFS and CIFS shares cannot be mounted directly, because rootless Podman cannot mount them. Mount the share on the server and register that folder as a volume source.
- Infisical has been tested against a fake server only.
- Moving a domain on the canvas to an application with a canary running is untested, and so is moving one on a server that uses podgate.

### What's Changed
* test(e2e): dogfood.tls.letsencrypt shows what Traefik said when no certificate arrives by @chikof in https://github.com/podoes/podkit/pull/526
* chore: --version, RSA import fixture test, DNS test wire fallback (#288) by @chikof in https://github.com/podoes/podkit/pull/529
* feat(verified): prove canary ramp, server health transitions and placement with Verus by @chikof in https://github.com/podoes/podkit/pull/530
* fix(pitr): read on when the archive stalled, purge the archive with the database, refuse a loopback target by @chikof in https://github.com/podoes/podkit/pull/532
* fix(sleep): skip an unreadable podgate event, record sleep before the stop by @chikof in https://github.com/podoes/podkit/pull/533
* chore(deps): ssh-key 0.7, one rsa, stale audit ignores gone (#288) by @chikof in https://github.com/podoes/podkit/pull/531
* fix(core): canary policy snapshot at claim (#427) and lock order audit (#493) by @chikof in https://github.com/podoes/podkit/pull/534
* refactor: one install_ring_provider() in outbound instead of 48 allow(deprecated) installs (#288) by @chikof in https://github.com/podoes/podkit/pull/536
* test(e2e): prove the egress limit and the volume backup in the VM lab by @chikof in https://github.com/podoes/podkit/pull/527
* fix(pitr): a restore to a time can relax its target after the failed server is removed by @chikof in https://github.com/podoes/podkit/pull/538
* fix(proto): a variant from a newer agent no longer fails the whole report by @chikof in https://github.com/podoes/podkit/pull/539
* ci: split the VM lab into three shards by @chikof in https://github.com/podoes/podkit/pull/540
* chore(deps): batch the safe crate updates by @chikof in https://github.com/podoes/podkit/pull/541
* chore(deps): batch the docker image tag updates by @chikof in https://github.com/podoes/podkit/pull/542
* test(e2e): give the lab nodes a 16 GB disk by @chikof in https://github.com/podoes/podkit/pull/550
* feat(members): remove a team member and let an Owner revoke members' API tokens by @chikof in https://github.com/podoes/podkit/pull/543
* feat(auth): change a password and reset a forgotten one by email by @chikof in https://github.com/podoes/podkit/pull/544
* feat(ui): dashboard redesign, warm dark with orange by @chikof in https://github.com/podoes/podkit/pull/566
* feat(ui): match the dashboard to its design by @chikof in https://github.com/podoes/podkit/pull/567
* docs(design): runtime seam, capability report and OCI runtime class by @chikof in https://github.com/podoes/podkit/pull/569
* fix: lent-server volume backups, open streams after access ends, lost second factors by @chikof in https://github.com/podoes/podkit/pull/571
* feat(variables): database references that resolve at deploy by @chikof in https://github.com/podoes/podkit/pull/570
* feat(secrets): secret providers for Vault, OpenBao and Infisical by @chikof in https://github.com/podoes/podkit/pull/575
* feat(canvas): stage several changes and apply them together by @chikof in https://github.com/podoes/podkit/pull/572
* feat(volumes): volumes as resources that applications mount by @chikof in https://github.com/podoes/podkit/pull/573
* feat(canvas): saved node positions and Tidy by @chikof in https://github.com/podoes/podkit/pull/574
* feat(volumes): registered host folders and tmpfs by @chikof in https://github.com/podoes/podkit/pull/576
* feat(canvas): volumes, domains and external resources as nodes by @chikof in https://github.com/podoes/podkit/pull/577
* chore(release): 0.2.0 by @chikof in https://github.com/podoes/podkit/pull/578


**Full Changelog**: https://github.com/podoes/podkit/compare/v0.1.12...v0.2.0
