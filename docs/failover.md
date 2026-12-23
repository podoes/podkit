# Failover of stateless applications

An application can be set to **fail over**. When its server goes down, podkit starts it on another
server of its environment's pool (`docs/placement.md`) and the old copy, if it is still there, is
stopped. It is **off by default** and an explicit choice per application (the application's Failover & sleep page, or
`PUT /api/v1/teams/{team}/projects/{project}/applications/{app}/failover` with `{"mode": "auto"}`).

It is for applications that keep nothing on their server: a web app, an API, a worker. Everything
else stays where it is, and the team is told what stays (below).

## What it asks of an application

`auto` is refused, with every reason, when:

- the application has a **volume**: its data is on the server, so nothing could start elsewhere;
- its environment's **pool** does not hold at least two healthy servers, one of them its own;
- it is tied to its server in the ways a move refuses (a Tailscale sidecar, model or MCP links,
  user networks, a preview);
- the agent on its server does not keep a lease yet (it needs the agent that comes with this
  release; this is checked every 30 seconds).

Adding a volume to an application that fails over is refused.

## What happens when a server dies

```mermaid
sequenceDiagram
    participant C as Control plane
    participant A as Server A (agent)
    participant B as Server B
    C->>A: every 30 s: PUT /v1/lease (2 min, names the auto applications)
    Note over C,A: the path is cut
    Note over A: no renewal for 2 min: the agent stops the named containers itself
    Note over C: A is down (grace window, 3 min by default) and 2 min 30 s have passed since the last renewal
    C->>B: move (rebuild): build the commit that was live, or pull the image again
    Note over B: the application starts; the edge and the DNS follow the move
    Note over A: A answers again: probation, then its old container is removed
```

1. **The lease.** Every sweep the control plane renews a lease of 2 minutes on each agent. It names
   the applications on that server that fail over. An agent that is not renewed stops those
   containers itself, by its own clock, and does not start them again (not after a crash of the
   container, and not after the agent restarts, because the deadline is on its disk). Databases and
   everything not named are never touched. Each renewal also lists every application that lives on
   the server. When the control plane is back, a fenced container is started again if it is named or
   still lives there (failover was turned off meanwhile); one that lives elsewhere now stays stopped
   until podkit removes it. A renewal that fails is counted as if it had reached the agent, so the
   wait for a server starts over.
2. **Waiting.** A server is rescheduled only when it is `down` (`docs/server-health.md`: silent for
   its grace window, 3 minutes by default, and not held back by the team-wide guard) **and** at
   least 2 minutes 30 seconds have passed since the last renewal the agent answered, **and** a
   renewal after the application opted in named it. So the old copy has stopped itself before the new
   one starts, whatever the grace window is.
3. **The move.** podkit picks a server from the pool the way a new resource is placed
   (`docs/placement.md`; the spread or binpack the application was created with, else spread), among
   the servers that a move to would accept, then runs the ordinary move with the method *rebuild*:
   the old server cannot send its image, so the new server builds the commit that was live (a git
   source) or pulls the image reference again. A deployment of that commit follows on the new
   server. The move history and the audit log say *rescheduled from A to B because A was down for N
   min*.
4. **One decision.** Each application is decided once per outage, under a Postgres advisory lock,
   and a move is unique per application, so two sweeps or two control planes place it once. When no
   server can take it yet, the reason is shown on the Failover card and sent once as an alert, and
   podkit tries again every sweep. A move that fails leaves the application where it was and alerts;
   it is not retried in the same outage.
5. **When the server returns.** It is `recovering` for one sweep, then `healthy`. Then podkit removes
   the old container of every application a rebuild took elsewhere. An application that lives on
   the server again is left alone.

## What stays, and what you are told

When a server goes down the team gets one **Server down** alert that lists what failover is starting
elsewhere and what stays until the server is back: databases, models and stacks (never moved), and
applications with failover off. Move those from the server page (`docs/api.md`, moves) when the
server will not return.

## Limits

- **A control plane outage longer than the lease stops every application with failover on.** That is
  the price of never running two copies, and why it is opt-in. Applications with failover off, and
  everything else, are untouched.
- The lease length is fixed at two minutes.
- The agent's deadline is persisted as wall-clock time so a restarted agent cannot revive a fenced
  application; a clock set back by more than the lease while the agent is down would revive it.
- The new copy builds or pulls again: a build can fail, a tag can have moved, and it takes as long
  as a deploy. A git application is built at the commit that was live; the new server's agent must
  be able to pin a commit, or that server is passed over.
- Custom domains served by an edge (`docs/remote-routing.md`) follow the move at the next sweep; the
  new server needs a private address. Without an edge, DNS for custom domains must point at the new
  server, as with any move.
- An application with a deploy queued or running when its server died waits: it is refused as busy
  until that deploy ends.
- Traffic that was already on the old server is lost; there is no live migration.
- Replicas of one application across servers do not exist yet; an application runs on one server.
