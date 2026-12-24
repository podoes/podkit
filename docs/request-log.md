# Request log

podkit can record each request the proxy serves an application: which paths returned the 502s, and how long they took. It is off by default, because paths and client addresses can be personal data. Switch it on under **Requests** on the application, or with `PUT …/applications/{id}/requests/settings`. Changing it needs `update application`; reading needs `read application`.

The proxy starts recording an application from its **next deploy**. Switching off stops new lines at once; the lines already stored stay until their retention.

## What is stored

| Stored | Never stored |
|---|---|
| time, method, host, path, status, duration, response body size, the proxy's router | request and response headers, bodies, cookies, `Authorization` |
| the client's address, as you choose | user names or passwords in the address, URL fragments |
| the query string, only if you switch it on | |

The client address is **cut to its network** by default (IPv4 to /24, IPv6 to /48), or kept in full, or left out. Behind another proxy it is the address that proxy reported. Control characters and text-direction characters in a path are percent-encoded before they are stored.

A token without `read:sensitive` sees no query strings and cannot search inside them.

## The guarantee about the server's disk

Traefik writes its access log, with the unmasked path and address, only into a 16 MiB `tmpfs` inside its own container: memory, not the disk (the kernel may swap it, if the server has swap). Only that container, the agent's user and root can read it. Only routers of applications with the log on write to it. While any application logs, the agent keeps one shell loop running in the Traefik container and takes the lines through it every two seconds, drops the query string and masks the address as the application says, and only then writes to its data directory, readable by the agent's user alone. When the agent is down or slow, the `tmpfs` fills and further lines are dropped; requests are served as usual.

An application that was switched off and not yet deployed still makes Traefik write its lines into memory. The agent discards them.

## Retention and size

Lines are kept for 24 hours unless you choose otherwise, at most 7 days. Each server also has a size cap for request logs, 256 MB unless the team sets another under **Logs** (retention and forwarding). The agent deletes the oldest files first, also while the control plane is unreachable. A search never returns a line older than the retention; the file holding it may outlive it by up to an hour.

Deleting the application deletes its lines on the control plane's next check of the server. A server that cannot be reached then keeps them until their retention. Lines stay on the server that recorded them: moving an application to another server, or a failover, drops them at that check. The stored bytes count towards the team's disk quota.

## Servers several teams share

Every team's `local` server is the same machine with one agent, and so are two teams' rows for the same remote host. Each team reads only its own applications. The size cap there is the largest request log cap among those teams (256 MB for a team that set none). The agent holds one log forwarding target for the machine, so request lines are forwarded only while exactly one of those teams has forwarding set up, and only that team's lines.

## Searching

The Requests tab and `GET …/applications/{id}/requests` filter by `status` (`5xx`), `method`, `path` (prefix), `min_ms`, `q` (text) and `since`/`until` in milliseconds. A search returns the newest 200 matches (`limit`, at most 2000) with figures over all of them: count, 5xx, p50, p95 and the busiest path. It reads at most 256 MiB or ten seconds and says when it stopped early. The live tail asks again every two seconds and ends after an hour, or when you lose access. Times on the page are UTC.

MCP offers the same search of the last hour as the resource `podkit://projects/{project_id}/application/{id}/requests`.

## Forwarding

With [log forwarding](api.md) set up, request lines go out the same way, one JSON object per line with the stream `request`. Only lines of applications owned by the server's team are forwarded: an application on a server lent to another team stays out of the lender's backend.

## Which servers

* **Traefik** only. A server running podgate refuses the switch: podgate turns its access log on for every application or none, and podkit will not record applications that did not ask.
* The server's agent must be new enough; otherwise the switch is refused with the agent's version.
* On a server set up before this version, updating the agent **replaces the Traefik container once** (it gains the log settings), which interrupts connections for a moment, as other proxy changes do. Switching a log on or off later never restarts the proxy.
* An application served through another server's proxy (its edge) is recorded by its own server, where its containers run.
* Compose stacks have no request log.
* A preview or a cloned environment is an application of its own and starts with the log off.
* Every replica and every domain of an application is in the same log. A line belongs to the application whose router served it, so a domain moved to another application takes none of the old lines with it.
