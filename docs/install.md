# Install on one Linux host

This installs podkit, its database and its own agent on a single Debian host, as an ordinary user with
rootless Podman, behind Traefik with Let's Encrypt certificates. There is no installer yet: these are the steps, in
the order they were run on a VPS (Debian 13, Podman 5.4.2, 4 vCPU, 8 GB), with what each one is for.

What this was run on and what it proved:

| Checked on that VPS | Result |
|---|---|
| server, agent and database from the `ghcr.io/podoes/podkit` image | running as systemd user units |
| first deploy of an image on a fresh Traefik | deployed; routed once a domain was added |
| a certificate for one host over HTTP-01 | issued by Let's Encrypt, validates without `-k` |
| a wildcard `*.example.com` over DNS-01 with an RFC 2136 name server | issued by Let's Encrypt, validates |
| **Test** on that DNS provider | five steps passed, nothing left in the zone |

Not covered: a second server, podgate, backups to a remote target, running as root, a reboot. Upgrading was done
once, by hand (see the end).

## 1. The host

Run as root, once.

```sh
# A server that is not a workstation: no LLMNR (it listens on 5355 on every address).
mkdir -p /etc/systemd/resolved.conf.d
printf '[Resolve]\nLLMNR=no\nMulticastDNS=no\n' > /etc/systemd/resolved.conf.d/no-llmnr.conf
systemctl restart systemd-resolved

# Packages. iptables-persistent keeps the rules over a reboot.
apt-get install -y podman uidmap passt curl ca-certificates git openssh-client iptables-persistent

# The user podkit runs as. Linger lets its services run without a login and start at boot.
useradd -m -s /bin/bash podkit
loginctl enable-linger podkit

# An unprivileged user may bind 80 and 443 (and 53, if you run a name server below).
printf 'net.ipv4.ip_unprivileged_port_start=53\n' > /etc/sysctl.d/50-podkit.conf
sysctl --system

# Podman keeps a helper process of about 0.2 MB for each command podkit ran in a container, for 5 minutes by
# default. podkit runs several a minute, so that is about a hundred of them.
install -d -o podkit -g podkit /home/podkit/.config /home/podkit/.config/containers
printf "[engine]\nexit_command_delay = 10\n" > /home/podkit/.config/containers/containers.conf
```

Default-deny the inbound side, for IPv4 and IPv6. A fresh VPS usually has every chain on `ACCEPT`. Apply it with a
timer that undoes it, and confirm with a second SSH connection before you cancel the timer: a rule set that drops
your own session cannot be fixed from that session.

```sh
nohup sh -c 'sleep 150; iptables -P INPUT ACCEPT; iptables -F; ip6tables -P INPUT ACCEPT; ip6tables -F' >/dev/null 2>&1 &
echo $! > /run/fw-revert.pid
for t in iptables ip6tables; do
  $t -F INPUT
  $t -A INPUT -i lo -j ACCEPT
  $t -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  $t -A INPUT -p tcp --dport 22 -j ACCEPT
  $t -A INPUT -p tcp -m multiport --dports 80,443 -j ACCEPT
  $t -A INPUT -p udp --dport 443 -j ACCEPT
done
iptables  -A INPUT -p icmp -j ACCEPT
ip6tables -A INPUT -p ipv6-icmp -j ACCEPT   # without it IPv6 neighbour discovery stops
iptables -P INPUT DROP; ip6tables -P INPUT DROP
# From another terminal: ssh in again. Then:
kill "$(cat /run/fw-revert.pid)"; pkill -f 'sleep 150'
iptables -S INPUT; ip6tables -S INPUT      # look before you save
netfilter-persistent save
```

Every command below runs as `podkit`. From root, use `runuser` from the user's home, and give it the user's session,
or Podman falls back to a different cgroup manager and runtime directory than the one systemd uses:

```sh
cd /home/podkit
pk() { runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) \
  DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u podkit)/bus HOME=/home/podkit "$@"; }
ls /run/user/$(id -u podkit)      # empty or missing: linger is not active
```

## 2. The binaries

The image holds the server and the agents. Copy them out; the host does not need the image to run them.

