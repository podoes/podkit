# Server health

A server's **status** (`pending`, `active`, `unreachable`) flips on one failed check. Its **health** does
not: it says whether the server answers over time, so that something can later react to a server being
down. Placement reads it (`docs/placement.md`) and failover reacts to `down` (`docs/failover.md`); it is also
shown, audited and readable through the API.

## The states

podkit asks each server's agent every 30 seconds.

| State | Meaning | Next |
|---|---|---|
| `healthy` | Answered the last check. | One missed check makes it `suspect`. |
| `suspect` | Missed a check. | An answer makes it `healthy`. No answer for the **grace window** makes it `down`. |
| `down` | Nothing has answered for the grace window. | An answer makes it `recovering`. |
| `recovering` | Answered after being down: on probation. | One more answer makes it `healthy`; a miss makes it `down` again. |

A server that has never answered has no health yet. The grace window is counted from the last answer. It
is 3 minutes by default and 1 to 30 minutes per server, so a restarted agent or a dropped tunnel does not
count as an outage.

Every change of state is written to the audit log (`server.health`, actor `system`) and the last few are
listed on the server's **Settings** tab.

## When most of a team is out of reach at once

If more than half of a team's servers miss the same check, the fault is more likely between podkit and the
servers than in them. None of them is marked `down`: they stay `suspect`, the server page says so, and the
team gets one alert, "Servers are out of reach together" (a notification rule can route it). They go down
if they are still silent once the others answer again.

- The rule needs at least two servers. A lone server has nobody to be compared with and goes down after its
  grace window like any other.
- Half is not more than half: two silent servers out of four are a real outage and are marked down.

## The private address

Each server can have a **private address**, the IP other servers reach it at (a LAN or VPC address). It is
not used yet; routing between servers will read it (#247). It must be an IP address, not a name, and not a
wildcard or multicast address; two servers of a team cannot share one. Loopback addresses are accepted so
that tests can run several "servers" on one machine.

## Where to see and change it

- **Server page** (Overview): the state and since when, when it last answered, the private address, a form
  for the private address and the grace window (needs `update server`), and recent changes.
- **Servers list**: a badge beside the status.
- **API**: `GET /api/v1/teams/{team}/servers` returns `health`, `health_since`, `last_seen_at`,
  `health_held_since`, `failover_grace_s` and `private_address` for each server.
  `PUT /api/v1/teams/{team}/servers/{server}/availability` takes `private_address` (`""` clears it) and
  `failover_grace_s`; a value left out is kept.

## Existing servers

When this was added, every active server started as `healthy` and every unreachable one that had an agent
as `suspect`, both from that moment. An unreachable server is therefore marked `down` one grace window
after the upgrade, if it is still silent.
