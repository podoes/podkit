# The dashboard on a domain, through a socat relay

podkit listens on `127.0.0.1:8080` (`HOST=127.0.0.1` in [install](install.md)), and a rootless
container cannot reach the host's loopback. To serve the dashboard through Traefik on a domain
without opening that port, relay it over a Unix socket. podkit does not manage this: it is two
`socat` processes that you run yourself.

```
browser ─TLS→ Traefik ─HTTP→ podkit-dash (container) ─unix socket→ podkit-dash-sock (user unit) ─TCP→ 127.0.0.1:8080
```

The user unit, in `~/.config/systemd/user/podkit-dash-sock.service`. It makes the socket in a
directory of its own, which the container mounts (mount the directory, not the socket file: a
restart of this unit makes a new socket, and a bind-mounted file keeps pointing at the old one):

```ini
[Unit]
Description=podkit dashboard socket
After=podkit-server.service

[Service]
ExecStartPre=/usr/bin/mkdir -p %t/podkit-dash
ExecStart=/usr/bin/socat -t 30 UNIX-LISTEN:%t/podkit-dash/dash.sock,fork,mode=0600,unlink-early TCP:127.0.0.1:8080
Restart=always

[Install]
WantedBy=default.target
```

The relay container, which Traefik routes to like any other container (its `traefik.*` labels are
the ones podkit writes for a custom domain; give it `traefik.http.services.<name>.loadbalancer.server.port=8080`).
Traefik reads only containers that carry a `podkit.service` label. While a relay made without one
runs, for example from before podkit filtered on it, Traefik stays unfiltered and the server's page
names the relay. Remove it and run it again with the label; the next deploy of an application with a
domain then applies the filter:

```sh
podman run -d --name podkit-dash --network podkit \
  --label podkit.service=dashboard \
  -v "$XDG_RUNTIME_DIR/podkit-dash:/dash" \
  docker.io/alpine/socat:1.8.0.3 \
  -t 30 TCP-LISTEN:8080,fork,reuseaddr UNIX-CONNECT:/dash/dash.sock
```

Set `PUBLIC_URL` to the dashboard's address. podkit takes the scheme of a request from
`X-Forwarded-Proto`, which Traefik sets, so the session cookie is `__Host-session` and changes from
the pages are accepted ([registration](registration.md)).

Set `TRUSTED_PROXIES=127.0.0.1` in `server.env` as well, and restart podkit. The relay connects from
`127.0.0.1`, and without the setting every session and audit entry shows that address
([trusted-proxies](trusted-proxies.md)).

