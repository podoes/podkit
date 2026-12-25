# Runtime seam, capability report and OCI runtime class (spike, #459)

Status: **accepted by the owner on 2026-12-24.** The capability report and the libpod
create are in the agent; #460 builds on them. The decision is to stay on Podman, add a runtime
class for sandboxes only, and report what an agent can do the way it already does.

## Decision in short

- **Docker backend: no, not in v0.3.0.** Nobody needs it yet, and the work is in the Podman
  specifics below, not in the API calls.
- **Capability report:** keep `features`, add `runtimes` and `default_runtime` to
  `GET /v1/health`, and store the answer per server.
- **Runtime class: yes in v0.3.0, for sandboxes only.** Per-application classes come later.
- **#460 can proceed**, with two limits: `krun` cannot be offered for sandboxes (no `exec`),
  and `runsc` is not sold as isolation until a VM scenario has proved it.

## Where the engine is used today

The control plane talks to agents, not to Podman: the wire types are in `crates/proto/src/lib.rs`.
The agent reaches Podman's Docker-compatible API through `bollard` (`agent/src/podman.rs`), and
in a few places goes around it: `podman unshare` and `podman network ls`
(`agent/src/egress.rs`), and the socket handed to Traefik and podgate (`agent/src/ingress.rs`,
`agent/src/podgate.rs`). Outside the agent, `podkit restore-control-plane` runs `podman exec`
(`crates/core/src/control_plane_backup/restore.rs`) and bootstrap requires Podman and enables
`podman.socket` (`crates/core/src/servers/bootstrap.rs`).

## 1. Inventory

[runtime-inventory.md](runtime-inventory.md) is generated:

```sh
python3 scripts/engine-inventory.py > docs/design/runtime-inventory.md
```

It takes about a second and needs only Python. It fails, naming the file, on a `bollard` method
it does not know, a client bound to a name it cannot follow, a new use of `podman`, `nft`,
`systemctl`, the libpod HTTP API or the engine socket, or a new process in the agent. The fix is
a line in the script's tables. It reads source text, not types: a client passed through a
generic or returned by a new helper and called inline would be missed.

What it shows:

- Most engine calls are in `agent/src/podman.rs`. The exception is `exec`, which `backup.rs`,
  `cron.rs`, `model_download.rs` and `terminal.rs` also drive directly; `aardvark.rs`,
  `railpack.rs`, `scan.rs` and `volume_backup.rs` make a few other direct calls.
- There is no libpod HTTP call today.
- `build` is one call with one caller (`agent/src/deploy.rs`).

## 2. What a backend may lack

The UI rule proposed for all rows: show the control disabled with one sentence that names the
server and the reason, and have the API refuse with the same sentence. Do not hide it. This is
what a user already gets from `build_refusal` (`crates/core/src/deployments/run.rs`) and from
the egress state (`crates/proto/src/egress.rs`).