Pick the release to install. Each `vX.Y.Z` tag publishes `ghcr.io/podoes/podkit:X.Y.Z`; `:latest` is the newest
release and `:main` is the unreleased tip, which this guide does not use.

```sh
PODKIT_VERSION=0.3.0
pk podman pull ghcr.io/podoes/podkit:$PODKIT_VERSION
pk env PODKIT_VERSION=$PODKIT_VERSION bash -c 'mkdir -p ~/podkit/agents ~/.podkit/bin ~/.config/podkit ~/.local/share/podkit
  c=$(podman create ghcr.io/podoes/podkit:$PODKIT_VERSION)
  podman cp $c:/bin/podkit ~/podkit/podkit.new
  podman cp $c:/usr/lib/podkit/agents/. ~/podkit/agents/
  podman rm $c
  cp ~/podkit/agents/podkit-agent-x86_64 ~/.podkit/bin/podkit-agent.new
  mv ~/podkit/podkit.new ~/podkit/podkit
  mv ~/.podkit/bin/podkit-agent.new ~/.podkit/bin/podkit-agent'
```

Both binaries go in under a temporary name and are renamed into place. Copying straight over a running binary
fails with `Text file busy`; a rename works while the old one runs, so this block is the same for a first install
and an upgrade.

To tell which build is installed or running, ask the binaries. `--version` (or `-V`) prints the version and exits
before any configuration is read, so it is safe on a host that is serving:

```sh
pk /home/podkit/podkit/podkit --version                 # podkit 0.3.0
pk /home/podkit/.podkit/bin/podkit-agent --version      # podkit-agent 0.3.0
pk /home/podkit/podkit/agents/podkit-firewall-x86_64 --version
```

The image carries the same version, and the commit it was built from, as OCI labels:

```sh
podman image inspect ghcr.io/podoes/podkit:$PODKIT_VERSION \
  --format '{{index .Labels "org.opencontainers.image.version"}} {{index .Labels "org.opencontainers.image.revision"}}'
```

The version is the release number; two builds of `:main` share it, so for those compare the `revision` label.
Images published before these labels were added have neither.

## 3. Secrets and settings

`~/.config/podkit/db.env` and `server.env`, both mode `0600`:

```sh
# db.env
POSTGRES_PASSWORD=<random>
DATABASE_URL=postgres://postgres:<the same>@127.0.0.1:5432/podkit

# server.env: the DATABASE_URL line from db.env, and
AGE_SECRET_KEY=AGE-SECRET-KEY-PQ-1...      # see below
HOST=127.0.0.1                             # reach the dashboard over an SSH tunnel until the admin exists
PORT=8080
DATA_DIR=/home/podkit/.local/share/podkit
LOCAL_AGENT_SOCKET=/home/podkit/.podkit/agent.sock
AGENT_BINARIES_DIR=/home/podkit/podkit/agents
ACME_EMAIL=you@example.com                 # without it custom-domain HTTPS is off
SETUP_TOKEN=<random, 32+ characters>       # the first account needs it; unset, a random one is in the log
# Once a proxy or relay on this host is in front of podkit (docs/trusted-proxies.md):
# TRUSTED_PROXIES=127.0.0.1
```

To let people reset a forgotten password by email, also set `SMTP_HOST`, `SMTP_FROM` and `PUBLIC_URL` (and `SMTP_PORT`,
`SMTP_SECURITY`, `SMTP_USERNAME`, `SMTP_PASSWORD` as the relay needs): see [registration](registration.md).

`PUBLIC_URL` is left unset on purpose. It is the address git providers (push webhooks) and emailed invite links use to reach the
dashboard, and nothing here routes a domain to it: the dashboard listens on `127.0.0.1` only. Until you serve it
on a domain, deploys are manual and an invite's link is shown once for you to send yourself
([registration](registration.md), `public_url` in [config.default.toml](../config.default.toml)).

`AGE_SECRET_KEY` encrypts every secret podkit stores (see [secrets](secrets.md)). **Keep a copy of it somewhere
else.** Without it every secret in the database is unreadable. Make one with the binary from step 2; it needs no
configuration, and prints the key on stdout:

