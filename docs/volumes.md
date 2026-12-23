# Volumes

A volume keeps files outside an application's container. It belongs to an environment, and
applications of that environment mount it.

## Kinds

- **Data volume.** A Podman volume on one server. An application that runs on the same server can
  mount it, read and write or read only.
- **File volume.** A text such as `nginx.conf` or a `.env` file, at most 256 KiB of UTF-8, stored
  encrypted and mounted read only. It has no server, so applications on different servers share it.

Paths of the host cannot be mounted. Stacks, templates, databases and models keep their own volumes.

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

Creating and deleting a volume need `create volume` and `delete volume`. Attaching and detaching
need `update application` and `read volume`. The audit log records `volume.create`,
`volume.update` (which fields changed, never the content), `volume.attach`, `volume.detach` and
`volume.delete`.

The API is described in [api.md](api.md#volumes).
