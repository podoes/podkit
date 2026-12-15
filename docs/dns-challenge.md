# Certificates over DNS-01

A custom domain gets its Let's Encrypt certificate over HTTP-01 unless it names a **DNS provider**. DNS-01 is how you get a wildcard (`*.example.com`) or a certificate for a host that cannot be reached from the internet. It needs `ACME_EMAIL`, like every custom-domain certificate.

## Set up

1. **DNS providers** (team page): add a provider and the zones it may answer in. A zone covers its subdomains.
   - *RFC 2136*: a name server that takes dynamic updates, and the TSIG key (name, algorithm, secret) allowed to update the zone.
   - *Webhook*: an HTTPS service that publishes the TXT record. It gets `POST <url>/present` and `POST <url>/cleanup` with `{"fqdn": "...", "value": "..."}`, and basic auth with user `podkit` and the secret as password when one is set.
2. **Domains** tab of an application: add the hostname and choose the provider under *Certificate*. `*.example.com` needs one. The next deploy requests the certificate.

A wildcard covers one label (`a.example.com`, not `a.b.example.com`) and not the apex; add `example.com` as its own domain.

## Test a provider

**Test** on the DNS providers page (or `POST /api/v1/teams/{team}/dns-providers/{id}/test`, body `{"server_id": ..., "zone": "..."}`, both optional) checks a provider before a certificate order depends on it. It publishes the TXT record `_acme-challenge-podkit-test.<zone>` with a random value, looks for it, removes it and looks again, on a server that holds the provider (one that uses it, else the first reachable). The agent does the work with the credentials it already holds, so the secret is not sent again. Each step that ran says how it went, in words, and the first that failed ends the test:

| Step | RFC 2136 | Webhook |
|---|---|---|
| Find the zone | asks the provider's name server for the zone of the record (a zone below the real one works) | asks this host's resolvers (`/etc/resolv.conf`) for the zone and its name servers; *not checked* when they cannot be found |
| Publish | a TSIG-signed UPDATE; the answer's signature is checked | `POST <url>/present` |
| See it | a plain query to the same name server until the value shows (15 s at most) | a plain query to every name server of the zone until each shows the value (30 s at most): a 2xx with nothing written fails here |
| Remove | a signed UPDATE that removes exactly that value | `POST <url>/cleanup` |
| See that it is gone | the same query | the same query; a record that stays is reported as left behind |

For a webhook the read-back depends on this host being able to ask the zone's public name servers. A zone only an internal resolver knows, or name servers this host cannot reach, are reported as *not checked*, never as failed.

A wrong secret, an unknown key name, a server that is not authoritative for the zone, an unreachable server, a refused update and a webhook that answers 401 or 404 each get their own sentence. A webhook is called as the server's proxy would: basic authentication (user `podkit`) for Traefik, a bearer token for podgate, and the failure says which was sent. When the record was published and its removal failed or could not be confirmed, the result says so and names the record and its value, so that it can be removed by hand. A test is in the audit log as `dns_provider.test`. It needs the right to update domains, and an agent that has the `dns-test` feature.

## What to know

