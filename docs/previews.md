# Pull request previews: which commit is built

A preview is built from one commit, never from "whatever the branch holds when the clone runs".

- **Same-repository pull requests** deploy their head automatically. The build is pinned to the
  SHA of the event (`opened`, `synchronize`), so a push that lands during the clone cannot
  change what is built; that push has its own event and its own build.
- **Fork pull requests** build nothing until someone with write access comments `/preview`.
  The comment approves the head commit at that moment (`previews.approved_sha`), and the build
  checks out exactly that commit.
- **A push to a fork pull request revokes the approval.** Nothing is built from the new head.
  The comment and the commit status say "New commits need a new /preview". A preview that is
  already running keeps serving the approved commit until a maintainer comments `/preview`
  again. A redeploy of a revoked preview's application is refused.

## Agent compatibility

`proto` carries the pin as an optional `commit` on `Source::Git` and `BuildRequest`. An agent
that predates it ignores the field and builds the branch tip, so the agent reports
`features: ["commit-pin"]` on `GET /v1/health`. Before it builds a fork preview, the server
asks the agent (the build server, when the application builds elsewhere) and refuses with
"update podkit-agent" if the feature is missing. Same-repository previews and every other
application build as before on an older agent. Server and agent do not have to be upgraded
together.

The agent fetches the commit by SHA (`git fetch --depth 1 origin <sha>`). If the git server
will not serve a bare SHA it clones the branch with its history and checks the commit out of
it; if the branch no longer has the commit, the build fails with "the branch moved after
approval". It then checks that `HEAD` is the commit before it builds.

## A wildcard domain for previews

By default a preview answers at its generated address (`pr-<number>-<name>.<server ip>.sslip.io`) over plain HTTP. An application can instead serve its previews under a domain of yours over HTTPS, with **one** wildcard certificate: on the application's Previews page, give a **wildcard domain** (`preview.example.com`) and a **DNS provider** (see `docs/dns-challenge.md`) whose zones hold it.

- Each preview is then served at `pr-<number>-<name>.preview.example.com`, and its link in the pull request and `PODKIT_PREVIEW_URL` say so. Point `*.preview.example.com` at the server in DNS once; podkit does not manage DNS.
- On Traefik the wildcard certificate (`*.preview.example.com`) is ordered once, by the proxy, over DNS-01. Each preview's domain names that certificate, so opening a pull request orders nothing, and ten open previews are one certificate. It also works for servers that cannot be reached from the internet.
- **On podgate each preview orders its own certificate.** podgate has no equivalent of the label that names a shared wildcard certificate, so it orders one DNS-01 certificate for every exact host on an HTTPS router, and a pull request orders one. The shared wildcard is Traefik-only. Many previews can hit Let's Encrypt's rate limit (50 certificates per registered domain per week); use Traefik on the server when you expect many.
- Needs `ACME_EMAIL`; without it previews keep their generated address. On a podgate server (0.3.0 or later, which podkit pins) the limits of DNS-01 on podgate in `docs/dns-challenge.md` apply.
- The provider cannot be deleted, nor its zones shrunk away from the domain, while an application uses it.
- The name is `pr-<number>-<name>` rather than the bare pull request number, so two applications of a project with a pull request #7 do not collide.
