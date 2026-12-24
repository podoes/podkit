# Sandboxes

A sandbox is a short-lived container for code nobody has reviewed, such as the code an AI agent writes. You start it, run commands in it, move files in and out, and it disappears. It belongs to a team, not to a project, so deleting a project never stops one.

Sandboxes are made from the dashboard (**Sandboxes**), the JSON API, [MCP](mcp.md) and the command line ([`podkit sandbox`](cli.md#sandbox)). Read [the threat model](#threat-model) before you run hostile code in one: podkit does not yet claim isolation against hostile code for any runtime class.

## Requirements

- An agent of this release on the server. An older one is refused, and the message names the server and its version.
- The image needs `sh` and `sleep`.
- The `open` network needs `nft` on the server, and the same conditions as [the outbound limits](abuse-limits.md): with rootless Podman the `podman` command on the agent's path, with rootful Podman an agent that runs as root. A server without them refuses an `open` sandbox and says why. `none` works everywhere.

## Start one

```sh
curl -s -X POST $PODKIT/api/v1/teams/$TEAM/sandboxes \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"template":"python","network":"none","workspace":{"kind":"tmpfs","size_mb":256}}'
```

The request answers once the sandbox runs. Pulling a large image can take minutes.

| Field | Default | Notes |
|---|---|---|
| `template` or `image` | required, one of the two | Templates: `base`, `python`, `node`, `bun`, `go`, `rust`, `alpine`, pinned by digest and refreshed by a podkit release. An image is pulled without registry credentials |
| `name` | `sb-` and four characters | Letters, digits, `-`, `_`, `.` |
| `server_id` | the team's local server | Its own servers and lent ones |
| `network` | `none` | `none` or `open` |
| `runtime` | the server's default | `crun`, `runc` or `runsc`, as the server reports them |
| `cpu` | `0.5` | Cores, at least 0.1 |
| `memory_mb` | `512` | No swap beyond it |
| `pids_limit` | `256` | Processes and threads |
| `lifetime_s` | `3600` | At most 86400. Cannot be changed later |
| `idle_timeout_s` | `300` | See [Time limits](#time-limits) |
| `workspace` | none | See [Workspace](#workspace) |
| `env` | none | `[{"key": "…", "value": "…"}]` |
| `secrets_environment_id` | none | See [Secrets](#secrets) |

Every sandbox runs as user and group `1000:1000` with all capabilities dropped and `no-new-privileges`. It never joins an environment's network or another sandbox's.

## Commands and files

| Call | What it does |
|---|---|
| `POST /sandboxes/{id}/exec` | `{"cmd", "cwd", "env", "timeout"}`. Runs `sh -c cmd`; `timeout` is 60 seconds by default and at most 600. Answers `stdout`, `stderr`, `exit_code`, `timed_out`, `truncated` |
| `GET /sandboxes/{id}/file?path=` | The bytes of a file, at most 10 MB |
| `PUT /sandboxes/{id}/file?path=` | Writes the request body to the file and makes its folder, at most 10 MB |
| `GET /sandboxes/{id}/files?path=` | A folder's entries, at most 1000 |
| `POST /sandboxes/{id}/extend` | `{"idle_timeout_s"}` |
| `POST /sandboxes/{id}/kill` | Stops it and removes its container. The record stays |
| `DELETE /sandboxes/{id}` | Stops it and deletes the record |

A command that runs past its time limit exits `124`. Every process started since the command began is killed, including those that left its session with `setsid`; processes left by earlier commands keep running. A process started from the terminal while the command ran is killed with them. When the processes cannot be killed, the whole sandbox is stopped.

Each output stream is cut at 1 MB and marked `truncated`. One command or file call runs in a sandbox at a time; another one waits five seconds and then answers `409`.

File calls run inside the container as the sandbox's user, so file permissions apply to them and a symbolic link resolves inside the container.

The dashboard also opens a terminal in a running sandbox, as the same user. It needs the `terminal` permission, and follows the team's [transcript option](roles.md).

## Time limits

- **Hard lifetime.** The container monitor on the server (`conmon`, the OCI `timeout` of the container) kills the container when the lifetime ends. It runs on the host, outside the sandbox: nothing the sandbox's user does inside can stop it, and it does not need the agent, the Podman API or podkit to be running. The clock starts when the container is set up.
- **Idle timeout.** A command, a file write or a file list restarts it; a process left running does not. An open terminal keeps the sandbox from idling. podkit's server enforces it, within about ten seconds. While podkit or the server's agent cannot be reached, an idle sandbox runs on until its lifetime ends.

Extending changes the idle timeout. It never moves the hard lifetime.

A sandbox that ended stays in the list as `expired`, `killed` or `failed` until you delete it. A server with a starting or running sandbox cannot be deleted. Deleting a team removes its sandboxes and their containers; a container on a server that does not answer then stops with its lifetime and is removed when podkit reaches the server.

## Network

- **`none`** (default): loopback only.
- **`open`**: a bridge network of its own with IPv4 only. nftables rules refuse every private, shared, link-local, multicast and reserved IPv4 range (`10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `169.254/16`, `127/8`, `0/8`, `192.0.0/24`, `198.18/15`, `224/3`), every Podman network of the server, and the server itself except the name server of the sandbox's own network. The rules are loaded and read back before anything of the image runs, and a command is refused when they cannot be restored. A team with a CPU or memory limit also gets [its outbound limits](abuse-limits.md) (blocked ports, ranges and connection ceilings).

What `open` still reaches:

- Every public address, including the public addresses of your other servers and of podkit, if they are reachable from the internet.
- Names your server's resolver knows. They resolve, and connections to private addresses are still refused.

If something else removes the rules (a firewall reload that flushes the whole ruleset, with rootful Podman), the agent loads them again within 30 seconds, and until then the sandbox is not limited.

## Workspace

Without a workspace, files go to the container's own filesystem (the sandbox's user can write `/tmp`) and are gone with it.

| `workspace` | What is at the path (`/workspace` by default) |
|---|---|
| `{"kind":"tmpfs","size_mb":256}` | Memory, counted in the sandbox's memory limit |
| `{"kind":"volume","volume_id":1}` | A data volume of the team on the same server, mounted read-write. It keeps what the sandbox writes. Files in it that user `1000` may not write stay that way. A file volume's content is copied to the path instead |
| `{"kind":"source","source_id":1,"subpath":""}` | A folder of a [volume source](volumes.md) the administrator granted the team. Read-only unless `writable` is set and the source allows it |

There are no other host paths. A volume or a source needs the permission to change volumes, and a token the `write` scope. A file volume also needs `read:sensitive`, because commands can print its content.

## Secrets

A variable's value may be `${{secret.<provider>.<ref>}}` ([secrets](secrets.md)); no other reference works. Set `secrets_environment_id`: the provider has to be assigned to that environment, you need the permission to set environment variables, and a token needs `read:sensitive`.

The value is given to the container as an ordinary environment variable, so **the code in the sandbox can read it and send it anywhere it can reach**. With `network: open` that is the internet. podkit masks these values (`•••`) in command output and in the audit log. It does not mask files you read or what a terminal prints, and code can print a value encoded.

## Permissions, tokens and audit

`Sandboxes` is a permission of its own ([roles](roles.md)): Owner, Admin and Developer create, change and delete; Member and Viewer read. Commands and file calls need *create*.

| Token scope | What it can do |
|---|---|
| `read` | List and show sandboxes, list a folder (with a user who may create) |
| `read:sensitive` | Also read files |
| `write` | Create, write files, extend |
| `deploy` | Run commands |
| `delete` | Stop and delete |
| `sandbox` | All of the above on sandboxes, and nothing else in podkit. It cannot mount volumes or use secrets without `write` or `read:sensitive` as well |

A sandbox that holds more than itself asks more of a token, whoever started it:

- Given secrets or a file volume: commands and file reads need `read:sensitive` as well.
- With a data volume or a writable source folder mounted: commands and file writes need `write` as well.

The terminal needs a `root` token in any case.

A token limited to projects cannot reach sandboxes: they are in no project. A ceiling on the runtime class, network and size a token may ask for does not exist yet.

The instance administrator can limit a team to runtime classes: `PUT /api/v1/teams/{team}/sandboxes/runtimes` with `{"runtimes":["runsc"]}`, or an empty list for any.

The audit log records `sandbox.create`, `sandbox.exec` (with the command line and exit code), `sandbox.extend`, `sandbox.kill` and `sandbox.delete`. Output is not stored.

## Quotas

A starting or running sandbox counts against the team's `Sandboxes` limit and its CPU and memory limits ([quotas](quotas.md)). Sandbox hours are not metered yet.

## Threat model

**Assume** the code in a sandbox is hostile, runs as long as it can, and tries to leave.

**What holds in every class:**

- No capabilities, a non-root user, `no-new-privileges`, Podman's default seccomp filter.
- Limits on memory (no swap), CPU and processes, and a lifetime enforced on the host.
- No host path except a volume source an administrator registered, and never the agent's or Podman's socket.
- No network, or the `open` rules above.

**What depends on the runtime class:**

| Class | Kernel | What a kernel flaw means | Proved for sandboxes |
|---|---|---|---|
| `crun` | The server's, shared | Code can leave the sandbox and control the server | Yes, on rootless Podman |
| `runc` | The server's, shared | The same | No |
| `runsc` (gVisor) | A kernel in user space between the sandbox and the server's | Meant to stop it. **podkit has not proved this class**, so treat it as `crun` | No |

`krun` is not offered: it has no `exec`, so nothing could be run in the sandbox.

**What is not protected:**

- **Disk.** The container's filesystem, and a data volume or folder it writes, have no size limit. A sandbox can fill the server's disk within its lifetime.
- **The image.** You choose it, and it is as trusted as the code you run from it.
- **What you give it.** Variables, volumes and, with `open`, the internet.
- **Shared resources** below the limits: the page cache, disk and network bandwidth, and timing.

A flaw in the runtime that lets code out of the container, without a kernel flaw, lands in the user Podman runs containers for: with rootless Podman the agent's unprivileged user, which controls that server's containers. Do not run hostile code on the server that runs podkit itself, or next to data you cannot lose.

## Not there yet

An allow list of host names, credentials a sandbox can use without reading, streaming output, token ceilings, metering, and GPUs.