```sh
~/podkit/podkit generate-key
```

A classic `AGE-SECRET-KEY-1...` from `age-keygen` works too.

## 4. The services

Postgres as a Quadlet, in `~/.config/containers/systemd/podkit-db.container` (and an empty
`podkit-db.volume` holding `[Volume]`):

```ini
[Unit]
Description=podkit database

[Container]
Image=docker.io/library/postgres:18-alpine
ContainerName=podkit-db
EnvironmentFile=%h/.config/podkit/db.env
Environment=POSTGRES_DB=podkit
Volume=podkit-db.volume:/var/lib/postgresql
PublishPort=127.0.0.1:5432:5432
HealthCmd=pg_isready -U postgres
HealthInterval=10s

[Service]
Restart=always

[Install]
WantedBy=default.target
```

The agent and the server, in `~/.config/systemd/user/`:

```ini
# podkit-agent.service  (the same unit podkit writes when it bootstraps a remote server)
[Unit]
Description=podkit agent
Wants=podman.socket
After=podman.socket

[Service]
Environment=PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
ExecStart=%h/.podkit/bin/podkit-agent --data-dir %h/.podkit --podman-socket /run/user/1001/podman/podman.sock
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
```

```ini
# podkit-server.service
[Unit]
Description=podkit server
Wants=podkit-agent.service podkit-db.service
After=podkit-agent.service podkit-db.service

[Service]
EnvironmentFile=%h/.config/podkit/server.env
ExecStart=%h/podkit/podkit
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
```

Replace `1001` with the uid of `podkit`. Then:

```sh
pk systemctl --user daemon-reload
pk systemctl --user enable --now podman.socket
pk systemctl --user start podkit-db.service podkit-agent.service podkit-server.service
pk systemctl --user enable podkit-agent.service podkit-server.service
```

## 5. The first account

```sh
ssh -L 18080:127.0.0.1:8080 you@host         # then open http://127.0.0.1:18080
```

