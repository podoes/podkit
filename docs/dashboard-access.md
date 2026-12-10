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
the ones podkit writes for a custom domain; give it `traefik.http.services.<name>.loadbalancer.server.port=8080`):

```sh
podman run -d --name podkit-dash --network podkit \
  -v "$XDG_RUNTIME_DIR/podkit-dash:/dash" \
  docker.io/alpine/socat:1.8.0.3 \
  -t 30 TCP-LISTEN:8080,fork,reuseaddr UNIX-CONNECT:/dash/dash.sock
```

Set `PUBLIC_URL` to the dashboard's address. podkit takes the scheme of a request from
`X-Forwarded-Proto`, which Traefik sets, so the session cookie is `__Host-session` and changes from
the pages are accepted ([registration](registration.md)).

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

## An SSL EOF on one DELETE, not reproduced

One `DELETE` of an application through such a relay once ended in curl's `SSL_ERROR_SYSCALL` / `SSL
EOF` although the application was deleted and the server did not restart. It did not happen again
in the cases above. The relay does not end a client's TLS connection: a backend that
closes before it answers normally makes Traefik answer `502` and keep the TLS session (not measured here), so the likeliest causes are on
Traefik's side of the connection, such as a restart of the Traefik container or an idle HTTP/2
connection reused just as Traefik closed it. This is a hypothesis and not a finding. If it
happens again, note whether `podman ps` shows Traefik's start time changed and what
`podman logs traefik` says at that moment.
