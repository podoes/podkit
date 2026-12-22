# Abuse limits for limited teams

On a host shared with people you do not fully trust, the containers of a **limited team** (one with a CPU or memory limit; see [quotas](quotas.md)) get an outbound policy. Your own teams, exempt teams and teams without limits are never limited, and an instance with no limited team is not touched at all.

## What is enforced

For every container of a limited team, on every server:

- **Blocked ports**, TCP and UDP: `25` (SMTP) and the stratum ports `3333, 3334, 14433, 14444, 45700`. Port 465 and 587 are not blocked (legitimate mail providers use them); add any port you want.
- **Blocked address ranges**: link-local `169.254.0.0/16` and `fe80::/10` (this holds the cloud metadata address and `host.containers.internal`, which rootless Podman maps to `169.254.1.2`), RFC 1918 (`10/8`, `172.16/12`, `192.168/16`), CGNAT `100.64/10` and `fc00::/7`. **Destinations inside the subnets of this server's own Podman networks stay reachable**, so a limited team's resources still reach the networks you attached to them; Podman's own isolation between networks that are not attached still applies after ours.
- **The host itself**: a limited container can ask the bridge gateway for DNS and ICMP and nothing else.
- **Connection ceilings** per container: 2,000 simultaneous connections and 200 new connections per second by default (`0` removes a ceiling).

Change all of this, and see each server's state, under **Settings → Usage & limits → Outbound limits for limited teams** (administrator only) or with [`/api/v1/instance/egress`](api.md#outbound-limits). The change reaches every server within half a minute and a team's containers when the team next deploys them. It is audited (`egress.settings`, `egress.exempt`).

## Servers say whether they enforce it

Every server shows **Enforced**, **Not enforced** (with the reason), **Nothing limited here** (no limited team uses the server; the agent then does not look for `nft` at all, so a host without it is idle until a limited team deploys to it. A limited deploy that was refused because the limits cannot be applied keeps the server on **Not enforced**, with the reason, for ten minutes) or **Unknown** (an agent too old or silent). Nothing is shown as enforced that is not: the agent claims it only after reading its table back from `nft`. That check has 1.5 s inside the control plane's 5 s health probe: if `nft` or Podman is slower, the server shows **Not enforced** with the reason `the outbound limits could not be checked within 1.5s` for that probe, and the agent stays reachable.

**When a server cannot apply the policy** (no `nft`, no `podman` on the agent's path, rootful Podman with an agent that is not root), the setting *When a server cannot apply the limits* decides:

- `required` (the default): when the tools are missing the container of a limited team is **not created**; when they are there but loading the table fails, it is started and **stopped again at once** (see the start window below). Either way the deploy fails with the reason and the server shows as not enforced. **Upgrading a host that has no `nft` and has limited teams therefore refuses their deploys until `nft` is installed or `best_effort` is chosen.**
- `best_effort`: the container starts and the server shows as **Not enforced**.

## How it works, and where it stops

The agent loads one nftables table, `inet podkit_egress`, at priority -10 on the forward and input hooks, naming the addresses of the running limited containers (found by the label `podkit.egress=limited`). Other containers (the proxy, helpers, other teams) are never matched, even on the same bridge.

- **Rootless Podman** (supported, proven): the table is loaded in Podman's rootless network namespace with `podman unshare --rootless-netns nft -f -`. That namespace is destroyed when the last container stops, so the agent loads the table again after every container start and every 30 seconds. The agent needs `nft` (and `podman`): it looks on its `PATH` and then in `/usr/sbin`, `/sbin` and `/usr/local/sbin`, where Debian-family hosts keep `nft`, so a unit with `Environment=PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin` (the one in [install.md](install.md), and the one podkit writes for a remote server) finds it. Set `PODKIT_NFT` and `PODKIT_PODMAN` to full paths for any other place.
- **Rootful Podman, agent running as root**: the same script is loaded with `nft -f -` in the host's namespace. It does not touch the table `inet podkit` of [`podkit-firewall`](firewall.md). **This path is implemented and not verified live** (there was no root to test it with); the agent still claims `enforced` only after reading the table back.
- A limited team may not add the `NET_ADMIN`, `NET_RAW` or `ALL` capabilities, and its containers always have `NET_RAW` and `NET_ADMIN` dropped (on current Podman `NET_RAW` is not in the default set; the drop is a defence against engines whose defaults differ): the limits follow a container's address and those capabilities would let it pick another.
- **The start window.** A container's address exists only once it runs, so the table lists it a few tens of milliseconds after the container started (it needs a listing of the containers and a load of `nft`). Measured on a private rootless Podman: about 35 ms per fresh start. Packets it sends in that window are not limited, and an application that opens connections at once can do a lot in it: in the tests a container moved about 5 MB, opened 48 to 57 connections and completed 84 to 97 pipelined SMTP sessions against a nearby listener before the load. Against a remote host with a round trip above about 35 ms the handshake completes after the load and is refused. Every restart or redeploy reopens the window: the agent's supervisor restarts a crashed container after 1, 2, 4, 8 and 16 s and gives up after 5 deaths in 10 minutes, and redeploys are not rate limited. Connections opened in the window are **cut when the table loads**: the table accepts only replies of flows the outside opened, so a flow the container opened is judged again and refused. Data that already left in the window is not recalled, and conntrack entries are not flushed. Loads are serialized, so many starts at once all end up in one table. The names of limited containers are saved in the agent's state file (`egress.json`) before they start, so an agent that restarted still knows them: a limited container whose table cannot be loaded is refused under `required` even then. A limited container made by an older agent, or by hand, without a record is recognised only by its label. A container that is in neither list is never taken for limited because Podman failed to answer: the proxy and the helpers start the same way and are never stopped by this.
- Rejects are fast: TCP gets a reset, UDP and the rest an ICMP unreachable. Linux rate-limits the ICMP ones, which only matters to a client that retries them.

### What it cannot do

Be honest about these; put a provider firewall or a rootful install in front of them.

- **Port lists are best effort.** A miner or a mail relay can use 443 or any unlisted port. The CPU and memory limits are the real defence against mining.
- **Builds are not covered.** Rootless Podman cannot run a build step on a bridge network (`cannot use networks as rootless`), so a build step reaches whatever the host's own network reaches. The cap of two builds and the build CPU and memory caps still apply. The status says `builds: false`.
- **No bandwidth limits.** Shaping with `tc` is possible only for the whole uplink, not per container.
- **No name-based blocking.** Containers resolve names through aardvark-dns, which has no block list, and can use raw addresses.
- On rootless Podman a limited container is limited by the **table in the user's network namespace**. Anything with root on the host can remove it.

For these, use a rootful install with the [server firewall](firewall.md), or your provider's security groups.

## Running the live test

```sh
PODKIT_NFT=$(command -v nft) cargo test -p agent --test egress -- --ignored --nocapture
```

The VM lab proves the same limits through the API on every pull request, with the scenario `egress.limit.live` (`e2e/src/scenarios/egress.rs`): from inside the container of a limited application a blocked port is refused and an allowed one connects, and the private ranges are refused once they are on the list. The live test goes further. It runs its own rootless Podman in a temporary directory (`--root`, `--runroot`, its own socket) and proves, from inside containers: a connection opened before the table lists the container is cut when the table loads; a blocked port is refused while another works; the container of an unlimited network is not affected; the host mapping and private addresses are refused; two networks that are not attached to each other stay unreachable from each other although both subnets are allowed, and a container on both reaches both; an IPv6 range is refused; and the table is back after every container stopped and the namespace was made anew. It needs the network once, to pull a small Alpine image.
