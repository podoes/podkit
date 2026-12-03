# Certificates over DNS-01

A custom domain gets its Let's Encrypt certificate over HTTP-01 unless it names a **DNS provider**. DNS-01 is how you get a wildcard (`*.example.com`) or a certificate for a host that cannot be reached from the internet. It needs `ACME_EMAIL`, like every custom-domain certificate.

## Set up

1. **DNS providers** (team page): add a provider and the zones it may answer in. A zone covers its subdomains.
   - *RFC 2136*: a name server that takes dynamic updates, and the TSIG key (name, algorithm, secret) allowed to update the zone.
   - *Webhook*: an HTTPS service that publishes the TXT record. It gets `POST <url>/present` and `POST <url>/cleanup` with `{"fqdn": "...", "value": "..."}`, and basic auth with user `podkit` and the secret as password when one is set.
2. **Domains** tab of an application: add the hostname and choose the provider under *Certificate*. `*.example.com` needs one. The next deploy requests the certificate.

A wildcard covers one label (`a.example.com`, not `a.b.example.com`) and not the apex; add `example.com` as its own domain.

## What to know

- **One provider per kind per server.** Traefik's DNS solvers read their credentials from the proxy's environment, so two RFC 2136 providers (or two webhooks) cannot serve one proxy. Adding a domain that would break this is refused. The local server's proxy is shared by every team on this podkit.
- **Where the secret lives.** Sealed in the control-plane database, sent once per change to the servers that need it, and kept in a file (mode 0600) in the agent's data directory. Traefik reads it from a mounted file, so it never shows in `podman inspect`, a log or a configuration hash.
- **Only used providers reach a proxy.** Saving or rotating a provider never restarts Traefik until a domain uses it. After that, rotating one replaces Traefik, which keeps its certificates in `<data dir>/traefik-acme/`.
- **A server that missed a provider** (it was offline when you saved, or its data directory was wiped) gets it again within 30 seconds, or with **Send again** on the DNS providers page. One deleted while a server was offline is dropped from it the same way.
- **Zones.** A provider's zones cannot shrink to leave a domain that uses it outside them, and a provider a domain uses cannot be deleted.
- **Previews.** An application's previews can be served under a wildcard domain of a provider, all under one certificate: see `docs/previews.md`.
- **Wildcards lose to exact hosts.** A wildcard router has the lowest priority, so `api.example.com` on another application wins over `*.example.com`.
- **podgate.** podkit hands podgate the solvers (`[[acme.dns]]` per zone, secrets as mounted files, `ACME_DNS_ZONES` on the daemon), and a wildcard is issued through it. Routing a DNS-01 host through podgate, though, waits for a podgate release whose Docker labels can ask for the challenge (podoes/podgate#44): until then such a host is not routed on a podgate server, with a warning in the deploy log. Two differences from Traefik: a zone is answered by one provider, and a webhook needs a secret, which podgate sends as `Authorization: Bearer <secret>` where Traefik sends basic auth (user `podkit`). A webhook that serves both proxies has to accept both.
- **IaC** (`podkit iac`) manages domains as HTTP-01 only: it neither exports a provider nor creates a wildcard.

## Testing against your own CA

`ACME_DIRECTORY_URL` and `ACME_CA_FILE` point the proxy at a CA such as pebble. With `ACME_CA_FILE` set (a private root, so a private CA with its own DNS), Traefik also skips the DNS propagation check of DNS-01, which cannot work there. A public staging directory such as Let's Encrypt's keeps the check. `agent/tests/traefik_dns.rs` and `agent/tests/podgate_dns.rs` run a wildcard over each provider kind against pebble, challtestsrv and Knot:

```sh
cargo test -p agent --test traefik_dns -- --ignored --test-threads=1
cargo test -p agent --test podgate_dns -- --ignored --test-threads=1
```

The podgate tests start their own daemon and provider under their own names and network, from the settings podkit renders, so a running podgate is left alone; routes come from a file source until #44.
