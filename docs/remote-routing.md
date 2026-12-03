# Serving an application from another server

An application's custom domains point at one server, its **edge**. Normally that is the server the
application runs on. With remote routing the edge can be another server of the team (or one lent
to it): its Traefik holds the certificates and the access rules, and sends each request to the
application's own server over that server's private address.

Use it when an application runs on a different server than the one the domain points at: placed
by a pool (`docs/placement.md`), or because the domain's DNS record should not change when the
application moves.

## Set it up

1. Give the application's server a **private address** (its page; a LAN or VPC IP) and make sure
   the edge can reach it. The edge needs none.
2. On the application's Domains tab choose the edge server, or
   `PUT /api/v1/teams/{team}/projects/{project}/applications/{app}/edge` with `{"server_id": 7}`
   (`null` for the application's own server).
3. Point the custom domains' DNS at the **edge**.

The application is redeployed so its server starts answering the edge, and the edge's proxy gets
its table at once. The table is pushed again every sweep (30 seconds), so a push that was lost, or
an edge whose agent restarted, heals by itself.

Both servers must run Traefik. A server with podgate cannot take part. Both must be `active`.

## What happens to a request

```mermaid
sequenceDiagram
    participant C as Client
    participant E as Edge Traefik
    participant B as Traefik on the application's server
    participant A as Container
    C->>E: https://shop.example.com
    Note over E: certificate, redirects, access rules, path rules
    E->>B: http, Host: shop.example.com, to private address:8480
    B->>A: rolling, replicas, retries
    A-->>C: response
```

- The **edge** serves the custom domains: HTTP-01 and DNS-01 certificates, the redirects, the
  access rules (IP lists, basic auth, rate limits, headers) and path routes.
- The **application's server** keeps its own default hostname (`<slug>.<ip>.sslip.io`) with the
  access rules, and rolls, scales and retries as before. Its custom hosts are served on a second
  Traefik entrypoint that is bound to the private address only. Port 8480 is not open on any other
  address, and the public port 80 has no router for those hosts.
- The edge asks the application's server for the application's health path (the Health card's
  path, `/` without one) with the application's host every 5 seconds. While it does not answer 2xx
  or 3xx, the edge answers **503**. An application that answers `/` with a 4xx or 5xx needs a health
  path that does not.

## Limits

- The application sees the edge as the client: `X-Forwarded-For` is the edge's address and `X-Forwarded-Proto`
  is `http`, because the private entrypoint does not trust the edge's `X-Forwarded-*` headers (it would need the
  edge's address on the application's server). An application that builds absolute URLs or logs client
  addresses from them needs `X-Forwarded-Proto` and the client address set another way for now.
- The port carries plain HTTP between the servers. On a LAN or in a VPC that is what people already
  run; across the internet use a VPN and the VPN's addresses. Firewall 8480 to the edge.
- The **edge is one server per domain**. If it goes down, the domain is down until DNS points
  elsewhere, or a provider's load balancer in front of it takes over. Several edges for one domain
  need DNS-01 on each (not done).
- The application's own server being down is a 503 from the edge. Nothing moves the application
  yet (`docs/design/cluster.md`, automatic failover).
- Moving an application to a server without a private address is refused while it has an edge
  elsewhere. A move does not change the edge; set it first if the domains must keep their server.
- The default hostname encodes the application's server, so it follows a move; only custom
  domains stay with the edge.
- Turning it on replaces the Traefik of the application's server once (a second entrypoint), as
  adding a certificate resolver does, and the Traefik of the edge once (a file provider).
- A server that is the edge of nothing is never touched. An edge whose last application is cleared
  gets an empty table at that moment; if that push fails, the stale route stays until the
  application is given an edge again.
