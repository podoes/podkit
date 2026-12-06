# Moving from Coolify (v4)

podkit reads your Coolify through its API and turns what it finds into a `podkit.toml`, a report and a plan. Nothing is made until you apply. See [importers.md](../importers.md) for what every importer does the same way, and for the parity score.

## 1. Export from Coolify

There is no export file. podkit needs a way in:

1. In Coolify, turn on the API under **Settings → Advanced → API Access**.
2. Make a token under **Keys & Tokens → API tokens** with the abilities `read` and `read:sensitive`. Without `read:sensitive` Coolify hides the values of variables, and the report lists them as left out.
3. Note the address of the Coolify dashboard, `https://coolify.example.com`. It must be reachable from the podkit server. Private network addresses need the *private addresses* setting in **Settings → Registration**; loopback never works.

The token is used for that one read and is never stored. Revoke it afterwards.

## 2. Run the import

- **Dashboard:** **Settings → Import**, pick Coolify, enter the address and the token, *Read and plan*. Read the parity table, the report and the plan, then *Apply*.
- **CLI:**

  ```sh
  export PODKIT_URL=http://127.0.0.1:8080 PODKIT_TOKEN=pk_… PODKIT_TEAM=<team id>
  export IMPORT_TOKEN=<the Coolify token>
  podkit import coolify --url https://coolify.example.com           # plan only
  podkit import coolify --url https://coolify.example.com --apply   # make it
  ```

Everything lands on one podkit server (`--server NAME`, or the team's only server). Add `--deploy` to deploy what was made.

## 3. What maps

| Coolify | podkit |
|---|---|
| Project, environment | Project, environment |
| Application from git (Dockerfile, Nixpacks, static) | Application with the same build; branch, port, memory and CPU limits |
| Application from a Docker image | Application with that image and tag |
| Docker Compose application | Stack with the compose file Coolify stored |
| One-click service | Stack with its compose file |
| PostgreSQL, MySQL, MongoDB, Redis | Managed database; the public port if it was public |
| Domains (`fqdn`) | Custom domains, by hostname |
| Variables | Secrets, as `${secret:NAME}` placeholders |
| Persistent storage (named volume) | Volume at the same mount path |
| Scheduled tasks | Scheduled tasks that run in the application |

## 4. What does not map, and what to do

The report lists each of these by name when it applies. The same words appear in the parity table as **Not supported** (a setting that was dropped) or **Left out** (a whole object that was not imported).

| Coolify | What happens | By hand |
|---|---|---|
| Build packs other than Dockerfile, Nixpacks, static, image, compose | Built with Nixpacks (*check*) | Look at the first build |
| Install, build, start, pre- and post-deployment commands; Docker run options; watch paths; Dockerfile target; base and publish directory | Not supported | Move them into the Dockerfile, or set the build command there |
| Custom labels, custom nginx configuration, network aliases, host port mappings | Not supported | None; podkit routes by domain |
| HTTP basic auth, custom health check | Not supported | Add an access rule; set the health check on the application |
| Preview deployments and preview variables | Not supported | Turn on previews in podkit |
| Auto deploy on push | Not supported | Add a webhook or connect the git provider |
| Replicas | Not supported | Set replicas on the application |
| Domains with a path | Routed by hostname only | Use path routing |
| Bind mounts and file mounts | Not supported | Use a named volume, or put the file in the image |
| A variable that is locked or hidden, or whose name is not valid | Left out | Add it by hand |
| Build-time variables | Set at runtime too (*check*) | podkit has one set of variables |
| Private repositories | Cloned with a deploy key or token (*check*) | Add the SSH key to podkit's SSH keys and name it in `deploy_key`, or set `git_token`; the token is not readable through Coolify's API |
| Scheduled tasks on a non-cron schedule | Left out | Add the task with a five-field cron schedule |
| MariaDB, ClickHouse, Dragonfly, KeyDB | Left out | Run it as a stack or an image application |
| Database custom configuration, init scripts, SSL | Not supported | Apply them again in podkit |
| Magic variables in services (`SERVICE_FQDN_*`, `SERVICE_PASSWORD_*`) | Not made (*check*) | Set them as variables of the stack |
| Domains of a one-click service | Not imported | Add them to the stack |
| Apps whose environment this token cannot read | Left out | Give the token access and run again |

An object with a *check* note was imported; the note says what to look at before the first deploy.

## 5. Move the data

podkit makes the database and the volume. It does not copy what is in them.

**Databases.** podkit generates new credentials. Dump on Coolify, restore into the podkit database:

```sh
# on the Coolify host
docker exec <database container> pg_dump -Fc -U <user> <db> > db.dump
# against the new database (its connection details are on its page in podkit)
pg_restore --no-owner -h <host> -p <port> -U <user> -d <db> db.dump
```

Use `mysqldump` and `mysql`, `mongodump` and `mongorestore`, or `redis-cli --rdb` for the others. Then change each application's database variable to the new connection string.

**Volumes.** Archive the Coolify volume, then unpack it into the podkit one (`podkit-vol-<id>`, shown on the application's volumes tab). Stop the application first:

```sh
docker run --rm -v <coolify volume>:/data -v "$PWD":/out alpine tar -C /data -cf /out/vol.tar .
podman run --rm -v podkit-vol-<id>:/data -v "$PWD":/in:ro alpine tar -C /data -xf /in/vol.tar
```

Run the second command on the podkit server, as the user podkit runs as.

## 6. After the import

Point DNS at the podkit server, deploy, and keep Coolify running until each application answers. Domains stay with Coolify until you move their DNS.
