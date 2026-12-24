# Administering the instance

One account is the **instance administrator**. It sets the limits of every team, the outbound policy,
the backup of podkit itself, the catalog and single sign-on providers for the whole instance, and it gets
the `local` server (this host) for its teams. Settings → **Administration** adds a console for the
people and the teams of the instance: who they are, what they use, and four things only the
administrator can do to them. Nobody else sees the menu entry; the pages and the API answer `404` to
everyone else.

## Who the administrator is

The administrator is the account that carries the `instance_admin` mark. The database allows one such
account at most.

- The first account made while the instance is empty carries the mark: the sign-up with the
  [setup token](registration.md). No other path makes an administrator.
- An instance that had no mark before (podkit 0.1.2 and earlier read it as "the oldest account") gets
  it on the oldest account when it is upgraded. Nothing changes for anyone.
- The role can be handed to someone else (below). The old administrator keeps their account, their
  teams and their sessions, but the console, the limits and the rest are gone from the next request on:
  the role is read every time.
- The administrator cannot be suspended or deleted. Hand the role over first.

## Handing the role over

Open the person in Administration → Users and choose **Make administrator**, or call

```sh
curl -s -X POST -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' \
  $PODKIT/api/v1/instance/admin/transfer \
  -d '{"user_id": 123, "password": "…", "code": "123456"}'
```

A session alone is not enough to give the instance away: the request carries the administrator's own
**password** and, when they use two-step verification, a current authenticator or recovery code
(`code`). A wrong password or code changes nothing and counts as a failed sign-in: five of them lock the
administrator's account for a short, growing wait (the same lockout as the sign-in page, one counter: 1 s after the fifth failure, doubling with each
further one, at most 15 minutes),
which refuses the right password for that wait, on the transfer and on signing in. A session that is
already open keeps working, so only someone who holds the administrator's session can run the
guesses, and the wait cannot be set off from another site (see below). That also means a thief of the
administrator's session can keep the real administrator waiting at the sign-in page for up to 15
minutes; an owner of one of their teams can lift the lock from the members page. The new
administrator must be an existing account that is not suspended. The flag moves in one transaction;
two transfers at once give the role to exactly one person. It is audited as `instance.admin_transferred`.
The dashboard asks you to type the new administrator's email first.

An account that has no password (it was made by an identity provider) cannot confirm a transfer. An
administrator whose only second factor is a passkey cannot give the `code` either: set up an
authenticator app (or generate recovery codes) first.

## People

Administration → Users lists name, email, when the account was made, the last sign-in, whether
two-step verification is on, how many teams the person is in, and whether they are active or suspended.
Search matches names and emails. A person's page shows their teams and roles.

