# Where a request comes from (`TRUSTED_PROXIES`)

The audit log, the sign-in throttles and the "add my IP" button all use one answer for "who is
calling": the **socket peer's address**. `X-Forwarded-For` and `Forwarded` are believed only when
the peer is in `TRUSTED_PROXIES`, a comma-separated list of addresses or ranges (for example
`127.0.0.1, 172.18.0.0/16`). It is empty by default, so on a homelab where people reach podkit
directly nobody can write a different address into the audit log by sending a header.

Set it when a reverse proxy sits in front of podkit (Traefik, Caddy, nginx): list that proxy's
address as podkit sees it. podkit then reads the forwarded chain from the right and takes the first
address that is not a trusted proxy, so a client cannot prepend a fake one. An invalid entry stops
podkit from starting.

This includes a proxy or relay on the same machine, such as `tailscale serve` or the
[dashboard relay](dashboard-access.md). Without the setting, every session and every audit entry says
`127.0.0.1`, and everybody shares one sign-in limit. Set `TRUSTED_PROXIES=127.0.0.1` in `server.env` and
restart podkit. Any process on that machine can then claim another address, so do it only where you
trust what runs there.

podkit never trusts a proxy by itself. When a page reaches the instance administrator through one that is
not in the list, **Account → Sign-in and security** names the address to add. Sessions that are already open keep the
address they were opened from.

## The application side: rootless Podman

The list above is about the address podkit's own server sees. The applications podkit runs have the same
question, and under **rootless Podman** the answer is wrong by default: Podman's rootless port forwarder
(`rootlessport`) hands every connection to a published port to the container from inside the host's network
namespace. The ingress (Traefik or podgate) is published on the `podkit` network, so it sees its own container
address as the caller. It then writes that address into `X-Forwarded-For` and `X-Real-Ip`, and every application behind
it is told the same address for every visitor:

- an `ipallowlist` (access rules) matches nobody, and a refuse list never matches;
- a per-address rate limit is one bucket shared by all callers;
- the application's own logs, throttles and geo rules see one address.

Rootful Podman is not affected.

**What to do.**

1. **Rootful Podman**, where you can run it. Nothing to set.
2. **Podman 6 or later** (with a `passt` that ships `pesto`, 2026-05-07 or newer): in the `podkit` user's
   `~/.config/containers/containers.conf` set

   ```toml
   [network]
   rootless_port_forwarder = "pasta"
   ```

   Podman reads it when the rootless network namespace is made, so stop every container first (stop `podkit-agent`,
   `podman rm -af`, start the agent again; the ingress and the applications are made again by the next deploy).
   Podman marks the setting experimental. On Podman 5 only a `pasta_options` port forward kept the address, and only
   for fixed host ports; see [install.md](install.md#the-callers-address-rootless).
3. **Podman 5 on a rootless host.** Set up [the forwarder](#the-forwarder-podman-5), or move to rootful Podman or
   Podman 6.

podkit shows this on the server's page: a rootless server says what its ingress tells the applications, and names
the setting when its Podman is 6 or later. The access rules form warns when an allow list, refuse list or rate limit
is set on a rootless server.

### The forwarder (Podman 5)

HAProxy runs on the host, outside Podman, so it sees each visitor's address. It passes the address to Traefik with the
PROXY protocol, through a socket that only the `podkit` user can open. The `podkit-forwarder` container carries the
connection to Traefik from a fixed address, and Traefik believes that address alone: a visitor or another container
that claims an address is not believed.

A firewall rule hands visitors of ports 80 and 443 to HAProxy. The rule exists only while HAProxy runs. When HAProxy or
the container stops, visitors reach the ports Podman publishes, and all have one address again. Containers that call
the server's public address, and the host itself, always use the published ports.

It works with Traefik, not with podgate. The files are in [`deploy/forwarder`](../deploy/forwarder); they expect the
user `podkit`, its data in `/home/podkit/.podkit`, and the ingress on ports 80 and 443.

1. As `podkit`, turn it on, then deploy any application with a domain. That deploy replaces Traefik once, which
   interrupts every site on the server for a few seconds:

   ```sh
   mkdir -m 700 ~/.podkit/forwarder
   ```

   Both `http.sock` and `https.sock` are in that directory once Traefik believes the forwarder.
2. If the server's firewall drops what it does not know, allow TCP 18080 and 18443. A visitor who uses those ports
   directly reaches the same applications.
3. As root, install HAProxy and start the forwarder. Open connections stay open:

   ```sh
   apt install haproxy nftables
   systemctl disable --now haproxy
   install -D -m 0644 -t /etc/podkit-forwarder haproxy.cfg redirect.nft
   install -m 0644 podkit-forwarder.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now podkit-forwarder
   ```

4. Open an application from two networks and compare the addresses it is told.

To go back, run `systemctl disable --now podkit-forwarder`. To turn it off in podkit as well, remove
`~/.podkit/forwarder` and deploy an application with a domain.

**Proof.** The scenario `trusted.proxies.rootless` runs in the lab on a rootless server with Podman 6: an application
(`traefik/whoami`) behind the `podkit` network is called from another node. With the default forwarder the
`X-Forwarded-For` it receives is not the caller's address. After `rootless_port_forwarder = "pasta"` is set and the
containers are made again, it is the caller's.

`trusted.proxies.forwarder.debian` follows the steps above on Debian 13 with Podman 5, over HTTP on port 80. A visitor
from outside the machine, who also claims another address in the request, is seen under the real one. After HAProxy
stops, the application still answers, without the visitor's address. Port 443 is not covered there.

The live test `only_the_forwarder_names_the_visitor` sends the PROXY
protocol through the forwarder's socket: the application is told the visitor's address, and a container that sends the
same to Traefik is not believed.
