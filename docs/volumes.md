# Volumes

A volume keeps files outside an application's container. It belongs to an environment, and
applications of that environment mount it.

## Kinds

- **Data volume.** A Podman volume on one server. An application that runs on the same server can
  mount it, read and write or read only.
- **File volume.** A text such as `nginx.conf` or a `.env` file, at most 256 KiB of UTF-8, stored
  encrypted and mounted read only. It has no server, so applications on different servers share it.
- **Folder of a volume source.** A folder inside a host path the instance administrator registered
  and granted to your team. See [Volume sources](#volume-sources).
- **tmpfs.** Memory with a size cap (1 MB to 64 GB), gone when the container stops. It counts
  against the application's memory limit. Any team may use it.

Teams never type a path of the host. Stacks, templates, databases and models keep their own volumes,
and cannot mount a volume source or a tmpfs volume.

## Make and mount one

- **A volume of an application's own.** On the application's **Volumes** tab, choose **Add a
  volume** and type a path. It is mounted from the next deploy.
- **A volume on its own.** `POST …/volumes` makes one, and a data volume's page makes a file volume.
  A standalone volume stays when the applications that mounted it are deleted.
- **Attach.** On the Volumes tab, **Attach an existing volume**, or **Attach to an app** on the
  volume's page. A running application is redeployed: with a data volume that means a short
  downtime.

Two applications that write one data volume can corrupt it. Mount it read only where an application
only reads. podkit does not lock.

Volumes are also nodes of the [project canvas](ui.md#volumes-on-the-project-canvas), where
you make and mount them by dragging.

## Volume sources

The instance administrator registers sources under **Settings, Volume sources**, or
`/api/v1/instance/volume-sources` with a signed-in session. A source is a folder of one server:

| Setting | Meaning |
|---|---|
| Server and root | An absolute folder other than `/`, which must exist. No part of it may be a symlink. |
| A folder per team (default) | A volume is `<root>/team-<id>/<subpath>`, so two teams never see each other. |
| The whole root | A volume is `<root>/<subpath>`, for a directory that exists, such as a media library. Read only unless you allow writing. |
| Relabel | `none` (default) or `shared`, which mounts with `:z` for SELinux and relabels the folder. |

The server, root and kind of a source cannot change: register another one. **Test** asks the agent
whether its user can read the root. A source nobody is granted is usable by nobody. A grant cannot
be revoked, and a source cannot be deleted, while volumes use it.

A team then makes a volume with **New volume** on the environment page or the project canvas, picking the source and a
subpath (at most 255 bytes, no `..`, no `:`). A writable source needs a subpath. The application
must run on the source's server.

- **Ownership.** podkit creates a missing folder for a writable mount as the agent's user, mode
  `0755`, and never changes the owner of anything. With rootless Podman the container's root is that
  user. A container that runs as another user cannot write there unless you prepare the folder.
- **Data.** Deleting the volume, the application or the team never deletes the folder or its files.
- **Backups** are yours: podkit offers none for these folders.
- **Disk quota** does not count these folders or tmpfs.
- **Moving and failover.** A folder is on one server, so it blocks both. A tmpfs blocks neither.
- **Cloning** an environment gives a writable folder a new, empty neighbour (`uploads-<id>`). A
  read-only folder is mounted by the clone as it is.
- **Infrastructure as code** and Quadlet export leave sources and tmpfs out.
- **Older agents** are refused with their version: update `podkit-agent` first.

### What podkit refuses, and what it cannot

The agent reaches every folder from `/` without following a symlink. Podman resolves the path again
at every container start, so a folder stays what was checked only while no container can change a
part of its path. The agent therefore refuses to mount a folder inside one that another container on
the server can write to, or to mount writable around another container's folder. Containers count
until they are gone: after detaching a volume, redeploy the application. Use folders beside each
other, such as `web` and `worker`, not `web` and `web/cache`.

This does not cover writers the agent cannot see: users and processes of the host, and other
machines when the root is itself a shared file system. One of them can replace a folder with a
symlink before a container starts, and Podman follows it. Register only roots that nothing but
podkit's containers writes to, or grant such a source only to teams you trust with the host. Keep
the agent's data directory and Podman's storage out of every root.

### Network shares

podkit does not mount NFS or CIFS itself. Rootless Podman creates such a `local` volume but cannot
mount it (`mount: …: permission denied`), because the kernel does not let an unprivileged user
mount a network file system. To offer a share, mount it on the server as root (for example in
`/etc/fstab`) and register the mount point as a source. The caveat about shared file systems above
applies.

## Edit a file volume

Saving new content never redeploys by itself. The next deploy of each application writes it, or use
**Save and redeploy**. Reading the content needs `update volume` (and `read:sensitive` for an API token), because it may hold secrets; with
`read volume` you see its name, size and who mounts it.

## Detach and delete

- **Detach** keeps the volume and its data.
- On an application's Volumes tab, removing a volume that was added there and that nothing else
  mounts deletes it with its data. Stop the application first.
- **Delete** on the volume's page is refused while any application mounts it. A data volume is
  removed from its server first, so a server that does not answer refuses the delete.
- Deleting an application deletes its own volumes. One that another application also mounts stays
  and becomes standalone; the answer lists it in `kept_volumes`.

## With the rest of podkit

- **Replicas and canary** rollouts count data volumes: see [canary](canary.md). A file volume does
  not prevent them.
- **Failover** is blocked by a data volume, not by a file volume.
- **Moving** an application takes the data volumes only it mounts. A shared one refuses the move and
  names the other application.
- **Backups** are per data volume. "Stop during backup" and a restore stop every application that
  mounts it, and no deploy of them runs meanwhile.
- **Cloning** an environment clones its volumes and mounts. A data volume starts empty unless you
  copy data.
- **Scheduled tasks** that run in their own container mount an application's data volumes, not its
  file volumes.

## Permissions and audit

Volume sources belong to the instance administrator and are audited as `volume_source.create`,
`volume_source.update`, `volume_source.delete`, `volume_source.grant` and `volume_source.revoke`.
Creating a volume records the source's name.

Creating and deleting a volume need `create volume` and `delete volume`. Attaching and detaching
need `update application` and `read volume`. The audit log records `volume.create`,
`volume.update` (which fields changed, never the content), `volume.attach`, `volume.detach` and
`volume.delete`.

The API is described in [api.md](api.md#volumes).