- **Suspend.** The person cannot sign in (a clear message says why, also through single sign-on), and
  their sessions and API tokens end at once. The check is in the one place every request resolves a
  session or a token, so it covers the API, the dashboard and the opening of every stream. What
  is already open (a terminal, a log stream, an answer in the model playground) is closed within
  15 seconds, and so it is when a member is removed from a team, or when the session or token that
  opened it ends. Their teams
  keep running: suspending a person blocks the person, not the work. A deploy the person queued that has
  not started yet fails when its turn comes; restores and restore drills they queued still run; pushes and other [webhooks](api.md) (which are authenticated
  by the application's secret, not by a person), scheduled tasks, auto-updates, backups and failover
  go on. Invitations sent to them stay. Their sessions and tokens are not brought back when you lift
  the suspension: they sign in again and make new tokens. Audited as `admin.user_suspended` and
  `admin.user_unsuspended`.
- **Remove second factors.** For a person who lost their authenticator app, passkeys and recovery
  codes, or whose account had a factor added by somebody else. The authenticator app, every passkey,
  the recovery codes and any half-done sign-in are removed and their sessions end; they sign in with
  their password alone and can set up two-step verification again. Make sure the request is really
  theirs first. API tokens and linked sign-ins stay (as after a password reset): suspend the person
  to end their tokens. A team that requires two-step verification still requires it. It is refused
  for the administrator, who manages their own factors on the Security page. Audited as
  `admin.user_second_factors_reset`.
- **Delete.** Removes the account, its sessions, API tokens, two-step verification, passkeys, linked
  sign-ins, memberships, the invitations sent to its address and the pending invitations it sent. What
  the person made in a team stays with the team. Audit events the person caused keep their id but show
  no name afterwards; only `admin.user_deleted` records the name and address. It is refused while the person is the only Owner of a team, and says which. Audited as
  `admin.user_deleted`, with the name and address, since the log can no longer look them up.

## Teams

Administration → Teams lists name, owners, members, servers, when it was made, what it uses (applications,
databases, CPU and memory reserved against the limits) and its status. A team's page adds every kind of
usage and the members.

- **Suspend.** A suspended team can be read, so the owners can see why, but nothing is deployed,
  created, restarted or changed: every request that changes something answers `403 This team is
  suspended…` (a database is read without its connection details, which are a change right), and the check that every container launch passes (deploys, restarts, scheduled runs,
  builds, failover) refuses it too, so no path starts a container. What runs keeps running unless you
  choose **stop everything**, which stops every running application and queues the stop of every running
  database, model and stack, and ends every sandbox. Backups, which podkit starts itself, keep running. Nothing that was
  stopped starts again when you lift the suspension. Audited as `admin.team_suspended` and
  `admin.team_unsuspended`, in the team's own log too.
- **Delete.** Refused while the team has an application, database, model, stack or a server of its own
  (the `local` server does not count), model files, Cloudflare tunnels, DNS providers on the host's last
  `local` server, podkit's own backups on one of its servers or backup targets, or a lent server another
  team still uses, and says what. Delete or move those first, or suspend the team. The
  team's members, settings and audit log go with it, and so do the cron tasks of its own projects (they are not counted as resources, so they do not stop the delete). Audited as `admin.team_deleted` in the log of your first team where you can view the audit log; with none, it goes to the server log. A team's own Owner can delete it too, with the same rule and the same code, unless the team is suspended: see [roles](roles.md#deleting-a-team).

## Volume sources

Only the instance administrator registers host folders that teams may mount, and decides which teams
may. Read [what podkit refuses and what it cannot](volumes.md#what-podkit-refuses-and-what-it-cannot)
before granting one.

## Requests from a browser

The dashboard and the JSON API accept a change (`POST`, `PUT`, `PATCH`, `DELETE`) authenticated by
the session **cookie** only when it comes from podkit's own origin: the `Origin` header must be the
address podkit is reached at (the forwarded host and `X-Forwarded-Proto` behind a proxy, so an `http://`
`Origin` is refused on an HTTPS site), and a request that has no `Origin`
but says `Sec-Fetch-Site: same-site` or `cross-site` is refused with `403`. This matters because
`SameSite=Strict` does not stop another application on a sibling subdomain of the same domain. A
request that names a session or an API token in an `Authorization: Bearer` header is a script's, not a
browser's, and is not asked; neither is one with no `Origin` at all (`curl` with a cookie jar).

Over HTTPS the session cookie is named `__Host-session`: a browser keeps such a cookie only when it
is `Secure`, has `Path=/` and no `Domain`, so another application on a sibling subdomain cannot
plant a `session` cookie of its own at the administrator (session fixation). Only the name that
belongs to the scheme of the request is a session: a plain `session` cookie is ignored on HTTPS. Cookies are
matched by their exact name, so a spelling with percent-escapes (`%5F%5FHost-session`, which a browser
treats as another name a sibling may set) is ignored, and a name that appears twice is no cookie.
Everyone signs in once more after upgrading from a version that named it `session`. Over plain HTTP
(an SSH tunnel to `127.0.0.1`) the cookie stays a host-only `session`.

## What the console never does

It cannot sign in as someone, reset a password, or read an environment variable, a secret, a password
hash, a two-step verification secret or a token. Lists and details carry names, emails, dates, counts
and roles only.

## API

All of these are for the administrator's **session**. An API token never reaches them (`403`, for the
administrator's token as for any other: a token belongs to one team), and anyone who is not the
administrator, or is not signed in, gets `404`. Lists take `q` (search), `limit` (default 50, at most
200) and `offset`, and answer `{"items": […], "total": n, "limit": n, "offset": n}`.

| Request | Does |
| --- | --- |
| `GET /api/v1/instance/users` | people |
| `GET /api/v1/instance/users/{id}` | one person with their teams |
| `POST /api/v1/instance/users/{id}/suspend`, `…/unsuspend` | suspend, lift |
| `POST /api/v1/instance/users/{id}/reset-second-factor` | remove second factors and end sessions |
| `DELETE /api/v1/instance/users/{id}` | delete (`204`) |
| `GET /api/v1/instance/teams` | teams with a usage summary |
| `GET /api/v1/instance/teams/{id}` | one team: members, every usage kind, what blocks its deletion (see below) |
| `POST /api/v1/instance/teams/{id}/suspend` | suspend; `{"stop": true}` also stops what runs |
| `POST /api/v1/instance/teams/{id}/unsuspend` | lift |
| `DELETE /api/v1/instance/teams/{id}` | delete (`204`); `409` says what is left |
| `POST /api/v1/instance/admin/transfer` | hand the role over (`204`) |

`GET /api/v1/instance/teams/{id}` answers `resources` with the counts a delete checks (`applications`, `databases`, `models`, `stacks`, `servers`, `model_files`, `tunnels`, `dns_providers` and `control_plane_backup`, a boolean), and, in the same object, `borrowers` (`[{"team": "carol", "count": 2}]`: the other teams that still have things on a server this team lends), `deletable` and `blockers`. `blockers` holds the sentences a delete answers `409` with, word for word, and is empty exactly when `deletable` is `true`; read it, not the counts alone, to know whether a delete will go through.

`/api/v1/instance/quota-defaults` and `/control-plane-backup` keep working with a token of the
administrator that has the scope, as before.

## Not covered

A request that was already running when the role moved may finish as the former administrator. An administrator with no team cannot open the pages (they live inside a team's settings); the API
works. The console writes its events in the administrator's first team, since the audit log is per
team; an administrator with no team has no log to write to.
