# Sandboxes

A sandbox is a short-lived container for code nobody has reviewed, such as the code an AI agent writes. You start it, run commands in it, move files in and out, and it disappears. It belongs to a team, not to a project, so deleting a project never stops one.

Sandboxes are made from the dashboard (**Sandboxes**), the JSON API, [MCP](mcp.md) and the command line ([`podkit sandbox`](cli.md#sandbox)). Read [the threat model](#threat-model) before you run hostile code in one: podkit does not yet claim isolation against hostile code for any runtime class.

## Requirements

- An agent of this release on the server. An older one is refused, and the message names the server and its version.
- The image needs `sh` and `sleep`.
- The `allowlist` and `open` networks need `nft` on the server, and the same conditions as [the outbound limits](abuse-limits.md): with rootless Podman the `podman` command on the agent's path, with rootful Podman an agent that runs as root. A server without them refuses such a sandbox and says why. `none` works everywhere.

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
| `network` | `none` | `none`, `allowlist` or `open`. See [Network](#network) |
| `allow` | none | The hosts of an `allowlist` sandbox |
| `runtime` | the server's default | `crun`, `runc` or `runsc`, as the server reports them |
| `cpu` | `0.5` | Cores, at least 0.1 |
| `memory_mb` | `512` | No swap beyond it. A command that needs more is killed (exit code 137), and the sandbox stays |
| `pids_limit` | `256` | Processes and threads |
| `lifetime_s` | `3600` | At most 86400. Cannot be changed later |
| `idle_timeout_s` | `300` | See [Time limits](#time-limits) |
| `workspace` | none | See [Workspace](#workspace) |
| `env` | none | `[{"key": "…", "value": "…"}]`, each with an optional [`inject`](#credentials-the-sandbox-cannot-read) |
| `secrets_environment_id` | none | See [Secrets](#secrets) |

Every sandbox runs as user and group `1000:1000` with all capabilities dropped and `no-new-privileges`. It never joins an environment's network or another sandbox's.

## Commands and files

| Call | What it does |
|---|---|
| `POST /sandboxes/{id}/exec` | `{"cmd", "cwd", "env", "timeout"}`. Runs `sh -c cmd`; `timeout` is 60 seconds by default and at most 600. Answers `stdout`, `stderr`, `exit_code`, `timed_out`, `truncated` |
| `GET /sandboxes/{id}/file?path=` | The bytes of a file, at most 10 MB |
| `PUT /sandboxes/{id}/file?path=` | Writes the request body to the file and makes its folder, at most 10 MB |
| `GET /sandboxes/{id}/files?path=` | A folder's entries, at most 1000 |
| `GET /sandboxes/{id}/exec/stream` | A WebSocket: see [Streaming](#streaming) |
| `GET`, `PUT /sandboxes/{id}/network` | The allow list and what was refused; `PUT {"allow": […]}` replaces it |
| `POST /sandboxes/{id}/extend` | `{"idle_timeout_s"}` |
| `POST /sandboxes/{id}/kill` | Stops it and removes its container. The record stays |
| `DELETE /sandboxes/{id}` | Stops it and deletes the record |

A command that runs past its time limit exits `124`. Every process started since the command began is killed, including those that left its session with `setsid`; processes left by earlier commands keep running. A process started from the terminal while the command ran is killed with them. When the processes cannot be killed, the whole sandbox is stopped.

Each output stream is cut at 1 MB and marked `truncated`. One command or file call runs in a sandbox at a time; another one waits five seconds and then answers `409`.

### Streaming

Open `GET /api/v1/teams/{team}/sandboxes/{id}/exec/stream` as a WebSocket and send the body of `exec` as the first text message. Output arrives in binary messages: the first byte is `1` for standard output, `2` for standard error, the rest are the bytes. One text message ends it: `{"exit_code", "timed_out", "truncated", "error"}`. The limits, the kill at the time limit and the audit entry are those of `exec`; closing the socket kills the command. It also ends when your access does, and a page of another site cannot open it. A token needs what `exec` needs.

File calls run inside the container as the sandbox's user, so file permissions apply to them and a symbolic link resolves inside the container.

The dashboard also opens a terminal in a running sandbox, as the same user. It needs the `terminal` permission, and follows the team's [transcript option](roles.md).

## Time limits

- **Hard lifetime.** The container monitor on the server (`conmon`, the OCI `timeout` of the container) kills the container when the lifetime ends. It runs on the host, outside the sandbox: nothing the sandbox's user does inside can stop it, and it does not need the agent, the Podman API or podkit to be running. The clock starts when the container is set up.
- **Idle timeout.** A command, a file write or a file list restarts it; a process left running does not. An open terminal keeps the sandbox from idling. podkit's server enforces it, within about ten seconds. While podkit or the server's agent cannot be reached, an idle sandbox runs on until its lifetime ends.

Extending changes the idle timeout. It never moves the hard lifetime.

A sandbox that ended stays in the list as `expired`, `killed` or `failed` until you delete it. A server with a starting or running sandbox cannot be deleted. Deleting a team removes its sandboxes and their containers; a container on a server that does not answer then stops with its lifetime and is removed when podkit reaches the server.

## Network

- **`none`** (default): loopback only.
- **`allowlist`**: the sandbox reaches the hosts you list, through a proxy, and nothing else. See [Allow lists](#allow-lists).
- **`open`**: a bridge network of its own with IPv4 only. nftables rules refuse every private, shared, link-local, multicast and reserved IPv4 range (`10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `169.254/16`, `127/8`, `0/8`, `192.0.0/24`, `198.18/15`, `224/3`), every Podman network of the server, and the server itself except the name server of the sandbox's own network. The rules are loaded and read back before anything of the image runs, and a command is refused when they cannot be restored. A team with a CPU or memory limit also gets [its outbound limits](abuse-limits.md) (blocked ports, ranges and connection ceilings).

What `open` still reaches:

- Every public address, including the public addresses of your other servers and of podkit, if they are reachable from the internet.
- Names your server's resolver knows. They resolve, and connections to private addresses are still refused.

If something else removes the rules (a firewall reload that flushes the whole ruleset, with rootful Podman), the agent loads them again within 30 seconds, and until then the sandbox is not limited.

## Allow lists

```json
{"template":"python","network":"allowlist","allow":["pypi.org","files.pythonhosted.org","*.internal-mirror.example","db.example.com:5432"]}
```

- `name` allows that name only. `*.name` allows every name below it at any depth, and not `name` itself; `*.com` and the like are refused.
- Without `:port` an entry means ports 443 and 80. With one, that port only.
- Names are compared in lower case, without a trailing dot, in their ASCII (IDNA) form. IP addresses, in any notation, and `user@host` are refused.
- Editing the list takes effect within about a second, and closes the connections to hosts that left it.

**How it is enforced.** The sandbox sits on an internal network with no route out and no name server. The only other member is its proxy, a container of its own that runs the agent's binary as an unprivileged user, with no capabilities, a read-only filesystem and 128 MB of memory. `HTTP_PROXY`, `HTTPS_PROXY` and `NODE_USE_ENV_PROXY` are set so that common tools use it; a program that ignores them reaches nothing. Names do not resolve inside the sandbox.

**What the proxy checks.**

- The name is resolved by the proxy, and every address it answers must be public: private, shared, loopback, link-local (cloud metadata), multicast and reserved ranges are refused, as are the server's own public addresses and those of podkit and its other servers as they resolved when the sandbox was made. The connection goes to the address that was checked, so a name that changes its answer changes nothing.
- A `CONNECT` tunnel must start with a TLS hello whose server name is the host asked for. Anything else (SSH, plain text, another name, a hello with encrypted client hello) is closed before a byte reaches the host.
- Plain `http://` requests are accepted and written anew; `https://` must use `CONNECT`.
- At most 128 connections, request heads of at most 64 KB, ten seconds to send a head or a hello, and five minutes without traffic.

**What it cannot check.** Inside a tunnel that the proxy does not end, the traffic is encrypted end to end, so the `Host` header is not seen. A shared front (a CDN) that routes by that header and not by the server name can be asked for another site it serves. Do not allow a shared front when that matters. Whatever you allow can be used to send data out: an allowed host that accepts uploads is a way out.

The proxy verifies upstream certificates against the public authorities. For an upstream with a private authority, put it in `sandbox-proxy/roots.pem` in the agent's data directory; it applies to sandboxes made afterwards.

Only HTTP and TLS go through. The proxy speaks HTTP/1.1, so a client that insists on HTTP/2 (gRPC) does not work through a host with a credential.

**Refused connections** are counted and the last ten shown, on the sandbox's page and in `GET …/network`. The names there are whatever the code asked for. **Allow** adds one to the list and is audited as `sandbox.network.allow`.

## Credentials the sandbox cannot read

```json
{"network":"allowlist","allow":["api.github.com"],
 "env":[{"key":"GITHUB_TOKEN","value":"${{secret.vault.ci/github:token}}",
         "inject":{"host":"api.github.com","header":"Authorization"}}],
 "secrets_environment_id":3}
```

The variable in the sandbox holds a placeholder. The proxy ends TLS for `api.github.com` (and for no other host), replaces the placeholder with the value in the `Authorization` header only, and verifies the host's certificate as usual. `Bearer $GITHUB_TOKEN` works, and so does `Basic` authentication built from it, as git sends it. The value is in the proxy's settings on the server, never in the sandbox, its environment, `podman inspect` or a log.

- One host per variable, on port 443 unless you write `host:port`. The host must be on the allow list.
- A request that carries the placeholder of another host, or carries any placeholder without TLS, is refused. In the body, the address or another header the placeholder stays a placeholder.
- Answers are searched for the value, and for each secret in it, which are masked, so a host that echoes a header or only the token does not hand it back. A value the host encodes, cuts or rewrites is not recognised: do not inject a credential into a service that reflects requests in such a form.
- The proxy asks for uncompressed, whole answers, and refuses a compressed one.
- The certificate comes from an authority made for this sandbox. Its key is dropped once the certificates are signed. Its certificate, together with the image's own bundle, is put in `/etc/podkit-ca/` and named in `SSL_CERT_FILE` (Go, Python's `ssl`), `CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE` (Python requests), `GIT_SSL_CAINFO`, `PIP_CERT` and `NODE_EXTRA_CA_CERTS`. Java and programs with a store of their own do not see it.
- Using a secret this way needs what reading it does: permission to set environment variables, and `read:sensitive` for a token. The code can still use the credential for anything the host allows it to. Running commands in the sandbox afterwards needs no `read:sensitive`, as the code cannot read the secret.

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

- Given secrets the code can read (any not [put into requests](#credentials-the-sandbox-cannot-read)) or a file volume: commands, file reads and changes to the allow list need `read:sensitive` as well.
- With a data volume or a writable source folder mounted: commands and file writes need `write` as well.

The terminal needs a `root` token in any case.

A token limited to projects cannot reach sandboxes: they are in no project.

### Token ceilings

A token with the `sandbox` scope (and not `root`) can be limited, when it is made and never after, on the token page or with `sandbox_ceiling`:

```json
{"name":"agent","scopes":["sandbox"],"sandbox_ceiling":{
  "network":"allowlist","edit_allow_list":true,"runtimes":["runsc"],
  "max_sandboxes":3,"cpu":1,"memory_mb":1024,"lifetime_s":3600}}
```

An absent limit does not limit, except `edit_allow_list`: it is `false` unless said, and then the token may not choose any allowed host, on a new sandbox or a running one. The networks are ordered `none` < `allowlist` < `open`. The ceiling holds for the API and MCP when a sandbox is made; its network and runtime classes also hold for using one that someone else made. A default above the ceiling is lowered to it; a value asked for above it is refused. A token that may choose hosts can allow any public one, so for HTTPS `allowlist` with that right is close to `open`.

The instance administrator can limit a team to runtime classes: `PUT /api/v1/teams/{team}/sandboxes/runtimes` with `{"runtimes":["runsc"]}`, or an empty list for any.

The audit log records `sandbox.create`, `sandbox.network.allow`, `sandbox.network.remove`, `sandbox.exec` (with the command line and exit code), `sandbox.extend`, `sandbox.kill` and `sandbox.delete`. Output is not stored.

## Quotas

A starting or running sandbox counts against the team's `Sandboxes` limit and its CPU and memory limits ([quotas](quotas.md)). The hours each sandbox ran are metered as `sandbox_hours` ([quotas](quotas.md)); they stay counted after the record is deleted. The proxy of an allowlist sandbox is not counted.

## Threat model

**Assume** the code in a sandbox is hostile, runs as long as it can, and tries to leave.

**What holds in every class:**

- No capabilities, a non-root user, `no-new-privileges`, Podman's default seccomp filter.
- Limits on memory (no swap), CPU and processes, and a lifetime enforced on the host.
- No host path except a volume source an administrator registered, and never the agent's or Podman's socket.
- No network, only the proxy's allow list, or the `open` rules above.

**What depends on the runtime class:**

| Class | Kernel | What a kernel flaw means | Proved for sandboxes |
|---|---|---|---|
| `crun` | The server's, shared | Code can leave the sandbox and control the server | Yes, on rootless Podman |
| `runc` | The server's, shared | The same | No |
| `runsc` (gVisor) | A kernel in user space between the sandbox and the server's | Meant to stop it. **podkit has not proved this class**, so treat it as `crun` | No |

Podman before 6.0 cannot choose a class: it ignores the choice and uses its default. podkit checks the class of every container it makes and refuses one that got another, so on Podman 5 a server offers only its default class.

`krun` is not offered: it has no `exec`, so nothing could be run in the sandbox.

**What is not protected:**

- **Disk.** The container's filesystem, and a data volume or folder it writes, have no size limit. A sandbox can fill the server's disk within its lifetime.
- **The image.** You choose it, and it is as trusted as the code you run from it.
- **What you give it.** Variables, volumes and, with `open`, the internet.
- **Shared resources** below the limits: the page cache, disk and network bandwidth, and timing.

A flaw in the runtime that lets code out of the container, without a kernel flaw, lands in the user Podman runs containers for: with rootless Podman the agent's unprivileged user, which controls that server's containers. Do not run hostile code on the server that runs podkit itself, or next to data you cannot lose.

## Not there yet

Agent kits and GPUs.