Register with the `SETUP_TOKEN` (see [registration](registration.md)); create a team, and the host appears as the
server `local` (only the administrator's teams get it, see [registration](registration.md#who-creates-teams)). Deploy anything. With no custom domain nothing is on 80 or 443 yet except Traefik, which answers
404 to a host it does not know. Serving the dashboard itself on a domain is not set up here
([Tailscale](tailscale.md) covers putting it on a tailnet; [dashboard-access](dashboard-access.md) describes a socat relay behind Traefik).

The address podkit generates for an application on `local` is built from `127.0.0.1`
(`<app>.127-0-0-1.sslip.io`) until the server is told the address it is reached at from outside, so it cannot work
from anywhere else. Set it on the server's **Settings** tab (**Public address**) or with
`PUT /api/v1/teams/{team}/servers/{server}/address` and `{"address": "203.0.113.7"}`; the generated names then use it
(`<app>.<address>.sslip.io`). An application takes its generated name into its Traefik router when it is deployed, so
redeploy it after setting the address: until then the name answers `404` and its uptime check shows as down. No uptime
check is made for a generated name that podkit's own requests would be
refused ([outbound](outbound.md)): the loopback name, a private (LAN) address while `outbound_private` is `deny`
(it is `allow` by default on a single-owner install, so a homelab's LAN address keeps its check), or a reserved range
such as the documentation addresses. Use a domain for anything real.

## 6. A host over HTTP-01

Point an A record at the host (DNS only, not a proxy), add the domain to the application and deploy. The certificate
was issued within seconds of the deploy that added the route. Plain HTTP requests for the domain are
sent to HTTPS (`301`): **Send HTTP to HTTPS** in the application's access rules is on by default and can be turned
off there, after which plain HTTP requests for the domain answer `404`, not the app. The generated `sslip.io` name
has no certificate and stays on HTTP.

## 7. A wildcard over DNS-01

A wildcard needs a name server podkit can write TXT records to ([DNS challenge](dns-challenge.md)). If your DNS
host does not do RFC 2136 (Cloudflare does not), run a small authoritative server for one subdomain and delegate it.
This is what ran on the VPS, with Knot:

At the DNS host, for `podkit.example.com`: an `NS` record `podkit` pointing at `ns.example.com`, and an `A` record
`ns` pointing at the host, **DNS only**. A name inside the delegated zone would need glue; this one does not. Remove
any record named `podkit` that was there before: the delegation replaces them.

`~/knot/conf/knot.conf` (0600) and `~/knot/zones/podkit.example.com.zone`. **Mount the two directories, not the
files**: Knot replaces the zone file on every update, which a single-file mount refuses, and a replaced config
file leaves the container reading the old one.

```yaml
server:
    listen: 0.0.0.0@53
log:
  - target: stdout
    any: info
key:
  - id: acme.
    algorithm: hmac-sha256
    secret: <base64, 32 random bytes>
acl:
  - id: acme_update
    key: acme.
    action: update
    update-type: [TXT]
    update-owner: name
    update-owner-match: pattern
    update-owner-name: ["_acme-challenge", "_acme-challenge.*", "_acme-challenge-podkit-test"]
zone:
  - domain: podkit.example.com
    storage: /storage
    file: podkit.example.com.zone
    acl: acme_update
```

The key can then write challenge TXT records and nothing else: not an `A`, not an `NS`, not another name. A
leaked secret (it is stored in podkit's database and on every agent) cannot move your site. In Knot's `pattern`
match a `*` is a whole label, so `_acme-challenge*` matches nothing; the list above passes the apex and
`_acme-challenge.<label>` (a wildcard for a subdomain) and the test name of the Test button, and refuses
`other` and `x._acme-challenge`.

```text
$ORIGIN podkit.example.com.
$TTL 300
@ IN SOA ns.example.com. hostmaster.example.com. 1 7200 1800 1209600 300
@ IN NS ns.example.com.
@ IN A <the host>
* IN A <the host>
```

`~/.config/containers/systemd/podkit-knot.container`:

```ini
[Container]
Image=docker.io/cznic/knot:latest
ContainerName=podkit-knot
Network=podkit
NetworkAlias=ns.example.com
Exec=knotd -c /config/knot.conf
Volume=%h/knot/conf:/config:ro,Z
Volume=%h/knot/zones:/storage:Z
PublishPort=<the host's address>:53:53/tcp
PublishPort=<the host's address>:53:53/udp

[Service]
Restart=always

[Install]
WantedBy=default.target
```

Open 53 (TCP and UDP) in the firewall. Bind to the host's address, not `0.0.0.0`: `systemd-resolved` already holds
`127.0.0.53:53`. In podkit add a DNS provider: RFC 2136, server `ns.example.com:53`, the key name `acme.`,
`hmac-sha256` and the secret, for the zone `podkit.example.com`; use **Test** on the provider; then add the domain
`*.podkit.example.com` with that provider.

### A name server on the same host

With rootless Podman (measured on 5.4.2, bridge networks), **a container cannot reach the host's own address**, not
even `sshd` on port 22, and not a published port. The cause is how rootless networking is set up: its network
command is `pasta`, which copies the host's addresses into the rootless network namespace
(`podman unshare --rootless-netns ip -4 addr` lists the VPS's public address on its `eth0`), so a connection to that
address from a container is answered inside the namespace, where nothing listens. Traefik runs in a container, and
writes the TXT record through the provider's server address. With the name server on the same host that failed
(`could not find the start of authority … connection refused`). Traefik's check that the record propagated asks the
zone's name servers at their public addresses, which a container cannot reach either; that second failure was not
observed on its own. Giving Knot the **network alias of its own
public name** on the `podkit` network, as above, fixes both: a container resolves `ns.example.com` to Knot's
address on that network, while the host, and the agent, and everything else resolve it publicly. Use that same name as
the provider's server. Traefik is on two networks (`podkit` and the environment's); a container attached to both
resolved `ns.example.com` to Knot's address in either order, and Knot answered authoritatively. A name server on
another host needs none of this.

### The caller's address, rootless

With rootless Podman (measured on 5.4.2, Debian 13), a container on a network podkit creates sees **its own
address** as the caller of every published port, not the visitor's: rootless port forwarding hands the connection to
the network namespace from inside. Traefik and podgate then forward `X-Forwarded-For` and `X-Real-Ip` set to their
own address. Everything keyed on the caller is affected: the `ipallowlist` middleware matches nobody, the rate limit is
one bucket for all callers, and the application's own logs show one address. **rootful Podman has no such problem.**
**Podman 6 can keep the address** with one setting, and podkit proves it (`trusted.proxies.rootless`); what it is and
how to switch it on is in [trusted-proxies.md](trusted-proxies.md#the-application-side-rootless-podman). podkit
does not change that setting itself: it applies only when the rootless network namespace is made, so every container
has to stop first. The dashboard says it on the server's page, and warns where it matters (Access rules of an
application on a rootless server).

**On Podman 5, the forwarder keeps the address**: HAProxy on the host, set up as in
[trusted-proxies.md](trusted-proxies.md#the-forwarder-podman-5). Only Traefik is replaced, once.

On Podman 5, measured with scratch containers on spare ports (a `traefik/whoami` behind a Traefik, reached from
another host), not on the production proxy ports: a `pasta_options` entry in the user's `containers.conf` that
forwards a host port straight into the rootless namespace, for example `-t 8080:18080` with the proxy published as
`-p 18080:80`, kept the visitor's address (`X-Forwarded-For` was the real one). It was not made automatic because it
only takes effect when the rootless network namespace is created, so every container has to stop first; the forwarded
host ports have to be known in advance; and the proxy is then also reachable on the unforwarded port, without the
address. Running the proxy with `--network pasta` in place of, or next to, the `podkit` network is not possible:
Podman refuses `pasta` together with a bridge network.

Another `pasta_options` set,
`["--address", "10.77.0.2", "--netmask", "24", "--gateway", "10.77.0.1", "--no-copy-addrs", "--no-copy-routes"]`, makes
the host's own addresses reachable from a container (`sshd`, port 80 and 53 on the public address answered;
outbound HTTPS still worked), which is what the same-host name server above needs. It does not keep the caller's
address on its own, it applies to the whole rootless namespace only after a restart of every container, and a
`PublishPort` bound to the host's public address was not tried under it. It is a choice for whoever runs the host.

### Rootless DNS state

Rootless Podman keeps one aardvark-dns file per network in `$XDG_RUNTIME_DIR/containers/networks/aardvark-dns/`.
When several containers of one network were removed at the same moment, netavark could lose an update and leave
that file behind for good (netavark issue 1528). Once no container was left, the next one on a network with DNS did
not start (`Cannot assign requested address`, or `Address already in use`) until the file was removed or the host
rebooted. The agent now removes the containers of one network one at a time. And before it creates a container
on a rootless server that has none, and when it starts, it removes the files of networks Podman no longer lists.
A file of a network that exists is never touched. It proves this with the scenario `rootless.dns.recovery`.

### Switching the proxy

A server's **Settings** tab and `PUT /api/v1/teams/{team}/servers/{server}/proxy` ([api](api.md)) switch Traefik for
podgate and back. Both proxies bind ports 80 and 443, so the new one cannot start while the old one runs. Everything
the proxy serves is unreachable in between: the routed applications and, when it is served by that proxy, the dashboard
itself. Measured on the VPS (v0.1.7, Traefik to podgate and back, image already on the host): 10.0 to 11.0 seconds going
to podgate and 11.0 to 11.5 seconds coming back, across whoami, the wildcard, the dashboard and the HTTP redirect (the
shortest, 10.0 s, is the redirect going to podgate; the longest, 11.5 s, the redirect coming back). An agent that reports
`detached-proxy-switch` pulls a missing image before it removes the old proxy, so the window does not include the
download; a switch that needed one was not measured.

**What was proven live, and for which agent.** Sending Traefik to podgate through the dashboard URL that Traefik
serves (`https://dash.<domain>`): the request was reset after about 10.6 seconds, the switch completed anyway, the
`Switching` marker cleared and the server ended with podgate and its provider running. That was an agent that
reports the `detached-proxy-switch` health feature (0.1.7): only such an agent finishes a setup its caller gave up
on, and only such an agent pulls the new image before it removes the old proxy. An agent without the feature stops the
setup with the connection and removes the old proxy before it knows the new image is there: the control plane logs a
warning when it starts a switch on one, and the status sync finishes an interrupted switch at its next check (every 30
seconds, as soon as the agent answers). Upgrade the agent first, or send the switch through the SSH tunnel of step 5
(`127.0.0.1:8080`), which does not go through the proxy.

The control plane runs the switch on its own task and marks the server as switching until the agent has set the new
proxy up. A control plane that stops in the middle, or an agent that fails, leaves the mark, and the status sync
finishes the switch. The server's **Settings** tab shows **Switching** meanwhile; reload it once the proxy is back. A second switch
while one runs on the host answers `409`: servers that share a host share its proxy, so the claim is per host.

**What only an agent from this change (0.1.8 and later) does.** A 0.1.7 agent also reports `detached-proxy-switch`, but
it has none of the following:

- It refuses a configuration it cannot run (a private entrypoint on a taken port, a DNS provider it does not hold, two
  providers for one zone, a tunnel it cannot place) before it removes anything, and the old proxy keeps running. A 0.1.7
  agent still removes the old proxy first for those.
- It bounds the pull: a registry that sends nothing for 60 seconds, or a pull that takes more than 10 minutes, ends the
  switch with an error and leaves the old proxy running. A 0.1.7 agent waits for the registry without a limit.
- It answers the status sync with `409` while a setup runs, instead of queueing the sync's call behind it. A 0.1.7
  agent queues it.

One proxy setup runs at a time on an agent, and a deploy that routes a service sets the proxy up too, so a deploy waits
behind a setup that is in its pull: up to 10 minutes with a slow or hung registry, until the pull gives up. The status
sync does not wait that long for any agent: it gives up after 30 seconds (the setup goes on) and asks again at its
next check.

**What is not rolled back.** The checks above cover what can be known before the old proxy goes. If creating or
starting the new proxy then fails (a port that something else holds, for example), the old proxy is already gone, and the
host has no proxy until a setup succeeds. Nothing puts the old one back. A marked switch is retried by the 30 second
status sync; a deploy's own setup fails that deploy, and the next routed deploy or sweep tries again.

**Unreachable agent.** A choice stored while the agent does not answer (or the server is not active) has no marker and
is not finished by the status sync: it takes effect when the next deploy that routes a service sets the proxy up. Switch
again once the agent is back to apply it at once.

**The dashboard host under podgate.** The switch back to Traefik can go through the public dashboard URL only when
podgate routes the dashboard host, which depends on the relay of [dashboard-access](dashboard-access.md). With
podgate as the proxy and a wildcard DNS-01 application in the same zone, the relay's own HTTP-01 route disagrees with the
wildcard's challenge, podgate refuses that pair (`tls_policy_conflict`), and the wildcard application answers for
the dashboard host: in the v0.1.7 run the switch back to Traefik sent to `https://dash.<domain>` was answered by that
application, and it had to go through `127.0.0.1:8080`. Give the relay container the two labels
`podgate.tls=acme` and `podgate.tls.challenge=dns-01` and recreate it
([dashboard-access](dashboard-access.md#under-podgate)): Traefik ignores them. Until the relay has them, use the SSH
tunnel for the switch back.

There is no zero-downtime switch.

## 8. What to keep

- `server.env` (above all `AGE_SECRET_KEY`), `db.env`, the TSIG secret and `~/knot/`.
- The database: the `podkit-db` volume. podkit can also dump its own database on a schedule to a backup target;
  the dump is sealed with the age key and useless without `AGE_SECRET_KEY`, which is never part of it. `podkit
  restore-control-plane` puts a dump back into an empty database. Neither was exercised here.

## Limits of this page

It was run once, by hand, on one host. Nothing here updates podkit: to move to a newer release, set `PODKIT_VERSION` to it, repeat
step 2 (pull, then the copy-and-rename block) and restart the units, agent first, then the server, as in step 4
(`pk systemctl --user restart podkit-agent.service podkit-server.service`); upgrading was not exercised.