| Feature | What it needs from Podman | Source | Without it, the UI shows |
|---|---|---|---|
| Quadlet view and eject | Quadlet units under systemd; rootless and rootful unit directories | `crates/proto/src/quadlet.rs`, `crates/core/src/quadlet/mod.rs` | "Quadlet export needs Podman" |
| Outbound limits of limited teams | Rootless: `podman unshare --rootless-netns` to load nft, `podman network ls --format json` for subnets. The rules run before netavark's chains | `agent/src/egress.rs` | Existing egress state "not enforced" with the reason; a required policy refuses the launch (`crates/core/src/agents/client.rs`) |
| Environment and user networks | Named bridge networks with DNS aliases. Docker has these too | `agent/src/podman.rs`, `agent/src/networks.rs` | Nothing: assume every backend has them |
| Stale DNS cleanup | Netavark loses track of aardvark-dns files; the agent serialises removals and deletes stale files | `agent/src/aardvark.rs` | Nothing: a workaround another backend does not need |
| Proxy never leaves a network | Rootless Podman resets every open connection through a container's published ports when it leaves a network (measured on 5.4) | `agent/src/ingress.rs`, `docs/dashboard-access.md` | Nothing: the workaround is harmless elsewhere |
| Real client address | Rootless port forwarding hides it unless `rootless_port_forwarder = "pasta"` | `docs/trusted-proxies.md` | The doc link; not a backend flag |
| Health checks | Podman runs them from a systemd user timer, which forces the agent to pass its own `oom_score_adj` | `agent/src/podman.rs`, `agent/src/health.rs` | Nothing on a backend; see section 4 for runtime classes |
| Low ports for non-root images | The agent sets `ip_unprivileged_port_start=0`; Docker already does | `agent/src/podman.rs` | Nothing |
| Container death events | The compatible API names them `die` or `died` | `agent/src/podman.rs` | Nothing |
| GPU | CDI names for NVIDIA, device paths for AMD | `agent/src/podman.rs`, `docs/spikes/gpu-cdi.md` | Existing hardware report (`agent/src/hardware.rs`) |
| Control-plane restore | `podman exec` by default; `--runtime` names another CLI | `crates/core/src/control_plane_backup/restore.rs` | CLI only |

So a Docker backend would need: the two egress commands replaced (or egress reported as not
enforced), Quadlet refused, bootstrap changed, and every row above re-measured.

## 3. Capability report

### Today

- `proto::Health` (`crates/proto/src/lib.rs`) has `version`, `podman_version`,
  `features: Vec<String>`, `rootless: Option<bool>` and `egress`. The agent fills `features`
  with a fixed list (`health` in `agent/src/routes.rs`).
- The control plane checks a feature on a **live** health answer before it sends a field an
  older agent would silently ignore (for example `crates/core/src/canary/mod.rs`,
  `crates/core/src/dns_providers/service.rs`).
- `servers.agent_version` is written only by `mark_bootstrapped`
  (`crates/core/src/servers/mod.rs`, called from `crates/core/src/servers/bootstrap.rs`), so it is the version
  the control plane installed, not necessarily the one answering. A local agent is never
  bootstrapped. Refusal messages therefore use `Health::version`.
- The status sync stores `podman_version` and `podman_rootless` (`record_podman`, migration
  `0082_server_podman`). `features` are not stored.
- Remote agents on another version are bootstrapped again when the server starts
  (`enqueue_outdated`, `server/src/main.rs`), so skew means a local agent or a failed upgrade.

### Proposed type

```rust
/// `GET /v1/health` response.
pub struct Health {
	pub version: String,
	pub podman_version: String,
	#[serde(default)]
	pub features: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rootless: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress: Option<EgressStatus>,
	/// OCI runtime classes this agent has started a probe container with, sorted
	/// (`crun`, `runc`, `runsc`). Empty from an older agent.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub runtimes: Vec<String>,
	/// Podman's own default class. Absent from an older agent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub default_runtime: Option<String>,
}

/// A [`Health::features`] entry: the agent mounts a registered volume source
/// (`VolumeMount::source`). An older agent ignores the field and would create a named volume.
pub const FEATURE_VOLUME_SOURCES: &str = "volume-sources";
```

`volume-sources` is the `volume_sources` capability of #455, spelled like the other entries.

Strings, not enums, so that both directions keep working:

| Case | Result |
|---|---|
| Older agent, newer control plane | Missing fields default to empty. Every gated request is refused. |
| Newer agent, older control plane | `Health` does not deny unknown fields, so new fields are dropped; unknown `features` strings match nothing. |
| Unknown class from a newer agent | Stored and listed, not selectable: the control plane only offers classes it can describe. |

What each class isolates and supports (`exec`, GPU) is a fixed table in the control plane, not
part of the wire: it changes with podkit releases, not per host.

### How the control plane uses it

