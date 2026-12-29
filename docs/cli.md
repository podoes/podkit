# Command line

`podkit` is a small binary (the `cli` crate) that works over the [JSON API](api.md) with an API token. It can log in, list applications, deploy and follow the build, roll back, print logs, run commands with an application's variables or inside its containers, set variables and drive [sandboxes](sandboxes.md). It also serves [MCP over stdio](mcp.md) (`podkit mcp`) and runs the [importers](importers.md) (`podkit import`).

```sh
cargo install --path cli          # or: cargo build -p cli --release, then target/release/podkit
```

## Log in

Make an API token in **Settings → API tokens** (or [with the API](api.md#api-tokens)) with the scopes the commands need:

| Command | Scope |
|---|---|
| `whoami`, `apps`, `deployments`, `logs`, `env pull` | `read` |
| `deploy`, `rollback` | `read`, `deploy` |
| `env push` | `read`, `write` (and `delete` for `--prune`) |
| `status`, `env ls` | `read` |
| `env set`, `env unset` | `read`, `write` (`delete` for `unset`; `read:sensitive` for a value that refers to a secret) |
| `run` | `read:sensitive` |
| `exec`, `shell`, `connect` | `read`, `exec` |
| `sandbox` | `sandbox` |

```sh
printf %s "$TOKEN" | podkit login --url https://podkit.example.com
podkit whoami
```

`login` checks the token (`GET /api/v1/me`) and saves the address, the token and a default team in `~/.config/podkit/config.json` (`$XDG_CONFIG_HOME/podkit`, `%APPDATA%\podkit` on Windows, or `$PODKIT_CONFIG`). The file is written with mode 0600 in a 0700 directory, and a file others can read is reported. Without `--token` the token is read from stdin (typed at a prompt without echo, or piped), so it stays out of your shell history. `--team` and `--project` save defaults. `podkit logout` deletes the file; the token keeps working until you revoke it.

The environment wins over the file, which suits CI:

| Variable | Meaning |
|---|---|
| `PODKIT_URL` | podkit's address (default `http://127.0.0.1:8080`) |
| `PODKIT_TOKEN` | the API token, `pk_…` |
| `PODKIT_TEAM`, `PODKIT_PROJECT` | default team and project, slug or id |
| `PODKIT_CONFIG` | the config file |

`--team` and `--project` on a command win over both.

## Picking an application

`<app>` is an application's slug or id. The team is `--team`, `PODKIT_TEAM`, the saved one, or your only team. Without a project the application is looked for in every project you can see and must be in exactly one; otherwise the error lists the projects and asks for `--project`.

## Commands

```sh
podkit apps [--project chiko-web] [--json]        # applications of one project, or of all
podkit deployments web [--limit 20] [--json]      # newest first, with the health gate's verdict
podkit deploy web --wait                          # deploy and follow the build log
podkit deploy web --wait --settle 5m              # ... then watch for an automatic rollback
podkit rollback web [--to 1234] [--wait]          # put the previous good image back
podkit logs web -f [-n 500]                       # the running container's output
podkit env pull web [.env.web] [--force]
podkit env push web .env.web [--yes] [--prune] [--dry-run]
podkit env ls web [--json]                        # names, never values
podkit env set web KEY=value                      # or KEY / KEY=- to read stdin
podkit env unset web KEY
podkit status [--project chiko-web] [--json]      # apps, deployments, health, servers, databases
podkit run web -- npm run migrate                 # here, with web's variables
podkit exec web -- ls -l /app                     # in web's container
podkit shell web
podkit connect pg                                 # psql, mysql, redis-cli or mongosh
podkit sandbox create --template python
podkit completion bash|zsh|fish
```

```sh
podkit up [app] [--project chiko-web] [--wait]   # send this directory and deploy it
```

### up

`up` deploys a directory with no git repository. It packs the directory as a `tar.gz`, sends it (`POST …/applications/{id}/uploads`), and the server builds it like any other source: the health gate, rollback, the image scan and the pre-deploy command work the same. The first time it creates the application (named after the directory unless you give a name): `--project` picks the project, `--server`, `--port` (default 3000) and `--build` (default: `dockerfile` when there is a Dockerfile, else `nixpacks`) set it up. It says how many files and bytes it sends.

- `.gitignore` files (nested, with `!` negations) and `.dockerignore` or `.containerignore` are honoured. `.git` and `.env` files are not sent unless you pass `--include-git` or `--include-env`. Set secrets with `podkit env set`.
- A token needs `deploy` to upload. Creating the application needs what creating any application needs.
- An uploaded application has no webhook, no auto-deploy, no auto-update and no previews.
- The archive is at most 200 MB compressed (an instance administrator changes this under Settings → Registration → Uploads), unpacks to at most 1 GB and holds at most 100,000 files. A link that leads out of the directory, an absolute or `..` path, a device or a setuid file makes the build fail.
- A team may upload 30 times an hour, two at once. Uploaded bytes count against the disk quota and builds against the build minutes.
- There is no git host to check, so `allowed_git_hosts` does not apply to uploads.

#### Where the archive is kept

podkit keeps the archive in its data directory (`DATA_DIR/uploads`), for the last 5 deployments of the application. A redeploy, a rebuild on a build server, a server move and a failover read it from there; a rollback runs the kept image and needs no archive. The control plane never unpacks it: the agent that builds it does.

The control-plane backup does not include the archives. After restoring one, run `podkit up` again before a redeploy.

A project bundle and a `podkit.toml` export carry an uploaded application (`upload = true`) but not its code: run `podkit up` for it after the import.

### deploy --wait

`deploy` queues a deploy of the application's configured branch or image (`POST …/deployments`); the API has no per-deploy ref or commit, so change the branch in the application's settings to deploy another one. With `--wait` it follows the build log over SSE (`GET …/deployments/{id}/build-logs`), then asks for the deployment's status:

- `running` (and the health gate, if any, says `healthy`): exit 0.
- `failed`, `cancelled`, `crashed`, or the gate kept the old container (`unhealthy`): exit 3, with the error and the gate's reason.
- still going after `--timeout` (default 30m): exit 1. The deploy itself goes on.

The health gate can also roll a release back minutes after it went live. `--settle 5m` keeps watching that long after `running` and exits 3 if the gate rolls it back. With `--json` the build output goes to stderr and the final deployment to stdout.

### rollback

`POST …/deployments/{id}/rollback` redeploys an earlier image without a rebuild. Without `--to` it picks what the health gate would: the newest deployment before the running one that is `stopped`, kept its image, and was not found `unhealthy` or `rolled_back`.

### env pull and push

Variable values are **write-only** in podkit: no response ever carries one, whatever the token. So `env pull` writes the names with empty values (`KEY=`) under a comment saying so, with mode 0600, and refuses to overwrite a file without `--force` (`-` writes to stdout).

`env push` parses the file the way the server does (comments, `export `, quotes), refuses a file with lines the server would skip, and prints what changes, by name only:

```
web (chiko-web):
  + NEW_FLAG
  ~ DATABASE_URL
    SECRET (empty in the file, kept; --allow-empty clears it)
    OLD_KEY (not in the file, kept)
1 to add, 1 to set (values are write-only, so unchanged ones are set again), 0 to delete
Push these changes to web? [y/N]
```

It then sends the variables in one request to `POST …/env-vars/bulk` (one transaction per 500 variables). A variable the application has and the file leaves empty is skipped unless `--allow-empty`, so a pulled file pushed back blanks nothing. `--prune` deletes the application's variables that are not in the file. `--yes` skips the question; without a terminal it is required. Changes take effect on the next deploy.

### run

`run` asks for the resolved variables ([`GET …/env-vars/resolved`](api.md#resolved-variables)) and starts the command with them added to your environment. It takes the command's place, so the exit status and signals are the command's. Database references hold the database's internal host, which only containers on its server can reach. Variables that read a [secret provider](secrets.md) are resolved only by a deploy: they are left out, with a warning naming them.

The token needs `read:sensitive`, and you need `update env_var` (and what writing each reference takes). Otherwise nothing is run and no value is received. Each call is in the audit log as `env.reveal`.

### exec, shell and connect

They use the dashboard terminal's WebSocket, so the same things hold: the `terminal` permission, the audit trail (`terminal.start` and `terminal.end`, naming the token), the team's transcript option and the 15 minute idle limit (a silent command is closed too). The token needs the `exec` scope, which `write` does not include.

`<target>` is an application or database by slug, name or id, or `<stack>/<service>`; `app:<name>` and `db:<name>` settle a name both have. `exec` runs exactly the arguments after `--`, with no shell: say `-- sh -c '…'` for one. With a terminal on stdin and stdout the command gets a TTY, resized with your window; otherwise stdin is passed on, stdout and stderr stay apart, and podkit exits with the command's status. Interactive use needs Linux or macOS. Without a TTY, a command keeps running if you interrupt podkit.

`connect` starts the engine's client in the database's own container, which reads the password from its environment: it is on no command line, here or there, and in no audit row. `mongosh` signs in from inside the shell for the same reason.

### sandbox

```sh
podkit sandbox create --template python [--network open] [--memory 1024] [--lifetime 2h]
podkit sandbox ls
podkit sandbox exec <name> -- python3 -c 'print(1)'
podkit sandbox cp main.py <name>:/tmp/main.py     # and back; - is stdin or stdout
podkit sandbox kill <name>
```

See [Sandboxes](sandboxes.md) for what they are. `exec` waits for the command and then prints its output (at most 1 MB a stream); it exits with the command's status, `124` when `--timeout` (default 60s, at most 10m) stopped it. `cp` moves one file of at most 10 MB.

## Exit status

| Status | Meaning |
|---|---|
| 0 | done |
| 1 | failed: podkit unreachable or refused (the message names the status and the fix), or `--wait` timed out |
| 2 | usage or configuration mistake: unknown option, no token, unknown team, project or application |
| 3 | the deploy or rollback failed, was cancelled, or the health gate kept or rolled it back |

`run`, `exec`, `shell`, `connect` and `sandbox exec` exit with the status of the command they ran (`127` when `run` cannot start it, 128 plus the signal when a terminal session is ended by one).

## GitHub Actions

`.github/actions/deploy` is a composite action that builds the CLI from this repository (or downloads a binary you point it at) and runs `podkit deploy --wait`:

```yaml
- uses: chikof/podkit/.github/actions/deploy@main
  with:
    url: https://podkit.example.com
    token: ${{ secrets.PODKIT_TOKEN }}   # scopes read and deploy, ideally one project
    app: web
    project: chiko-web
    settle: 2m
```

Inputs: `url`, `token`, `app` (required), `team`, `project`, `settle`, `timeout`, and `cli-url`, a prebuilt Linux binary to download instead of building the CLI from the action's own checkout (which needs a Rust toolchain on the runner, as GitHub's Ubuntu images have). The token reaches the CLI through `PODKIT_TOKEN`, never the command line. The step fails when the deploy does; the output `deployment` holds the final deployment as JSON.

A line for a test.
