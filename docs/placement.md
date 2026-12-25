# Server pools, placement and lent servers

A new application, database or stack goes on the server you pick. With a **pool** it can go on whichever
server of the environment fits, and a team can **lend** a server to another team.

## Pools

An environment has an optional pool: the servers a new resource may be placed on. Set it on the project's
environment page, or `PUT /api/v1/teams/{team}/projects/{project}/environments/{environment}/servers` with
`{"server_ids": [..]}`. Without a pool there is no Auto, and everything is picked by hand as before.

In a create form the server select gains two entries when the environment has a pool. Through the API leave
out `server_id` and send `placement`:

| `placement` | Picks |
|---|---|
| `pinned` (the default) | The `server_id` you send. |
| `spread` | The server with the lowest share of its memory reserved. |
| `binpack` | The fullest server that still fits. |

Sending both a server and `spread` or `binpack`, or neither, is refused. Ties go to the lower id, so the same
fleet gives the same answer. Existing resources stay `pinned`. A model stays where its weights were
downloaded.

## What counts as room

A server is a candidate when all of these hold, checked in this order:

1. its health is `healthy` (`docs/server-health.md`);
2. it is not draining;
3. it has a GPU, when the resource needs one;
4. its agent has reported its hardware;
5. the memory and CPU the resource asks for are still unreserved;
6. no more than 90 % of its RAM is in use at the latest sample.

**Reserved** is the sum of the limits of everything on the server, from every team: applications, databases,
models and stacks. A resource without limits counts as 256 MB and 0.25 core, and a stack counts as one such
resource however many services it has. When nothing is left the create fails and names the check that removed
the last server, for example "No server in the pool has 9000 MB and 0.25 CPU unreserved."

The choice is made once, when the resource is created. The resource page keeps the reasons ("Placed by spread:
...") and nothing moves it later; moving is a separate action (`docs/design/cluster.md`).

GPU: a model's `gpu` setting is its requirement. Applications, databases and stacks have no GPU support, so they
have no such requirement.

## Lending a server

The team that owns a server can lend it to another team by the other team's slug (the server's **Settings** tab, or
`POST /api/v1/teams/{team}/servers/{server}/grants` with `{"team_slug": ".."}`). The other team can then put
applications, databases, models and stacks on it, pin them there or include the server in a pool, and run,
stop and delete them. It cannot open a shell, change the firewall, bootstrap, drain, remove or lend on the
server, and it does not see who else the server is lent to. A server nobody lent is a 404 for everyone else.

Revoking a grant (`DELETE .../servers/{server}/grants/{team_id}`) does not move or stop anything. What the other
team already runs there keeps running and stays theirs to manage; they cannot place anything new. The answer
says how many resources that is.

The host itself, the `local` server, belongs to the instance administrator's teams only. A team made by anyone
else has no server until it adds a remote one or the administrator lends it `local` this way. A team the host is
lent to runs on the lender's host capacity, shares its proxy, and the lender can read what runs there. The proxy is the host's: switching it on one team's `local` server switches it on every team's, and a team made later starts on the one the others chose. Lend it
only to teams you trust ([registration](registration.md#who-creates-teams)). A team with no server sees "Add a
server, or ask the administrator to lend you one."

**Lending is trust.** The owning team operates the host. It can read what runs there, and the settings that
belong to a server apply to everything on it: its DNS providers (DNS-01 certificates and wildcards use the
owner's credentials, and the borrower's own providers are sent there too, see below), its metrics and its firewall. Retention and log forwarding stay each team's own
([logs on a shared server](api.md#logs-on-a-server-several-teams-share)). Lend a server only to a team you would give a shell on
it.

**DNS providers of a borrower.** A team with a grant on a server, or anything placed on it, has its own DNS providers sent to that
server's agent, so its wildcard and DNS-01 certificates are issued with its own credentials, next to the owner's. This is the
rule for every server (the host `local` included, where every administrator's team shares one agent). The borrower's DNS
credentials therefore reach the lender's host: the lender can read them there. They go away at the next sync after the grant is
revoked and the team has nothing left on the server. See [DNS challenge](dns-challenge.md).

Grants and pool changes are audited (`server.grant`, `server.grant_revoked`, `environment.pool`).