- **One provider per kind per server.** Traefik's DNS solvers read their credentials from the proxy's environment, so two RFC 2136 providers (or two webhooks) cannot serve one proxy. Adding a domain that would break this is refused. The local server's proxy is shared by every team on this podkit.
- **Providers on a lent host.** A server's agent holds the providers of every team that owns it, is lent it, or has an application, database, model or stack on it. A team lent the host (`docs/placement.md`) therefore issues its wildcard and DNS-01 certificates there with its own provider, not the lender's. A grant alone is enough: the team's providers are sent when the grant is made and when one is saved, and **Send again** repeats it. Revoking the grant takes a team's providers off the agent at the next sync (within 30 seconds) once nothing of the team is left on that server; while something is, they stay, because that is what keeps its certificates renewing. A provider never goes to a server where its team has no server, grant or resource. Each provider is a directory of its own on the agent (mode 0700, files 0600, named by provider id), so one team's secret is not in another team's files, and teams on one host do not replace each other's proxy configuration. **Trust:** the host runs the proxy and the agent, so the owner of a lent host can read the borrower's DNS credentials there, like everything else on it. Lend a host only to a team you would give a shell on it, and give such a team a provider whose key can only change the `_acme-challenge` records of its own zone.
- **Where the secret lives.** Sealed in the control-plane database, sent once per change to the servers that need it, and kept in a file (mode 0600) in the agent's data directory. Traefik reads it from a mounted file, so it never shows in `podman inspect`, a log or a configuration hash.
- **Only used providers reach a proxy.** Saving or rotating a provider never restarts Traefik until a domain uses it. After that, rotating one replaces Traefik, which keeps its certificates in `<data dir>/traefik-acme/`.
- **A server that missed a provider** (it was offline when you saved, or its data directory was wiped) gets it again within 30 seconds, or with **Send again** on the DNS providers page. One deleted while a server was offline is dropped from it the same way.
- **Zones.** A provider's zones cannot shrink to leave a domain that uses it outside them, and a provider a domain uses cannot be deleted.
- **Previews.** An application's previews can be served under a wildcard domain of a provider, all under one certificate: see `docs/previews.md`.
- **Wildcards lose to exact hosts.** A wildcard router has the lowest priority, so `api.example.com` on another application wins over `*.example.com`.
- **Another team's wildcard.** On a host that several teams use (a lent server, or the local server, which every administrator's team shares), a team cannot add a host under a wildcard another team holds there, or a wildcard over a host another team serves there: the exact router would win over the wildcard's and receive its traffic. A wildcard here is a `*.` domain or the wildcard of previews. It covers one label, as above, so `a.b.example.com` and `example.com` are not under `*.example.com`. The call answers `409` (`... is under a wildcard that another team holds on this server`, or `... already serves a host on this server that *.example.com would cover`). One team can keep exact hosts beside its own wildcard. Teams on different servers do not conflict. Hosts that were added before this check keep working.
- **podgate.** podkit hands podgate the solvers (`[[acme.dns]]` per zone, secrets as mounted files, `ACME_DNS_ZONES` on the daemon) and labels each DNS-01 application with `podgate.tls.challenge=dns-01`, which needs podgate 0.3.0, the version podkit pins. podgate has no equivalent of the label that names a shared wildcard certificate, so it orders a certificate for every exact host on an HTTPS router: the shared wildcard certificate of wildcard previews (`docs/previews.md`) is Traefik-only, each preview on podgate orders its own, and many previews can hit Let's Encrypt's limit of 50 certificates per registered domain per week. podgate has one challenge per application, so an application with a DNS-01 host orders all its hosts over DNS-01: each must lie in a zone of a DNS provider, and there can be at most four. podkit refuses the deploy when one does not, with the host named, because podgate would reject the whole server's routes. Two more differences from Traefik: a zone is answered by one provider, and a webhook needs a secret, which podgate sends as `Authorization: Bearer <secret>` where Traefik sends basic auth (user `podkit`). A webhook that serves both proxies has to accept both.
- **A name server on the same host as the proxy.** Under rootless Podman a container cannot reach an address its own host owns: the rootless network is set up with `pasta`, which copies the host's addresses into the container network namespace, so a connection from Traefik to the host's public address is answered there, where nothing listens (`sshd` and published ports included). A DNS provider whose `server` is on this host passes **Test**, which runs in the agent on the host, and fails in Traefik with `could not find the start of authority … connection refused`. The test now adds a *Reachable from containers* warning step when the server resolves to one of this host's addresses and Podman is rootless. The workaround is to give the name server container the **network alias of its public name** on the `podkit` network (`NetworkAlias=ns.example.com` in a Quadlet unit): a container then resolves the name to the name server's address on that network, the host and everyone else resolve it publicly, and the same `server` value serves both. The warning stays after you do that, because the agent cannot see the alias. Traefik's check that the record propagated asks the zone's name servers at their public addresses, which a container cannot reach either (not observed on its own). A name server on another host, or rootful Podman, needs none of this. `docs/install.md` has the measurements.
- **IaC** (`podkit iac`) manages domains as HTTP-01 only: it neither exports a provider nor creates a wildcard.

## Testing against your own CA

`ACME_DIRECTORY_URL` and `ACME_CA_FILE` point the proxy at a CA such as pebble. With `ACME_CA_FILE` set (a private root, so a private CA with its own DNS), Traefik also skips the DNS propagation check of DNS-01, which cannot work there. A public staging directory such as Let's Encrypt's keeps the check. `agent/tests/traefik_dns.rs` and `agent/tests/podgate_dns.rs` run a wildcard over each provider kind against pebble, challtestsrv and Knot:

```sh
cargo test -p agent --test traefik_dns -- --ignored --test-threads=1
cargo test -p agent --test podgate_dns -- --ignored --test-threads=1
```

The podgate tests start their own daemon and provider under their own names and network, from the settings podkit renders, so a running podgate is left alone; the route is a container with the Docker labels podkit renders for a wildcard.
