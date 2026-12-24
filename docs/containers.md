# Containers on a server

A server's **Containers** tab lists every container on its host: what podkit runs, and what
it did not make. Images and volumes that nothing uses can be previewed and pruned there.

## Who sees it

The page shows the whole host, so it is stricter than the rest of a server's pages.

- The team must **own** the server. A server lent to a team does not show it.
- On the `local` server, which is the same machine for every team, only the **instance
  administrator**, signed in (not with an API token), sees it.
- The permission is **Host containers**. Owner and Admin have it; Developer, Member and Viewer
  do not. *View* lists, reads logs and inspects; *Change* starts, stops and restarts; *Delete*
  removes and prunes.
- A terminal additionally follows the [terminal's](api.md) own rules: **Open terminals**, and
  for a token the `root` scope.

An agent older than this feature is named in a message asking to update `podkit-agent`.

## Which containers podkit manages

Managed containers are listed read-only and link to their application, database, model or
stack. The agent decides, and refuses to inspect, read, open or change them whatever it is
asked. A container is managed when any of these holds:

- its name starts with `podkit` or `systemd-podkit` (applications, replicas, canaries,
  previews, databases, poolers, upgrade and drill helpers, models, stacks, cron and pre-deploy
  runs, proxies, the tunnel, tailnet sidecars, the gateway, sandboxes, probes, build and scan
  helpers, and podkit's own server and database);
- it has a `podkit.` or `podgate.` label, or a compose project or systemd unit label whose
  value starts with `podkit`;
- its image's name starts with `podkit`, or is published under `podoes/`;
- it mounts a podkit volume or anything inside the agent's data directory;
- it is the agent's own container.

So a container of yours whose name starts with `podkit` counts as managed.

Another team's managed container on your server shows without its names and image, except to
the instance administrator.

## Unmanaged containers

podkit's limits, policies and backups do not apply to them. You can read their log, inspect
them, open a terminal, and start, stop, restart or remove them.

- Environment values, the command line, healthcheck and label values are hidden, since any of
  them can hold a password. **Show values** needs *View environment variables* (a token also
  needs `read:sensitive`) and is recorded in the audit log.
- **Remove** keeps the container's volumes, anonymous ones too. They then show as unused.

The agent only reads the Podman of its own user. The page names that user; containers of
other users, root's included, are not listed.

## Pruning

**Preview prune** lists what would go and its size; confirming removes exactly those, each
checked again for still being unused. It never lists:

- an image any container uses, stopped ones included;
- an image podkit built or publishes, or one a deployment, application or stack service names,
  which a rollback or redeploy may need;
- a volume any container mounts;
- a volume of podkit's: a `podkit` name or label, `model-files-*`, `ts-app-*-state`, or a
  compose volume `<project>_podkit*`.

A volume nothing mounts may still hold data you want: read the names. Image sizes include
layers shared with other images, so less may be freed. The audit log lists what was removed.

## API

Under `/api/v1/teams/{team}/servers/{server}/host`. A container is named by its full 64-digit
id.

| Method | Path | |
|---|---|---|
| GET | `/containers` | every container |
| GET | `/containers/{id}?reveal=` | inspect an unmanaged one |
| GET | `/containers/{id}/logs?tail=&follow=` | its log, as server-sent events |
| POST | `/containers/{id}/start`, `/stop`, `/restart` | token scope `deploy` |
| DELETE | `/containers/{id}` | remove; token scope `delete` |
| GET | `/reclaimable` | what a prune would remove |
| POST | `/prune` | `{"images": [...], "volumes": [...]}` from the preview; token scope `delete` |
