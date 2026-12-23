# Path routing

A custom domain serves the whole host, or one path of it. Several applications can share a host:
`example.com/api` goes to one application and `example.com/` to another.

Add the domain on the **Domains** tab with a **Path prefix**, or over the API:

```
POST /api/v1/teams/{team}/projects/{project}/applications/{app}/domains
{ "hostname": "example.com", "path_prefix": "/api", "strip_prefix": true }
```

- A prefix is slash-led segments (`/api`, `/api/v1`). `api/` is stored as `/api`; `/` or nothing is the
  whole host. A segment is letters, digits and `. _ ~ -`. A prefix covers the path itself and
  everything below it: `/api` serves `/api` and `/api/users`, never `/apix`.
- **Strip the prefix** hands the application `/users` for a request to `/api/users`, and `/` for
  `/api`. Without it the application sees the full path.
- The longest matching prefix answers a request, so `/api/v1` beside `/api` is not a conflict; the
  same host and prefix is, and is refused when you save.
- Only an exact host takes a prefix, not a wildcard.
- Routes of one host must belong to one team, go to one server, and prove the certificate the same
  way (HTTP-01, or the same DNS provider). A host that another team routes is taken whatever the
  path: otherwise they could claim a path of yours.
- The certificate is the host's, ordered once however many paths it serves.

Needs `ACME_EMAIL`, like every custom domain: without it only the generated address is served.

On the [project canvas](ui.md#domains-on-the-project-canvas), each path a host serves is a
link from its node to an application.

## What is not covered

- **Templates and stacks.** A template still routes one whole host per service
  ([templates](templates.md)); a path in one is refused.
- **Infrastructure as code.** `podkit iac` leaves path routes out of an export and neither changes
  nor deletes them when a file is applied.
- **Redirects, headers and the generated address.** The generated `*.sslip.io` address has no path.
- **podgate.** The labels are the same Traefik ones (`Path`, `PathPrefix`, `priority`,
  `stripprefix`), which podgate reads. Run live against podgate over HTTP-01, and over DNS-01
  with an RFC 2136 provider: two applications share a DNS-01 host (`/` and `/api` with the prefix
  stripped), each path is redirected from HTTP, and the redirect can be turned off per application.
  A path route proven over DNS-01 makes the application a DNS-01 one on podgate, with the limits
  in `docs/dns-challenge.md`.
  An exact HTTP-01 host directly under another application's DNS-01 wildcard (`paths.example.com`
  under `*.example.com`) is refused by podgate with `tls_policy_conflict`, since the two orders
  use different challenges. Use a host two labels below the wildcard (`paths.x.example.com`).
