#!/usr/bin/env bash
# Installs podkit on a fresh Debian 13 host the way docs/install.md §1 to §4 say, over SSH, then
# makes the administrator and a team (podkit-e2e bootstrap). Runs as the setup of lab "debian".
#
# Deviations from the document, each because a script has no terminal and no registry:
#   - apt-get update first, and DEBIAN_FRONTEND=noninteractive for iptables-persistent.
#   - The firewall also accepts 8080, which the lab forwards to the host. The revert timer is
#     cancelled after a second SSH connection works, which is what the document asks a person to do.
#   - §2: the binaries come from bin/ by scp instead of `podman pull` and `podman cp`. The rename
#     into place is the document's.
#   - §3 and §4: files are written as root and handed to podkit, with the same modes. HOST=0.0.0.0
#     (the forwarded port reaches the guest's NIC, not its loopback), SETUP_TOKEN=$PODKIT_SETUP_TOKEN,
#     and no ACME_EMAIL.
set -euo pipefail

root() { $PROVA_SSH_SERVER "$@"; }

# §1 The host
root bash -s <<'SH'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update
mkdir -p /etc/systemd/resolved.conf.d
printf '[Resolve]\nLLMNR=no\nMulticastDNS=no\n' > /etc/systemd/resolved.conf.d/no-llmnr.conf
systemctl restart systemd-resolved
apt-get install -y podman uidmap passt curl ca-certificates git openssh-client iptables-persistent
useradd -m -s /bin/bash podkit
loginctl enable-linger podkit
printf 'net.ipv4.ip_unprivileged_port_start=53\n' > /etc/sysctl.d/50-podkit.conf
sysctl --system
SH

root bash -s <<'SH'
set -euo pipefail
nohup sh -c 'sleep 150; iptables -P INPUT ACCEPT; iptables -F; ip6tables -P INPUT ACCEPT; ip6tables -F' >/dev/null 2>&1 &
echo $! > /run/fw-revert.pid
for t in iptables ip6tables; do
  $t -F INPUT
  $t -A INPUT -i lo -j ACCEPT
  $t -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  $t -A INPUT -p tcp --dport 22 -j ACCEPT
  $t -A INPUT -p tcp -m multiport --dports 80,443,8080 -j ACCEPT
  $t -A INPUT -p udp --dport 443 -j ACCEPT
done
iptables  -A INPUT -p icmp -j ACCEPT
ip6tables -A INPUT -p ipv6-icmp -j ACCEPT
iptables -P INPUT DROP; ip6tables -P INPUT DROP
SH
root true
root bash -s <<'SH'
set -euo pipefail
kill "$(cat /run/fw-revert.pid)"; pkill -f 'sleep 150' || true
iptables -S INPUT; ip6tables -S INPUT
netfilter-persistent save
SH

# §2 The binaries, from bin/ instead of the image.
root install -d -o podkit -g podkit /home/podkit/podkit/staging
# shellcheck disable=SC2086
scp $PROVA_SSH_OPTS -P "$PROVA_NODE_SERVER_SSH_PORT" bin/podkit bin/podkit-agent-* bin/podkit-firewall-* \
	"root@$PROVA_NODE_SERVER_HOST:/home/podkit/podkit/staging/"

root env "SETUP_TOKEN=$PODKIT_SETUP_TOKEN" bash -s <<'SH'
set -euo pipefail
cd /home/podkit
uid=$(id -u podkit)
pk() { runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus HOME=/home/podkit "$@"; }
ls /run/user/$uid >/dev/null

chown -R podkit:podkit /home/podkit/podkit
pk bash -c 'mkdir -p ~/podkit/agents ~/.podkit/bin ~/.config/podkit ~/.local/share/podkit
  cp ~/podkit/staging/podkit ~/podkit/podkit.new
  cp ~/podkit/staging/podkit-agent-* ~/podkit/staging/podkit-firewall-* ~/podkit/agents/
  cp ~/podkit/agents/podkit-agent-x86_64 ~/.podkit/bin/podkit-agent.new
  mv ~/podkit/podkit.new ~/podkit/podkit
  mv ~/.podkit/bin/podkit-agent.new ~/.podkit/bin/podkit-agent'

# §3 Secrets and settings
pw=$(openssl rand -hex 24)
umask 077
cat > .config/podkit/db.env <<ENV
POSTGRES_PASSWORD=$pw
DATABASE_URL=postgres://postgres:$pw@127.0.0.1:5432/podkit
ENV
cat > .config/podkit/server.env <<ENV
DATABASE_URL=postgres://postgres:$pw@127.0.0.1:5432/podkit
AGE_SECRET_KEY=$(pk /home/podkit/podkit/podkit generate-key)
HOST=0.0.0.0
PORT=8080
DATA_DIR=/home/podkit/.local/share/podkit
LOCAL_AGENT_SOCKET=/home/podkit/.podkit/agent.sock
AGENT_BINARIES_DIR=/home/podkit/podkit/agents
SETUP_TOKEN=$SETUP_TOKEN
ENV

# §4 The services
umask 022
mkdir -p .config/containers/systemd .config/systemd/user
printf '[Volume]\n' > .config/containers/systemd/podkit-db.volume
cat > .config/containers/systemd/podkit-db.container <<'UNIT'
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
UNIT
cat > .config/systemd/user/podkit-agent.service <<UNIT
[Unit]
Description=podkit agent
Wants=podman.socket
After=podman.socket

[Service]
Environment=PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
ExecStart=%h/.podkit/bin/podkit-agent --data-dir %h/.podkit --podman-socket /run/user/$uid/podman/podman.sock
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
UNIT
cat > .config/systemd/user/podkit-server.service <<'UNIT'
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
UNIT
chown -R podkit:podkit /home/podkit/.config /home/podkit/.local /home/podkit/.podkit
chmod 600 .config/podkit/db.env .config/podkit/server.env

pk systemctl --user daemon-reload
pk systemctl --user enable --now podman.socket
pk systemctl --user start podkit-db.service podkit-agent.service podkit-server.service
pk systemctl --user enable podkit-agent.service podkit-server.service
SH

for _ in $(seq 60); do
	[[ "$(root curl -fsS 127.0.0.1:8080/health 2>/dev/null || true)" == ok ]] && break
	sleep 3
done
[[ "$(root curl -fsS 127.0.0.1:8080/health)" == ok ]]

exec bin/podkit-e2e bootstrap
