#!/usr/bin/env bash
# Prints the `prova run` arguments of one shard of the VM lab: scripts/e2e-shard.sh <1..n> <n>.
# Every scenario the whole lab runs lands in exactly one shard. The weights are the measured
# seconds of the slow ones (report.json); every other scenario counts as 5.
set -euo pipefail
cd "$(dirname "$0")/.."

"${PROVA:-prova}" list --lab vm |
	while read -r id _; do
		# A member of a scenario set that no feature names is not part of the lab.
		if grep -qF "\"$id\"" prova.toml; then echo "$id"; fi
	done |
	awk '
		BEGIN {
			w["failover.edge"] = 417; w["sleep.wake.redeploy"] = 266
			w["databases.upgrade.interrupted"] = 262; w["databases.upgrade.pitr"] = 246
			w["sleep.agent.restart"] = 229; w["pitr.restore.garage"] = 224
			w["proxy.switch.live"] = 146; w["databases.pooler.live"] = 119
			w["domains.repoint.live"] = 91; w["databases.upgrade.live"] = 91
			w["secrets.openbao.rotate"] = 85; w["sandboxes.live"] = 84
			w["sandboxes.allowlist.live"] = 84; w["smoke.templates"] = 82
			w["up.deploy.live"] = 73; w["apps.requests.live"] = 72
			w["fleet.game_panel"] = 40; w["trusted.proxies.rootless"] = 72; w["canvas.volume.mounts"] = 70
			w["canvas.batch.apply"] = 69; w["buckets.live"] = 62; w["canary.promote.live"] = 61
			w["tls.acme.pebble.edge"] = 60; w["dns.paths.podgate"] = 57
			w["servers.containers.live"] = 56; w["bundle.roundtrip"] = 55
			w["deployments.predeploy.live"] = 50; w["servers.remote.rootless"] = 49
			w["logs.forwarding.teams"] = 43; w["cli.daily.live"] = 38
			w["servers.remote.rootful"] = 34; w["templates.paths.podgate"] = 32
			w["egress.limit.live"] = 32; w["rootless.dns.recovery"] = 27
			w["databases.dataview.live"] = 26; w["tls.acme.pebble.traefik"] = 24
			w["autodeploy.forgejo"] = 24; w["iac.podgate"] = 23
		}
		{ print (($1 in w) ? w[$1] : 5), NR, $1 }' |
	sort -k1,1nr -k2,2n |
	awk -v want="$1" -v n="$2" '
		{
			best = 1
			for (k = 2; k <= n; k++) if (load[k] < load[best]) best = k
			load[best] += $1
			if (best == want) printf "--only %s\n", $3
		}'
