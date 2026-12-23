# Moving from Dokploy

podkit reads your Dokploy through its API and turns what it finds into a `podkit.toml`, a report and a plan. Nothing is made until you apply. See [importers.md](../importers.md) for what every importer does the same way, and for the parity score.

## 1. Export from Dokploy

There is no export file. podkit needs a way in:

1. In Dokploy, open **Settings → Profile → API/CLI** and generate an API key.
2. Note the address of the Dokploy dashboard, `https://dokploy.example.com`. It must be reachable from the podkit server. Private network addresses need the *private addresses* setting in **Settings → Registration**; loopback never works.

The key is sent as `x-api-key` for that one read and is never stored. Delete it afterwards.

## 2. Run the import

- **Dashboard:** **Settings → Import**, pick Dokploy, enter the address and the key, *Read and plan*. Read the parity table, the report and the plan, then *Apply*.
- **CLI:**

  ```sh
  export PODKIT_URL=http://127.0.0.1:8080 PODKIT_TOKEN=pk_… PODKIT_TEAM=<team id>
  export IMPORT_TOKEN=<the Dokploy API key>
  podkit import dokploy --url https://dokploy.example.com           # plan only
  podkit import dokploy --url https://dokploy.example.com --apply   # make it
  ```

Everything lands on one podkit server (`--server NAME`, or the team's only server), whichever Dokploy server it ran on. Add `--deploy` to deploy what was made.

## 3. What maps

| Dokploy | podkit |
|---|---|
| Project, environment | Project, environment |
| Application from GitHub, GitLab, Bitbucket or a git URL | Application with that repository and branch (Dockerfile, Nixpacks, Railpack, static) |
| Application from a Docker image | Application with that image; registry username and password become secrets |
| Compose application with a stored compose file | Stack |
| PostgreSQL, MySQL, MongoDB, Redis | Managed database; the external port if there was one |
| Domains | Custom domains, by hostname; the first port is the application's port |
| Environment (`KEY=value` lines) | Secrets, as `${secret:NAME}` placeholders |
| Volume mounts | Volume at the same mount path |
| File mounts | File volume with that text, mounted read only at the same path; the text becomes a secret |
| Memory and CPU limits | Memory and CPU limits |

## 4. What does not map, and what to do

The report lists each of these by name when it applies. The same words appear in the parity table as **Not supported** (a setting that was dropped) or **Left out** (a whole object that was not imported).

| Dokploy | What happens | By hand |
|---|---|---|
| Application from Gitea or an uploaded archive (`drop`) | Left out | Add the repository or the image by hand |
| Compose application from a repository | Left out: Dokploy stores no compose file for it | Add the compose file by hand |
| libSQL and MariaDB databases | Left out | Run it as a stack or an image application |
| Custom start command and arguments | Not supported | Put it in the image or the Dockerfile |
| Build path and Docker context other than the repository root; build arguments and secrets; Dockerfile build stage; publish directory (except for static sites) | Not supported | Set them in the Dockerfile |
| Secret provider references (`${{vault.<name>.<ref>}}`) | Rewritten to `${{secret.<name>.<ref>}}` | Create each provider under Settings, Secret providers and assign it: Dokploy does not export its credentials |
| Redirects, basic auth | Not supported | Add redirect and access rules in podkit |
| Domains with a path | Routed by hostname only | Use path routing |
| Custom certificate resolvers, entrypoints and domain middlewares | Not supported | None; podkit manages certificates |
| Domains for more than one container port | Only the first port is kept | Add the others as separate applications |
| Published ports | Not supported | Use a managed database's public port, or a stack |
| Preview deployments | Not supported | Turn on previews in podkit |
| Auto deploy | Not supported | Add a webhook or connect the git provider |
| Replicas, Docker Swarm service settings | Not supported | Set replicas on the application |
| Bind mounts | Not supported | Use a named volume, or put the file in the image |
| Variable lines that cannot be read | Left out | Add them by hand |
| Randomized names and isolated deployments (compose) | Not supported | None |
| Private GitHub, GitLab, Bitbucket repositories | Cloned over https (*check*) | Connect a git provider in podkit; for a git URL with an SSH key, add the key to podkit's SSH keys and name it in `deploy_key` |
| A database's custom environment and start command | Not supported | Apply them again in podkit |
| Dokploy servers, Swarm stacks | Everything goes to the podkit server you chose (*check*) | Move applications later with a server move |

An object with a *check* note was imported; the note says what to look at before the first deploy.

## 5. Move the data

podkit makes the database and the volume. It does not copy what is in them.

**Databases.** podkit generates new credentials. Dump on Dokploy, restore into the podkit database:

```sh
# on the Dokploy host
docker exec $(docker ps -qf name=<service name>) pg_dump -Fc -U <user> <db> > db.dump
# against the new database (its connection details are on its page in podkit)
pg_restore --no-owner -h <host> -p <port> -U <user> -d <db> db.dump
```

Use `mysqldump` and `mysql`, `mongodump` and `mongorestore`, or `redis-cli --rdb` for the others. Then change each application's database variable to the new connection string.

**Volumes.** Archive the Dokploy volume, then unpack it into the podkit one (`podkit-vol-<id>`, shown on the application's volumes tab). Stop the application first:

```sh
docker run --rm -v <dokploy volume>:/data -v "$PWD":/out alpine tar -C /data -cf /out/vol.tar .
podman run --rm -v podkit-vol-<id>:/data -v "$PWD":/in:ro alpine tar -C /data -xf /in/vol.tar
```

Run the second command on the podkit server, as the user podkit runs as.

## 6. After the import

Point DNS at the podkit server, deploy, and keep Dokploy running until each application answers.