1. **Refuse.** Ask the agent for health, and if the feature or class is missing, fail before
   anything is sent. For #455:
   `the agent on server {name} (version {health.version}) cannot mount a registered volume source; update podkit-agent`.
   No volume is created and there is no fallback.
2. **Store.** `record_podman` also writes `reported_version`, `features`, `runtimes` and
   `default_runtime`, so pages can disable controls without calling the agent. The stored copy
   never decides a refusal.
3. A request that names no class runs on the agent's default, on old and new agents alike.

## 4. OCI runtime class

### The compatible API cannot select one

Tested on Podman 6.2.1, rootless, kernel 6.18.67, against the Podman socket:

- `POST /v1.43/containers/create` with `HostConfig.Runtime` set to `runc`, `krun`, `runsc` or
  `bogus` succeeds, and the container gets `crun` every time. **The field is silently
  ignored.** The handler never reads it
  ([source](https://github.com/containers/podman/blob/v6.2.1/pkg/api/handlers/compat/containers_create.go)).
- `POST /libpod/containers/create` with `oci_runtime` is honoured, and answers
  `requested OCI runtime runsc is not available` for a class the host lacks. Podman before
  6.0 ignores this field too, so the agent reads the class back and refuses a container that
  got another one.
- `/info` lists every *configured* runtime name (`kata`, `runj`, ...), installed or not.

So the agent needs one libpod create call for a container with a class, and must learn which
classes work by running a probe container with each at start. `bollard` cannot do it. Docker
honours `HostConfig.Runtime`
([docs](https://docs.docker.com/engine/daemon/alternative-runtimes/)), so a Docker backend
would not need this.

### The classes

| | `crun` | `runc` | `krun` | `runsc` (gVisor) |
|---|---|---|---|---|
| Isolation | Shared host kernel | Shared host kernel | microVM, own kernel | User-space kernel ([intro](https://gvisor.dev/docs/architecture_guide/intro/)) |
| Which agents have it | Default on the test host | Host must install it; not on the test host | Host needs crun built with libkrun; present on the test host | Host must install it; not on the test host |
| `/dev/kvm` | No | No | Yes ([manual](https://github.com/containers/crun/blob/main/krun.1.md)) | No with the default `systrap` platform ([platforms](https://gvisor.dev/docs/user_guide/platforms/)) |
| `exec` | Yes (tested) | Not tested | **No** (tested: `the handler does not support exec`) | Not tested |
| Start, rootless | Tested | Not tested | Tested: guest kernel 6.12.91 on host 6.18.67 | **Did not start** (see below) |
| Network | Bridge (tested) | Not tested | Sockets proxied by the VMM (TSI): reaches and serves peers by name on a podkit-style bridge (tested); no UDP listen; the guest does not see the bridge interface | Own network stack ([networking](https://gvisor.dev/docs/user_guide/networking/)); not tested |
| GPU | CDI, as today | Not tested | virtio-gpu through `/dev/dri` only, per the manual; CUDA not expected to work (inferred, not tested) | NVIDIA only, listed models and driver versions ([GPU](https://gvisor.dev/docs/user_guide/gpu/)); not tested |
| Other costs | None | None | RAM defaults to the memory limit, else 1024 MiB; at most 16 vCPUs ([manual](https://github.com/containers/crun/blob/main/krun.1.md)) | Syscall overhead and compatibility gaps ([compatibility](https://gvisor.dev/docs/user_guide/compatibility/)) |

Not tested for any class but `crun`: `exec`, file copy, memory, CPU and process limits, the
egress nft rules, and the lifetime enforcement #460 asks for.

### Measured with the agent's own code

Podman 6.2.1, rootless, kernel 6.18.67 (`agent/tests/runtimes.rs`, `agent/tests/egress.rs`):

- The probe needs no registry: the agent imports an empty tar as an image, runs its own binary
  in it with no network in each class, and removes the container and the image. This host
  reports `crun`.
- `krun` is not probed. In the VM lab, a host without working nested virtualization, its microVM
  hung until the time limit, and Podman stopped answering meanwhile, so status checks failed.
  podkit has no use for a class without `exec`.
- `runsc` does not start on the lab's rootless host either: `runsc: creating container: systemd
  error: Permission denied`.
- A libpod create with only a memory limit got the same capabilities, seccomp, swap, process
  limit, sysctls, `oom_score_adj` and file limit as a compatible create.
- With `crun`, a container with all capabilities dropped, a non-root user, `none` network and a
  tmpfs takes `exec` and file copy; its memory, swap, CPU and process limits hold; a limited
  team's container has its blocked ports refused.
- `runsc` (nixpkgs gVisor 20261207.4, from a shell with `no_new_privs` set) does not start
  rootless. With Podman's systemd cgroup manager it fails with `systemd error: Access denied as
  the requested operation requires interactive authentication`. With `cgroupfs` it fails with
  `open /sys/fs/cgroup/cgroup.subtree_control: permission denied`. With `--ignore-cgroups`,
  which gives up the limits, it fails with `starting sandbox: creating process: out of memory`.
  The probe therefore does not list it.

So `runsc` is not proved, and sandboxes may not claim isolation with it. #460 must show on a
real rootless host or the VM lab that `runsc` starts and keeps memory and process limits, then
run the two live tests with `PODKIT_TEST_RUNTIME=runsc`. The lab's `rootless` host has `runsc`
installed.

Because `krun` has no `exec`, it would also break the terminal, cron commands in a running
container, database backups and database statistics, which all use `exec`
([inventory](runtime-inventory.md#exec)). Health checks that run a command probably fail too
(inferred, not tested; `agent/src/health.rs`). That is why a per-application class is not a
small switch.

### Where it is set

- Host: the administrator installs the runtime; Podman names it in `containers.conf`. podkit
  installs nothing.
- Sandbox (#460): a `runtime` field on the resource; empty means the agent's default. A team may
  be limited to some classes, as #460 says.
- Wire: `runtime: Option<String>` on the sandbox create request, sent only to an agent that
  lists the class. The agent creates that container with libpod `oci_runtime` and fails if it
  cannot; it never falls back.
- Applications: not in v0.3.0.

## 5. Scope decision

| Question | Decision | When |
|---|---|---|
| Docker backend | No. Look again when a user cannot run Podman. No abstraction is added now. | Not scheduled |
| Capability report | Yes: section 3. | v0.3.0, first |
| Runtime class for sandboxes | Yes: `crun`, `runc`, `runsc`. | v0.3.0 |
| `krun` for sandboxes | No until `exec` and files work in the VM (an in-guest helper, or upstream support). The agent does not look for it: its probe hung the lab host. | Later |
| Runtime class per application | No. Sandboxes first; then decide from what broke. | After v0.3.0 |
| **Can #460 proceed?** | **Yes.** Its class list comes from the capability report. It may claim isolation against hostile code only for a class its VM tier exercised. With `runc` or `crun` it must say the host kernel is shared. If card R3 fails, sandboxes ship with that statement and no isolation claim. | v0.3.0 |

### Cards for v0.3.0

| Card | Content | Needs |
|---|---|---|
| R1 capability report | `runtimes` and `default_runtime` in `Health`, the probe at agent start, the stored columns, the server page | - |
| #455 volume sources | Adds `volume-sources` and the refusal above; already its own issue | - (R1 only for the stored copy) |
| R2 libpod create | One create call with `oci_runtime`, with the same limits, labels and egress admission as `create_container` | R1 |
| R3 prove `runsc` | VM scenario on rootless Podman: `exec`, file copy, `none` network, the egress rules, memory and process limits | R2 |
| #460 sandboxes | As the issue says, classes limited by the table above | R1, R2; R3 for any isolation claim |
