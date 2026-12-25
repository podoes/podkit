# Redirects, custom headers and raw labels

On the application's **Edge** page. They are written as Traefik middlewares and routers at
the next deploy, like the other access rules.

## Redirects

- **Send HTTP to HTTPS.** **On by default**, for every application, including those that never saved
  their access rules. Plain HTTP requests for the custom domains (and the `www` counterparts
  below) go to `https://`, on the ingress's HTTPS port, with the path and query. A host that
  applications share by path is redirected by one router per path, so each application still
  has its own. Switching it off does not serve the domain over HTTP: a custom domain has no router
  on plain HTTP, so its HTTP requests answer `404` (the proxy answers HTTP-01 challenges on its
  own).
  The generated `*.sslip.io` address has no certificate and stays on HTTP. The redirect does not get
  in the way of HTTP-01: Traefik answers the challenge on port 80 before any router. Applications
  whose rules were saved before this default keep what they saved.
- **Canonical www.** For every custom domain proven over HTTP-01, its other spelling (`www.` added
  or removed) goes to the domain, keeping the path and query. A certificate is ordered for the other
  spelling, so it needs its own DNS record, or Let's Encrypt fails and retries. Domains proven over
  DNS-01, wildcards and path routes are not covered. A name that any route already holds (another
  application's domain, a wildcard that covers it, a preview wildcard) is left alone, and while the
  redirect has a name nobody else can add it: a router on someone else's name would take their
  traffic.
- **Permanent redirects.** 301 instead of 302, for the redirects here.
- **Redirect by expression.** One per line, `expression => target`, at most 10. The expression is Go
  (RE2) syntax over the whole URL (`https://host/path?query`); `${1}` is the first group. They run
  first, on the default address and every domain. RE2 has no look-around (`(?=`, `(?!`, `(?<=`,
  `(?<!`) and no repeat count above 1000 (`a{1001}`; nested counts multiply, so `(a{40}){40}` is
  too much). podkit refuses such an expression when it is saved, because Traefik would drop the
  whole redirect and the router with it.

  ```
  ^https://example.com/old/(.*) => https://example.com/new/${1}
  ```

## Reserved labels

`traefik.*`, `podgate.*` and `podkit.*` labels route traffic and attribute logs and charts, so only
podkit sets them. Traefik reads only containers that carry a `podkit.service` label, so the
`traefik.*` labels of a container started by hand or by another tool on the server do nothing. A
server that already routes such containers keeps doing so, and names them on its page, until each is
run again with that label.
Three places could set one through podkit, and each is handled:

- **A stack service.** A label in lower case is dropped with a warning when the stack is read. One in
  another case (`Traefik.Enable`) is not caught there and is refused by the agent at deploy.
- **An application's raw labels** are limited to its own routers (below).
- **An image** that carries one, for example through a `LABEL` line in its Dockerfile: the deploy
  fails with `image <name> carries reserved labels (...)`, naming the keys and not their values.
  Remove the `LABEL` lines from the image and deploy again.

The image check runs when the container is created, for every container podkit creates, on the
image as it is on the server after the pull. The container is then created from that exact image
(by id), so a tag that moves in between cannot bring in an image that was not checked. Routing for
your own application goes through its domains and the raw labels above. Containers created before
this check keep the labels they have until they are redeployed.

## Rootless Podman and the caller's address

Allow and refuse lists and the rate limit work on the address Traefik sees. Under rootless Podman
that is the proxy's own address on the `podkit` network, not the visitor's: an allow list matches
nobody and every caller shares one rate limit. The access rules form warns about this on a rootless
server. Use rootful Podman for these rules, or Podman 6 with `rootless_port_forwarder = "pasta"` ([trusted-proxies.md](trusted-proxies.md#the-application-side-rootless-podman)); `docs/install.md` has the measurements and what was tried.

## Custom headers

`Name: value` per line, for requests (added on their way to the application) and responses, at most
20 each. A name with no value removes the header: `Server:` removes the `Server` header of a
response. A name is letters, digits and `-`. `Host`, `Content-Length`, `Transfer-Encoding`,
`Connection`, `Upgrade` and the other headers the proxy owns are refused. Names are not told apart
by case.

## Raw Traefik labels

For what the settings above do not cover. **Off by default**, shown and changed only by someone who
may update servers, and every save is an audit entry that names the keys and never the values.

One `key=value` per line, at most 50. A label is accepted only when it touches the application's own
objects, where the application is `app-<id>`:

| Accepted | Example |
|---|---|
| a middleware named `app-<id>-raw-<name>` of a type that acts on the request or response alone (`headers`, `redirectregex`, `redirectscheme`, `ratelimit`, `compress`, `buffering`, `ipallowlist`, `basicauth`, `retry`, `circuitbreaker`, `stripprefix`, `replacepath` and similar) | `traefik.http.middlewares.app-7-raw-cors.headers.accesscontrolalloworiginlist=https://a.example.com` |
| the `middlewares` of a router podkit writes for the application (`app-<id>`, `app-<id>-secure…`; the agent refuses a name it does not write), naming its own middlewares | `traefik.http.routers.app-7.middlewares=app-7-raw-cors` |
| an option of the application's load balancer, except its servers | `traefik.http.services.app-7.loadbalancer.passhostheader=false` |

Everything else is refused: other applications' routers, services and middlewares, and the
application's own rule, entrypoints, TLS and servers, which decide whose traffic it receives. So are
the middleware types that name another object or an address (`chain`, `errors`, `forwardauth`,
`mirroring`, plugins), and the options that do: `usersfile`, a Redis address, TLS files, a
`serverstransport`. A `middlewares` label joins the chain after
the other middlewares of that router. The control plane checks when you save and the agent again
before it deploys.

## podgate

podgate's Traefik translation lists `redirectscheme`, `redirectregex` and the custom request and
response headers as supported, so redirects and custom headers go to it unchanged. Run live against
podgate 0.3.0: the HTTP to HTTPS redirect, security and custom headers, redirect by expression and
the canonical `www` on HTTP-01 hosts. Not served on podgate: the `www` redirect of a DNS-01 host
(HTTP answers `404`, HTTPS a TLS alert). Hand-written labels are not translated: podgate leaves out
a router whose label it cannot translate, so they are not sent to a podgate server, and the deploy
log says so.
