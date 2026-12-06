# Moving from CapRover

podkit reads your CapRover through its API and turns what it finds into a `podkit.toml`, a report and a plan. Nothing is made until you apply. See [importers.md](../importers.md) for what every importer does the same way, and for the parity score.

## 1. Export from CapRover

There is no export file. podkit logs in with the dashboard password:

1. Note the address of the CapRover dashboard, `https://captain.root.example.com`. It must be reachable from the podkit server. Private network addresses need the *private addresses* setting in **Settings → Registration**; loopback never works.
2. Have the dashboard password ready.

podkit makes a session token with the password, uses it for that one read, and keeps neither. The login is the only request that is not a `GET`, and it changes nothing.

## 2. Run the import

- **Dashboard:** **Settings → Import**, pick CapRover, enter the address and the password, *Read and plan*. Read the parity table, the report and the plan, then *Apply*.
- **CLI:**

  ```sh
  export PODKIT_URL=http://127.0.0.1:8080 PODKIT_TOKEN=pk_… PODKIT_TEAM=<team id>
  export IMPORT_TOKEN=<the CapRover password>
  podkit import caprover --url https://captain.root.example.com           # plan only
  podkit import caprover --url https://captain.root.example.com --apply   # make it
  ```

Everything lands on one podkit server (`--server NAME`, or the team's only server). Add `--deploy` to deploy what was made.

## 3. What maps

| CapRover | podkit |
|---|---|
| Project | Project, with one `production` environment; apps without a project go to a project named `CapRover` |
| App deployed from git (`appPushWebhook`) | Application that builds the Dockerfile at the repository root; the git password becomes `git_token` for an https repository |
| App deployed from an external image | Application with that image |
| Custom domains | Custom domains |
| Container HTTP port | The application's port |
| Environment variables | Secrets, as `${secret:NAME}` placeholders |
| Persistent directories (named volumes) | Volume at the same mount path |

CapRover has no database type of its own, so there are no managed databases in the import. A database run as a CapRover one-click app arrives as an application with its image; move it to a podkit managed database by hand if podkit offers the engine.

## 4. What does not map, and what to do

The report lists each of these by name when it applies. The same words appear in the parity table as **Not supported** (a setting that was dropped) or **Left out** (a whole object that was not imported).

| CapRover | What happens | By hand |
|---|---|---|
| App deployed from uploaded source, the CLI or a tarball | Left out: the image it built is only in CapRover's own registry | Deploy it from git or an image first, then import again |
| `captain-definition` file | Not read; the Dockerfile at the repository root is built (*check*) | Set `dockerfile` if it is elsewhere |
| Published ports | Not supported | None; podkit routes by domain |
| Instance count above 1 | Not supported | Set replicas on the application |
| Custom nginx configuration, pre-deploy function, service update override, redirect domain | Not supported | Add redirects and headers as access rules |
| HTTP basic auth | Not supported | Add an access rule |
| Attached networks | Not supported | Add them under Networks |
| App deploy token | Not supported | Use a podkit deploy webhook |
| Bind mounts | Not supported | Use a named volume |
| App not exposed as a web app | Gets its own subdomain anyway (*check*) | Remove the domain if it must stay private |
| An SSH repository with a password | The password is not used (*check*) | Add an SSH key to podkit's SSH keys and name it in `deploy_key` |

An object with a *check* note was imported; the note says what to look at before the first deploy.

## 5. Move the data

podkit makes the volume. It does not copy what is in it. The app's **App Configs** lists each persistent directory with the Docker volume behind it (`docker volume ls` shows them too). Archive the volume, then unpack it into the podkit one (`podkit-vol-<id>`, shown on the application's volumes tab). Stop the application first:

```sh
docker run --rm -v <caprover volume>:/data -v "$PWD":/out alpine tar -C /data -cf /out/vol.tar .
podman run --rm -v podkit-vol-<id>:/data -v "$PWD":/in:ro alpine tar -C /data -xf /in/vol.tar
```

Run the second command on the podkit server, as the user podkit runs as.

A database run as a CapRover app: dump it with the engine's own tool (`pg_dump`, `mysqldump`, `mongodump`) inside its container, and restore it into the podkit database.

## 6. After the import

Point DNS at the podkit server, deploy, and keep CapRover running until each application answers.
