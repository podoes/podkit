# Cloudflare Tunnel

A server with no open ports can serve its custom domains through a [Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/). A `cloudflared` container on the server holds a connection open to Cloudflare. Visitors reach Cloudflare, which terminates HTTPS and sends the request down that connection to the server's Traefik. podkit manages the tunnel, its routes and the DNS records through the Cloudflare API, so you never open the Cloudflare dashboard after the first token.

This works on servers that run **Traefik**. A podgate server refuses it with `Cloudflare Tunnel needs Traefik on this server for now.`

## Set up

1. **Make an API token** in Cloudflare, an account-owned one (Manage Account, Account API Tokens) or a user-owned one (My Profile, API Tokens), with these permissions:
   - *Account* › *Cloudflare Tunnel* › *Edit*
   - *Zone* › *DNS* › *Edit*
   - *Zone* › *Zone* › *Read*

   Scope it to the account and to the zones you will serve. podkit checks it when you save it, with `GET /accounts/<account id>/tokens/verify` and, if Cloudflare refuses that, `GET /user/tokens/verify`.
2. **Cloudflare** (team page): add the account with its 32-character account id (it is in the dashboard's address) and the token. The token is stored encrypted and is never shown again.
3. **Server settings**: under *Cloudflare Tunnel*, turn it on with that account. podkit makes a tunnel named `podkit-<server name>-<server id>`, hands its run token to the server's agent, and the agent starts `podkit-cloudflared`.
4. **Domains** tab of an application: add the hostname and tick *Serve through the Cloudflare Tunnel*. podkit adds the route to the tunnel and a proxied `CNAME` to `<tunnel id>.cfargotunnel.com` in the host's zone. Deploy the application: that adds the router to Traefik.

Everything is also in the API:

```sh
T=/api/v1/teams/$TEAM
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name": "prod", "account_id": "<32 hex>", "api_token": "<token>"}' $T/cloudflare-accounts
curl -s -X PUT  -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"cloudflare_account_id": 7}' $T/servers/$SERVER/tunnel     # turn on
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"hostname": "app.example.com", "via_tunnel": true}' $T/projects/$P/applications/$A/domains
curl -s -X DELETE -H "Authorization: Bearer $PK_TOKEN" $T/servers/$SERVER/tunnel   # turn off
```

Accounts need the right to create, read, update (the token) and delete domains (`create`, `read`, `update`, `delete` on *domain*); a server's tunnel needs `update server`. Each change is in the audit log (`cloudflare_account.create`, `.token_replace`, `.delete`, `server.tunnel_enable`, `server.tunnel_disable`, `domain.create`, `domain.delete`).

## Firewall

None of the server's ports need to be open for a tunneled domain. `cloudflared` only makes outbound connections (to Cloudflare, on port 7844 over TCP and UDP). Traefik's `tunnel` entrypoint is on container port 8081 and is **not published** on the host: only containers on the `podkit` network can reach it, and `cloudflared` is the one that forwards to it.

## What to know

- **No ACME.** Cloudflare serves the certificate, so podkit orders none for a tunneled host and does not redirect it to HTTPS: the router is on its own plain-HTTP entrypoint. The hop from `cloudflared` to Traefik is plain HTTP inside the server.
- **A tunneled domain is a whole host.** No path prefix, no wildcard and no DNS provider: Cloudflare proxies exact names. Its zone must be in the Cloudflare account, and the longest matching zone holds the record (`b.shop.example.com` goes in `shop.example.com` when that is a zone, else in `example.com`). A host with no zone is refused: `No zone for <host> in this Cloudflare account.`
- **Cloudflare first.** On adding or removing a tunneled domain, podkit calls Cloudflare before it stores or deletes anything. If Cloudflare refuses, the change fails with Cloudflare's message and nothing is stored.
- **One tunnel per server.** The routes are every tunneled host of the server's applications, each to `http://podkit-traefik:8081`, and anything else answers 404. Deleting an application removes its hosts from the tunnel and their records; so does removing the domain.
- **Turning it off** needs no domain on the tunnel. It stops `cloudflared`, deletes the tunnel at Cloudflare and removes the token from the server. The agent is asked once, at that moment: when it does not answer (the host is gone), the tunnel is still deleted at Cloudflare and forgotten, the answer says `cloudflared` was not stopped on the host, and the audit event `server.tunnel_disable` records `agent_asked: false`. That is also the way out when a server with a tunnel has to be deleted. An account cannot be deleted while a tunnel was made with it.
- **A token that expired or was revoked** makes Cloudflare refuse the delete, and then every step that needs the tunnel gone refuses too: tunneled domains cannot be removed, the account cannot be deleted, and neither can the server. Two ways out. *Replace the token*: `PUT /cloudflare-accounts/{id}/token` with the new token, which podkit checks with Cloudflare for that account first; nothing else changes. Or *forget the tunnel*: `DELETE /servers/{server}/tunnel?force=true&confirm=<the server's name>` tries the agent and Cloudflare as usual, and deletes the tunnel row and turns off `via_tunnel` on the server's domains whatever they answer. The answer's `note` then names what Cloudflare kept: the tunnel, its routes and the DNS records of those domains, which are for you to remove in its dashboard.
- **Moving an application** with a tunneled domain to another server is refused until the domain is taken off the tunnel. An application served from another server's edge cannot use its server's tunnel.
- **Token on the server.** The run token is in `<data dir>/tunnel/token` (mode 0600 in a 0700 directory) and mounted read-only into the container, which reads it with `--token-file`: it is in no environment variable and not in `podman inspect`.

## Client address

Traefik trusts the forwarded headers of one address on this entrypoint, `cloudflared`'s, which has a fixed address (the last usable one of the `podkit` network's subnet). The application then sees the real client in `X-Forwarded-For` and `https` in `X-Forwarded-Proto`, as Cloudflare reports them.

**Rules that decide on the caller's address do not work through the tunnel yet**: an allow or deny list and a rate limit. Saving them on an application that has a tunneled domain, or tunneling a domain of an application that has them, is refused with `Access rules keyed on the caller's address do not work through the tunnel yet.` Basic auth, the security headers, body-size limits, custom headers and redirect rules apply as for any domain. (Rootless Podman has a limit of its own on client addresses: see the [install guide](install.md).)

## Limits

- A server with a tunnel cannot be switched to podgate: turn the tunnel off first.
- A server whose data directory was wiped is sent its token again within 30 seconds, like a DNS provider's credentials.
- Two tunneled domains added at the same moment can race on the tunnel's routes (the last write of the configuration wins); adding one again repairs it.
- Removing a tunneled domain deletes the `CNAME` of that host in its zone, whatever it pointed at. The zone is the first the account has for the longest matching name.
- Deleting a server is refused while it has a tunnel: turn the tunnel off first.
- Needs an agent that reports the `tunnel` feature; update `podkit-agent` otherwise.
- The `cloudflared` image is pinned in `agent/src/tunnel.rs` and updated by Renovate.
- The live path against Cloudflare itself is covered by the test suite only against a stand-in API.