On rootless Podman that is not enough. Podman's default port forwarder gives Traefik a container address for
every visitor, so the sessions then show that one. Podman 6 can keep the visitor's address with one setting,
and Podman 5 needs podkit's forwarder. Both are in
[trusted-proxies](trusted-proxies.md#the-application-side-rootless-podman).

## Under podgate

podgate reads the same `traefik.*` labels, so the relay container is routed there too, with one condition. When an
application in the same DNS zone owns a wildcard that podkit orders over DNS-01 (`*.example.com`), podgate refuses a
second application under that wildcard that asks for HTTP-01, which is what the relay's labels are
(`tls_policy_conflict`, [podgate's rules](https://github.com/podoes/podgate/blob/v0.3.0/docs/architecture.md)). It leaves the
relay out of its table, and the wildcard application answers for the dashboard host. Add two labels to the relay
container, which Traefik ignores. The relay above, with them:

```sh
podman run -d --name podkit-dash --network podkit \
  --label podkit.service=dashboard \
  --label podgate.tls=acme --label podgate.tls.challenge=dns-01 \
  -v "$XDG_RUNTIME_DIR/podkit-dash:/dash" \
  docker.io/alpine/socat:1.8.0.3 \
  -t 30 TCP-LISTEN:8080,fork,reuseaddr UNIX-CONNECT:/dash/dash.sock
```

(plus the `traefik.*` labels it already has). Labels cannot be changed on a running container: stop it, remove it
(`podman stop podkit-dash && podman rm podkit-dash`) and run it again with the new labels, or edit the Quadlet unit and
restart it. The dashboard is unreachable while it is recreated.

With them the relay and the wildcard application agree and both are routed (proven with podgate 0.3.0:
`agent/tests/podgate.rs`, `the_dashboard_relay_is_routed_next_to_a_dns01_wildcard_only_with_the_podgate_labels`;
the HTTP route and the provider's check were observed, a certificate for the dashboard host over DNS-01 was not). The
dashboard host must lie inside a zone of a DNS provider of the server ([dns-challenge](dns-challenge.md)), since podgate
orders DNS-01 only there. A dashboard with no wildcard in its zone needs nothing.

## The options

- **No `-T`.** `-T` is the total inactivity timeout: socat ends a connection nothing crossed for that
  many seconds. Traefik keeps a connection to its backend open and reuses it for up to 90 seconds idle,
  so `-T 2` makes the next request on that connection fail with the connection closed without
  a response (measured, below). The default is no timeout, which is what a relay of keep-alive HTTP needs.
- **`-t 30`.** `-t` is how long socat waits after one side reached end of file before it ends the
  other. The default is 0.5 seconds. A client that half-closes after its request (it shuts down its
  sending side and waits for the answer) gets nothing back when the answer takes longer than that:
  deleting an application stops containers and can take seconds. Put `-t` on both hops.
- **`ignoreeof` is not needed**, and would keep a connection open after its peer closed.

## What was measured

With `socat 1.8.1.3`, a small HTTP/1.1 server (`204 No Content` for `DELETE`) behind the two hops above:

| Case | Result |
| --- | --- |
| 4 clients, 200 keep-alive `DELETE` each, no options | no failure |
| One connection idle 20 s, then `DELETE`, no `-T` | `204` |
| One connection idle 3 s, then `DELETE`, `-T 2` | `RemoteDisconnected: Remote end closed connection without response` |
| Client half-closes after the request, backend answers after 2 s, default `-t` | empty answer |
| The same with `-t 10` | `204` |

So a relay with the default options does not close a connection that is merely quiet, and does not
cut a body-less `204` answer.

## An SSL EOF on a DELETE

Deleting an application that was running ended in `curl: (56) OpenSSL SSL_read: unexpected eof while
reading` (an HTTP/2 client says `RemoteProtocolError: Server disconnected`) although the application was
deleted. It was not the relay, and not the dashboard: the connection was cut between the client and
Traefik, and no response was sent.

Rootless Podman publishes Traefik's ports 80 and 443 through a port forwarder, and **when a container
leaves a Podman network, the forwarder resets every connection open through that container's ports**.
podkit's agent used to take Traefik off the environment network once its last routed container was gone,
and deleting the only running application of an environment does exactly that, just as the server was
about to answer. Every other client with a connection open through Traefik was cut at the same moment.
From 0.1.5 Traefik joins networks and leaves one only when the network is removed, so deleting an
application no longer resets anything.

Measured on the 0.1.4 VPS (Podman 5.4.2, rootless, Traefik 3.8.0):

| Case | Result |
| --- | --- |
| `DELETE` of a running application through `https://dash.…`, HTTP/1.1 and HTTP/2, a new connection each time and one reused | 40 of 40 ended without a response |
| The same from the host to its own port 443 (`127.0.0.1` and the public address) | 8 of 8 |
| The same, sent to Traefik's container address from the rootless network namespace (no port forwarder) | 0 of 8 |
| The same straight to the server, to the socket of the first `socat`, and to the relay container | 0 of 30 |
| `DELETE` of an application that was never deployed (nothing to stop), all four connection modes | 0 of 800 |
| 5 keep-alive connections to Traefik while `podman network disconnect` runs on it | 10 of 10 cut; none cut by `network connect` (0 of 10) |
| The 5 connections while a running application is deleted (the delete itself sent to the server) | 5 of 5 cut before the fix, 0 of 5 after |
| After the fix: the same 40 public `DELETE`s of a running application | 0 of 40 |

A packet capture shows the host side: Traefik's published port sends a `FIN` with no bytes of an answer,
about 0.3 s after the request, the time the server needs to stop the container. If you see it again,
look in the user journal for `POST /v…/networks/podkit-env-…/disconnect` just before it: the agent
disconnecting the proxy.

Traefik may now stay on a network whose applications are gone, until the network is removed (`DELETE
/v1/networks/…` takes the proxies off first, which is the one reset left) or Traefik is recreated by an
upgrade. An idle attachment costs one interface in Traefik's namespace. Deleting an environment or a project removes its Podman network shortly after, once the proxy has no open connection and within 5 minutes, and an hourly pass removes any left over (see [Networks](networks.md#cleanup-of-deleted-environments)).

### Idle connections

A client that reuses a connection a hop already closed gets the same symptom on a request it cannot
retry safely. Measured, one connection kept idle, then one `DELETE`:

| Hop | Idle time tried | Result |
| --- | --- | --- |
| Traefik entrypoint `websecure` (`respondingTimeouts.idleTimeout`, 180 s by default) | HTTP/1.1: 1, 5, 10, 15, 30, 60, 90, 120, 150, 170, 178 s | `200` on the same connection |
| | HTTP/1.1: 180 s | `Server disconnected without sending a response` (the request met Traefik's close) |
| | HTTP/1.1: 182, 186, 200 s | `200`, on a new connection (the client saw the close) |
| | HTTP/2: 1 to 180 s | `200` (the client is told with `GOAWAY` and reconnects) |
| Server on `127.0.0.1:8080`, the socket of the first `socat`, the relay container | HTTP/1.1: 200 and 300 s | `200` on the same connection |

So only Traefik closes an idle connection, after 180 s, and only a request sent in the moment around
that close is lost. The relay adds no timeout of its own.

What a client of the API should do:

- Retry an idempotent request (`GET`, `PUT`) that ends without a response. A `DELETE` that ends in an
  EOF may have been carried out: list the parent (`GET …/applications`) before sending it again. Sending
  it again is also safe: a resource that is already gone answers `404` (`application not found`).
- Do not hold a connection idle for about 180 s and then send a request that must not be repeated on
  it. A new connection costs one handshake.
