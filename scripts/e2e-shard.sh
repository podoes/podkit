#!/usr/bin/env bash
# Prints the `prova run` arguments of one shard of the VM lab: scripts/e2e-shard.sh <1..n> <n>.
# Every scenario the whole lab runs lands in exactly one shard. The weights are the measured
# seconds of the slow ones (report.json); every other scenario counts as 15.
set -euo pipefail
cd "$(dirname "$0")/.."

"${PROVA:-prova}" list --lab vm |
	while read -r id _; do
		# A member of a scenario set that no feature names is not part of the lab.
		if grep -qF "\"$id\"" prova.toml; then echo "$id"; fi
	done |
	awk '
		BEGIN {
			w["failover.edge"] = 400; w["sleep.wake.redeploy"] = 260; w["pitr.restore.garage"] = 250
			w["sleep.agent.restart"] = 215; w["proxy.switch.live"] = 150; w["smoke.templates"] = 95
			w["trusted.proxies.rootless"] = 85; w["tls.acme.pebble.edge"] = 80
			# Not measured yet.
			w["databases.upgrade.interrupted"] = 420; w["databases.upgrade.pitr"] = 360
			w["databases.upgrade.live"] = 200; w["databases.pooler.live"] = 130
			w["servers.containers.live"] = 130
		}
		{ print (($1 in w) ? w[$1] : 15), NR, $1 }' |
	sort -k1,1nr -k2,2n |
	awk -v want="$1" -v n="$2" '
		{
			best = 1
			for (k = 2; k <= n; k++) if (load[k] < load[best]) best = k
			load[best] += $1
			if (best == want) printf "--only %s\n", $3
		}'
