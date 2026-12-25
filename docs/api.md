# API

podkit has a JSON API under `/api/v1`. Anything the web UI does, the API does.

The whole API is described in OpenAPI 3.1: [`crates/core/openapi.json`](../crates/core/openapi.json), and `GET /api/v1/openapi.json` on a running podkit, which needs no token. Each operation says its request and answer, the permission it asks for (`x-podkit-permission`) and the API token scopes that may call it (`x-podkit-token-scopes`). Ids are 64-bit integers, larger than a JavaScript `number` holds exactly. A generated TypeScript client with no dependencies is in [`sdk/ts`](../sdk/ts/client.ts); its `bigint` handling takes care of the ids. A test checks the examples on this page against the description.

## Authenticate

Two kinds of bearer token are accepted:

- a **session token** from `POST /api/v1/auth/login` (email and password). It has every right you have. When the account has two-step verification on, add `"code"` to the body: a 6-digit app code or a recovery code. Without it (or with a wrong one) the answer is 401. Passkeys sign in through the web page only.
- an **API token** (`pk_…`), made in **Settings → API tokens** or with the API. It acts as you, narrowed to the scopes, projects and expiry you gave it. Use these for scripts and CI.

Wrong guesses are throttled, per account and per client address. After 5 wrong passwords, codes or passkey answers on one account within 15 minutes, sign-in waits 1 s, then 2 s, 4 s … up to 15 minutes, and a right password is refused while it waits: the answer is `429` with `Retry-After` and `Too many attempts, try again in N minutes.` An unknown email is counted and answers the same, so nothing says which accounts exist. An address that sends 30 wrong guesses (over any accounts) or 30 wrong API tokens waits the same way. A full sign-in resets the account. A lockout is written to the audit log (`session.locked`), raises a `sign_in_locked` notification for the account's teams, and a member with `update membership` clears it with `POST /api/v1/teams/{team}/members/{user_id}/unlock` or the Unlock button on the Members page.

```sh
export PODKIT=http://127.0.0.1:8080
export PK_TOKEN=pk_1a2b3c4d_…            # shown once when made
curl -s -H "Authorization: Bearer $PK_TOKEN" $PODKIT/api/v1/teams | jq .
```

`POST /api/v1/teams` with `{"name": "..", "slug": ".."}` makes a team and makes the caller its Owner. With `TEAM_CREATION=admin` (the default) only the instance administrator may; anyone else gets `403` with `Only the instance administrator can create teams. Ask them to invite you to a team.` Only the administrator's teams get the `local` server ([registration](registration.md#who-creates-teams)).

### Delete a team

`DELETE /api/v1/teams/{team}?confirm=<the team's slug>` deletes the team and answers `204`. The slug can also be sent as a JSON body, `{"confirm": "<the team's slug>"}`; the query wins when both are there. An empty body counts as none, so a client that always sends `Content-Type: application/json` can still use the query form. The caller must hold `delete team` (the Owner role), and an API token needs the `root` scope and must have been made in this team. The team must hold no application, database, model, stack or server of its own, must leave nothing behind on the host or at Cloudflare, and must not be suspended. See [roles](roles.md#deleting-a-team) for what goes. Errors:

- `400`: `confirm` is not the team's slug (`Type acme to confirm.`), or is sent neither in the query nor in the body; a body that is there but is not valid JSON is refused too. Nothing is deleted.
- `413`: a body over 16 KB.
- `415`: a body whose `Content-Type` is not JSON.
- `403`: the caller is a member without `delete team`; the token lacks `root`; the team is suspended.
- `404`: the caller is not in the team, or it is gone (a second delete of the same team answers this).
- `409`: the team still holds resources (`acme still has 1 application, 1 database. Delete them first, or suspend the team instead.`). It also answers `409` while another team still uses a server the team lends (`acme lends a server that other teams still use: carol (2 things). They must move or delete them first.`), while the team has model files (remove them), Cloudflare tunnels (disable them), podkit's own backups running on its server or writing to its backup target (choose others under Settings → Registration → Backup of podkit itself), or DNS providers while it holds the host's last `local` server (remove them).

The audit log records `team.delete` in the caller's first remaining team where the caller can view the audit log. A caller with no such team gets no audit row; the event is written to the server log.

`GET /api/v1/me` says who the caller is: `id`, `name`, `email`, and for an API token `token` (`id`, `team_id`, `scopes`, `project_ids`; `null` for a session). It never carries the secret, and needs only `read`, also for a project-limited token. The [command line](cli.md)'s `podkit whoami` shows it.

## Names and paths

A project, environment, application or stack name, an application's `git_ref` and its `dockerfile_path` are checked once, at the request, against what the column holds. A name is 1 to 60 characters, `git_ref` and `dockerfile_path` up to 255, and none may contain a control character (a NUL byte, a tab, a line break). Anything else is refused with `422` and the reason, for example `Name must not contain control characters.` or `git_ref must be 1 to 255 characters.`, and nothing is stored.

A row made under something that a delete removed meanwhile (an application, database, stack, model, backup destination, notification channel or scheduled task, as well as a team, project, server or environment) answers `404` for that thing, not `500`.

## API tokens

| Scope | Allows |
|---|---|
| `read` | `GET`. Secrets (such as a database's connection string with its password) are redacted. |
| `read:sensitive` | `read`, and secrets are included. |
| `write` | create and update |
| `deploy` | deploy, restart, stop |
| `delete` | delete |
| `sandbox` | every [sandbox](sandboxes.md) route, and nothing else |
| `exec` | a shell or a command in an application, database or stack service (the terminal's WebSocket). `write` does not include it, and it is off by default. A command in a container can read the container's environment, so this scope reaches its secrets without `read:sensitive` |
| `root` | everything, and the only scope that can manage tokens |

A token is the **intersection** of three things: the scopes it carries, your own permissions in the team (a token never does more than you can), and its project limit. A token works only in the team it was made in; other teams answer `404`. A project-limited token gets `404` for other projects.

Failures: `401` for a missing, unknown, revoked or expired token; `403` when a scope is missing; `404` outside its team or projects. A token never works for the web UI.

A team you are not a member of is `404` for everyone, signed in with a token or a session, on every `/api/v1/teams/{team_id}/…` route and whatever the method or body: the answer never says whether the team exists. A member who lacks a permission still gets `403`.

The secret is `pk_<prefix>_<secret>`. It is shown once, at creation; only a SHA-256 of it is stored, so a lost token cannot be recovered. Revoke it and make another. Revoking takes effect immediately. `last_used_at` is updated at most once a minute.

```sh
# Make a token (needs a session token or a root token).
curl -s -X POST $PODKIT/api/v1/teams/$TEAM/api-tokens \
  -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' \
  -d '{"name":"ci","scopes":["read","deploy"],"project_ids":[3],"expires_in_days":90}'
# → {"id": 7, "prefix": "1a2b3c4d", "secret": "pk_1a2b3c4d_…", …}

curl -s -H "Authorization: Bearer $SESSION" $PODKIT/api/v1/teams/$TEAM/api-tokens   # yours
curl -s -X DELETE -H "Authorization: Bearer $SESSION" $PODKIT/api/v1/teams/$TEAM/api-tokens/7
```

`project_ids` empty or omitted means every project of the team. `expires_in_days` omitted means no expiry.

### Remove a member, and a member's tokens

An Owner takes someone out of the team with `DELETE /api/v1/teams/{team}/members/{user_id}` (`204`). It needs `delete membership` and the `root` scope for a token, like every change to members, and goes through the same check and team lock as a role change, so the team's only Owner is never removed (`409`) even when two Owners remove each other at the same moment: one goes, the other stays. Someone cannot remove themselves (`400`) or a member whose role can do more than their own (`400`); someone who is not in the team is `404`.

Removing ends what the team itself controls, and nothing else:

- **Tokens.** Every API token the person made in this team is deleted in the same transaction, so each stops working at once (`401`). A token that is being made while the removal runs does not survive it. Their tokens in other teams are untouched.
- **Session.** Their session keeps signing them in, to the teams they are still in. The removed team answers `404` to it on every route, like any team that is not theirs. Open terminals, log streams and playground answers in the team are closed within 15 seconds; a log stream ends with its `end` event.
- **Invites.** Open invites to their address in this team are deleted, so an old link cannot bring them back, and open invites they sent go if their sender may no longer make them.
- **Single sign-on.** A provider of this team does not add them again at their next sign-in, whatever case the provider spells their address in and even if their account is deleted and made again: the removal is remembered by the address in lower case. A sign-in through a provider also finds an existing account whose address differs only in case instead of making a second one (and refuses when two accounts differ only in case and neither is exact). Adding them or inviting them again ends the removal.
- **Queued deploys.** A deploy they queued and that has not started fails, as for a suspended person. Restores and restore drills they queued still run.
- **Notifications.** Their read marks for the team are dropped; the team's events are not shown to someone outside the team.

What stays, because it does not depend on the person being a member: **secrets they could read** (an application's webhook secret still starts deploys at `POST /api/v1/webhooks/deploy/{id}`, environment variable values and database passwords they saw are still valid), **scheduled tasks and notification channels they created** (they keep running and keep sending events to their webhook or address), and everything they made in the team (applications, deployments, …), which stays with the team. After removing someone you do not trust, rotate the webhook secrets, database passwords and variables they could see, and review the scheduled tasks and notification channels. Their account and their other teams are untouched.

An Owner lists and revokes the API tokens members made in the team. It needs the `read api_token` and `delete api_token` permissions, which only Owner holds and no role can be given by someone who lacks them, and the `root` scope for a token:

```sh
M=$PODKIT/api/v1/teams/$TEAM/members/$USER_ID
curl -s -H "Authorization: Bearer $SESSION" $M/api-tokens            # same shape as the list above, no secrets
curl -s -X DELETE -H "Authorization: Bearer $SESSION" $M/api-tokens/7   # → {"id": 7}; it stops at once
curl -s -X DELETE -H "Authorization: Bearer $SESSION" $M                # remove the member: 204
```

A token that is not that member's in this team is `404` (`TokenNotFound`). As for removing, a member whose role can do more than the caller's is `400` for revoking and is left out of the lists. The audit log records `member.remove` (with `role_id`, `tokens_revoked` and `invites_dropped`), `api_token.revoke` for each token that went with the member (with `user_id` and `reason: "member.remove"`) and `api_token.revoke` with the `user_id` when an Owner revokes one. In the dashboard it is Settings → Members: "Remove from team" in a row's menu, confirmed by typing the member's email address, and a card of the members' tokens with a revoke button each.

### Terminals and commands

`GET /ws/terminal/{resource}?team=&project=&cols=&rows=` is the WebSocket of the [web terminal](roles.md): `app-{id}`, `database-{id}` or `stack-{id}-{service}`. A session needs `create terminal`; an API token also needs the `exec` scope (`root` includes it). `sandbox-{id}` and `host-{server}-{container}` take `root` from a token, as before: `exec` does not reach them. A token's open terminal ends within about fifteen seconds of the token being revoked or expiring, or its owner losing the team or the permission.

Without `exec=true` it is the container's shell. With `exec=true` (applications, databases and stack services) the first text frame is `{"type":"exec","argv":["ls","-l"],"tty":false}`, and the arguments run as they are, with no shell. Binary frames towards the server are input; `{"type":"eof"}` ends it (without a TTY) and `{"type":"resize","cols":80,"rows":24}` resizes it. Each binary frame back starts with one byte, `1` for standard output (all of a TTY's) or `2` for standard error. The session ends with `{"type":"exit","code":0}` or `{"type":"error","message":"…"}`. The server's agent must be of this release; an older one is refused by name and version. Audited as `terminal.start` and `terminal.end` with the token; the command and what is typed are not recorded.

### Resolved variables

`GET /api/v1/teams/{team}/projects/{project}/applications/{app}/env-vars/resolved` answers `{"variables":{…},"unresolved":[…]}`: the application's own and inherited shared variables with database and external references filled in, for [`podkit run`](cli.md). It needs `read env_var` and `update env_var`, plus what writing each reference takes (`read` and `update database` for a password, `read secret_provider`, `read external_resource`), and an API token needs `read:sensitive`. Variables that read a secret provider are only resolved by a deploy, so they are named in `unresolved` and left out. Every call is audited as `env.reveal` with the application and the names, never the values.

## Promote between environments

Deploys the image an application runs now to the matching application of another environment of the same project, without building it again. How the match is found and what the target keeps is in [environments.md](environments.md#promote).

```sh
A=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/applications/$APP   # the source, e.g. api-staging
curl -s -H "Authorization: Bearer $PK_TOKEN" $A/promote | jq .
# → {"application_id": …, "environment": {"id": …, "name": "Staging", "slug": "staging"},
#    "source": {"deployment_id": 9203, "commit_sha": "3e7b119…", "image": "podkit-app-12:3e7b119"},
#    "destinations": [{"environment": {…production…}, "application": {"id": 14, "slug": "api", "server_name": "node-01",
#      "running_deployment_id": 9150, "running_image": "…"}, "refusal": null, "moves_image": false, "already_running": false}]}
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"environment_id": 42, "deployment_id": 9203}' $A/promote
# → 202 {"id": …, "application_id": 14, "status": "queued", "image_tag": "podkit-app-12:3e7b119",
#        "promoted_from": 9203, "promoted_from_environment": "Staging", …}
```

`GET` needs `read application` and `read deployment`; `POST` needs `create deployment` (what deploying the target needs) and, for a token, the `deploy` scope. `source` is `null` when nothing runs. A destination with no matching application has `application: null` and a `refusal` saying what was looked for. `deployment_id` is optional: when given and the source now runs another deployment, the answer is `409`, so you never ship a release you did not look at. Its own environment, nothing running, or no match is `400` with the reason; an environment of another project is `404`. The new deployment is a normal one of the target: poll it at `…/applications/{target}/deployments/{id}`. Deployment responses carry `promoted_from` and `promoted_from_environment` when they were promoted. The event is `app.promote`, on the target, with the source environment, application, deployment and image.

## Sign up

```sh
curl -s -X POST $PODKIT/api/v1/auth/register -H 'Content-Type: application/json' \
  -d '{"name":"Ada","email":"ada@example.com","password":"correct horse battery","setup_token":"3f9c…"}'
```

Registration is throttled per client address like sign-in: 30 registrations from one address in 15 minutes, then `429` with `Retry-After` (1 s, 2 s, 4 s … up to 15 minutes), whether or not they made an account. Sign-up with an invite is counted the same way. Hashing the passwords of new accounts has its own permit and a short queue, so a burst of sign-ups never holds up sign-in; when the queue is full the answer is `429` with `Retry-After: 5`.

`201` on success. While no account exists, `setup_token` is required: the one-time token podkit printed in its log when it started (or `SETUP_TOKEN`). Without it the answer is `403` (`a setup token is required …`), with a wrong one `403` (`wrong setup token …`), and wrong ones are throttled like wrong passwords (`429` with `Retry-After`). Once the first account exists the field is ignored and `REGISTRATION` decides. To sign up with an invite, send `"invite": "<token from the link>"` instead; `email` must be the invited address.

## Passwords

Changing a password is for a signed-in person (a session; API tokens get `403`). Resetting a forgotten one needs no sign-in. What each does to sessions, second factors and API tokens is in [registration](registration.md).

```sh
curl -s -X POST -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' \
  $PODKIT/api/v1/auth/password \
  -d '{"current_password":"correct horse battery","new_password":"a brand new passphrase","code":"123456"}'
# → 200 {"sessions_ended": 2}
```

`code` is an authenticator app code or a recovery code, needed only when the account has two-step verification (`401` `two-step verification code required` without it, `400` when it is wrong). A wrong current password or a new one shorter than 8 characters is `400`; wrong guesses are throttled like sign-in (`429` with `Retry-After`). Every other session of the account is signed out and the one that sent the request stays. An account made by an identity provider has no password: `400`.

```sh
curl -s -X POST -H 'Content-Type: application/json' $PODKIT/api/v1/auth/password/forgot -d '{"email":"ada@example.com"}'
# → 202, with an empty body, whether or not an account uses that address
curl -s -X POST -H 'Content-Type: application/json' $PODKIT/api/v1/auth/password/reset \
  -d '{"token":"<token from the link>","password":"a brand new passphrase"}'
# → 204
```

`forgot` emails a link to `PUBLIC_URL/login/reset/{token}` through the instance's relay (`SMTP_*`). On an instance with no relay it answers `400` (`This instance cannot send email …`), which says something about the instance and nothing about the address. `429` past 10 requests per client address in 15 minutes; an account is sent at most 3 mails an hour, silently. `reset` answers `400` for a link that is unknown, used, expired or whose account cannot reset, and a password that is too short does not use the link up. A reset ends every session of the account but does not sign anybody in; two-step verification still applies at the next sign-in, and API tokens, passkeys and linked sign-ins are not removed.

## Invites

A member with `create membership` invites an address with a role; reading the list needs `read membership`, revoking `delete membership`. The role may not grant anything the inviter's own role does not. API tokens need the `root` scope for every change, like members.

```sh
I=$PODKIT/api/v1/teams/$TEAM/invites
curl -s -X POST -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' $I \
  -d '{"email":"dee@example.com","role_id":2}'
# → 201 {"id": 9, "email": "dee@example.com", "role_id": 2, "role_name": "Member", "invited_by": "Ada",
#        "created_at": "…", "expires_at": "…", "expired": false,
#        "emailed": true, "link": null, "note": null}
curl -s -H "Authorization: Bearer $SESSION" $I                          # open invites, expired ones too
curl -s -X POST -H "Authorization: Bearer $SESSION" $I/9/resend         # a new link, 7 more days
curl -s -X DELETE -H "Authorization: Bearer $SESSION" $I/9              # revoke: the link stops working
```

The email goes through the team's SMTP relay (`…/notifications/smtp`) with a link built from `PUBLIC_URL`. When it cannot be sent (no relay, no `PUBLIC_URL`, or the relay refused), the invite is still made: `emailed` is `false`, `note` says why and `link` holds the link, this once. Nothing else ever returns it; only its SHA-256 is stored. Errors: `409` when the address is already a member or already has an open invite (resend it), `400` for another team's role or one wider than yours, `429` past 20 invite emails per team per hour (new and resent).

The link opens `/invite/{token}`. A new address signs up there (or with `POST /api/v1/auth/register` and `"invite"`, above), whatever `REGISTRATION` says. An address that has an account signs in and accepts:

```sh
curl -s -X POST -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' \
  $PODKIT/api/v1/auth/invites/accept -d '{"token":"<token from the link>"}'
# → {"team_id": 3}
```

Accepting needs a session (not an API token) whose email is the invited one; the link of someone else is `400` and stays usable for them. A link works once and for 7 days; after that, or once revoked, it is `404` (`this invite is not valid any more; ask for a new one`). The audit log records `invite.create`, `invite.resend`, `invite.revoke` and `invite.accept`. Emails are stored in lower case. An invite whose sender has since lost `create membership`, no longer holds everything its role grants, or whose account is gone answers `404` like any dead link, and a role change drops such invites (`member.update` then carries `invites_dropped`). A person signed out who opens a link for an existing account is sent to `/login?next=/invite`: the token waits in an `HttpOnly`, `SameSite=Strict` cookie scoped to `/invite` for an hour, never in the sign-in URL.

`POST …/members` adds an existing account without an invite, and only for the instance administrator and for an account that already shares a team with the caller. Any other address, registered or not, answers the same `422` (`That person can't be added directly. Invite them by email instead…`), so the answer never says who has an account, and an address that anyone could have registered without proving it is theirs is never put into a team on a typist's word: invite it, and the holder of the address accepts.

The same role rule holds for `POST …/members` and `PATCH …/members/{user_id}`: the role given may not grant anything the caller's own role does not (`400`), and nobody changes the role of a member who can do more than they can (`400`).

## Roles

Five built-in roles exist in every team (Owner 1, Member 2, Admin 3, Developer 4, Viewer 5; see [roles.md](roles.md) for what each holds), and a team may define its own. Listing needs `read role`; making, changing and deleting need `create role`, `update role` and `delete role`. API tokens need the `root` scope for every change, like members.

```sh
T=$PODKIT/api/v1/teams/$TEAM
curl -s -H "Authorization: Bearer $SESSION" $PODKIT/api/v1/permissions     # what a role can hold
# → [{"action": "create", "resource": "application", "label": "Create applications"}, …]
curl -s -H "Authorization: Bearer $SESSION" $T/roles
# → [{"id": 1, "name": "Owner", "built_in": true, "members": 1,
#     "permissions": [{"action": "create", "resource": "team"}, …]}, …, {"id": 812…, "name": "QA", "built_in": false, …}]
curl -s -X POST -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' $T/roles   -d '{"name":"QA","permissions":[{"action":"read","resource":"project"},{"action":"create","resource":"deployment"}]}'
# → 201 the role, as in the list
curl -s -X PUT -H "Authorization: Bearer $SESSION" -H 'Content-Type: application/json' $T/roles/$ROLE   -d '{"name":"Testers","permissions":[{"action":"read","resource":"server"}]}'   # replaces name and permissions
curl -s -X DELETE -H "Authorization: Bearer $SESSION" $T/roles/$ROLE            # 204
```

`GET /permissions` needs any signed-in user and lists every permission a role may hold with a label for a person; `create team` is not in it. The role id goes to `role_id` of invites and members, above. Errors:

- `400`: the name is empty, over 30 characters or has control characters; a permission is unknown or is `create team`; the list is empty.
- `403`: the role would hold permissions you don't hold (`You can't give a role permissions you don't hold yourself: delete project, delete team.`), or you edit a role that can do more than yours, or you lack the `create`, `update` or `delete role` permission.
- `404`: the role is not in this team (another team's role id answers like one that does not exist).
- `409`: the name is taken in this team or is a built-in role's (in any letter case); the role is built in; the role is still held (`2 members hold this role. Give them another role first.`), named by an open invite, or mapped by a single sign-on group.

The audit log records `role.create`, `role.update` and `role.delete`.

## Volumes

See [volumes.md](volumes.md) for what they are. Under `/api/v1/teams/{team}/projects/{project}`:

```sh
curl -b "$C" "$P/volumes?environment_id=7"   # read volume; size and mounters, never content
curl -b "$C" -H 'content-type: application/json' $P/volumes \
  -d '{"name": "nginx.conf", "kind": "file", "content": "server { listen 80; }\n"}'
# → {"id": …, "environment_id": …, "server_id": null, "name": "nginx.conf", "kind": "file",
#    "standalone": true, "size": 22, "podman_name": "podkit-vol-…", "created_at": "…"}
curl -b "$C" -H 'content-type: application/json' $P/volumes \
  -d '{"name": "uploads", "kind": "data", "server_id": 1}'
curl -b "$C" -X PUT -H 'content-type: application/json' $P/applications/12/volumes/34 \
  -d '{"mount_path": "/etc/nginx/nginx.conf", "read_only": true}'
```

| Request | Needs | What it does |
|---|---|---|
| `GET /volumes`, `POST /volumes` | `read volume`, `create volume` | list (with `environment_id`) or make a standalone volume; `server_id` for data only, `content` for a file, `source_id` and `subpath` for a folder of a [volume source](volumes.md#volume-sources), `kind: "tmpfs"` with `size_mb` |
| `GET /volumes/{id}` | `read volume` | with `mounted_by` and, for a file and a caller with `update volume` (an API token also needs `read:sensitive`), `content` |
| `PATCH /volumes/{id}` | `update volume` | `name`, or a file's `content`; redeploys nothing, the answer lists `mounted_by` |
| `DELETE /volumes/{id}` | `delete volume` | `409` naming the applications while mounted |
| `PUT /applications/{app}/volumes/{volume}` | `update application`, `read volume` | attach: `mount_path`, `read_only`; `400` for another environment or a data volume on another server, `409` for a taken path |
| `DELETE /applications/{app}/volumes/{volume}` | `update application`, `read volume`; `delete volume` when the data goes | detach; a volume made from this application that nothing else mounts is deleted |
| `GET`, `POST /applications/{app}/volumes` | `read volume`, `create volume` | the application's mounts; `{"mount_path": "/data"}` makes a data volume of its own |

Each `…/volumes/{volume}/backups` route of an application also exists as `…/volumes/{volume}/backups`
of the project.

`GET /api/v1/teams/{team}/volume-sources` (`read volume`) lists the sources granted to the team: `id`,
`name`, `server_id`, `server`, `isolation`, `read_only`, never the folder on the host.

The administrator manages them under `/api/v1/instance/volume-sources`: `GET`, `POST`
(`name`, `server_id`, `root`, `isolation` `per_team` or `whole`, `read_only`, `relabel` `none` or
`shared`), `PATCH /{id}` (`name`, `read_only`, `relabel`), `DELETE /{id}` (`409` while volumes use it),
`POST /{id}/test`, and `PUT` or `DELETE /{id}/grants/{team}`.

## Connection pooling

`PUT …/databases/{id}/pooler` turns PgBouncer on for a Postgres database, `DELETE` turns it off; the connection then has `pooled_url` beside `internal_url`. See [Connection pooling](pooling.md).

`POST …/databases/{id}/upgrade` moves a Postgres database to a newer major version; see [Postgres major version upgrades](database-upgrades.md).

## Data view

`…/databases/{id}/data/…` lists a Postgres or MySQL database's tables and rows, runs one read-only statement and, with the team's write mode, edits single rows. See [Data view](data-view.md).

## Sandboxes

See [sandboxes.md](sandboxes.md). Under `/api/v1/teams/{team}/sandboxes`: `GET` and `POST`, `GET …/templates`, `GET …/runtimes` (and `PUT` for the instance administrator, with a session), and per sandbox `GET`, `DELETE`, `…/exec`, `…/file`, `…/files`, `…/extend` and `…/kill`.

## Logs on a server several teams share

Every administrator team's `local` server is one machine with one agent, and so are two teams' rows for the same remote server, or a server one team lends another. The agent is told about all of them at once:

- A line is forwarded only to the backend of the team that owns the application, database, model or stack. A resource the agent has not been told of yet is stored and forwarded nowhere: a new resource's first lines, written before the next hand-over (within `METRICS_INTERVAL_SECS`, 30 s by default), are not forwarded later.
- Each team's retention and size cap apply to its own lines. The cap is per team per server, so a shared server can hold the sum of them. Lines no team claims (of a deleted resource) are kept to the longest retention and largest cap among the teams.
- An agent older than this keeps one setting for the machine. It gets forwarding only while one team uses the server; otherwise nothing is forwarded, and `GET …/logs/settings` (`not_forwarded_from`) and the Logs page name the server. It keeps every line to the longest retention and largest cap among the teams.
- An agent newer than the control plane forwards nothing until the control plane is updated.

## Request log

`GET`, `PUT …/applications/{app}/requests/settings` (`read application`, `update application`) read and set `enabled`, `retention_hours` (1 to 168), `keep_query` and `client_ip` (`full`, `masked`, `none`). `GET …/applications/{app}/requests` (`read application`) searches what was recorded. See [request-log.md](request-log.md).

## External resources

See [external-resources.md](external-resources.md). Under
`/api/v1/teams/{team}/projects/{project}`:

```sh
curl -b "$C" -H 'content-type: application/json' $P/external-resources \
  -d '{"name":"billing-db","preset":"postgres","detail":"db.example.com",
       "variables":[{"key":"PGHOST","value":"db.example.com"},
                    {"key":"PGPASSWORD","source":"secret","value":"${{secret.vault.billing:password}}"}]}'
```

| Request | Needs | Notes |
|---|---|---|
| `GET /external-resources`, `POST /external-resources` | `read external_resource`, `create external_resource` | the list takes `?environment_id=`; variables are names and sources, plus the reference of a secret one |
| `GET /external-resources/{id}` | `read external_resource` | with `used_by`: what refers to it and by which variables |
| `PATCH /external-resources/{id}` | `update external_resource` | `preset`, `detail`, `set` (variables added or replaced), `unset` (names); no rename |
| `DELETE /external-resources/{id}` | `delete external_resource` | `409` naming what still refers to it |

A literal value is returned by no endpoint.

## Move an application, drain a server

Moves an application to another server of the team. It keeps its settings, variables, domains, volumes' contents and history; only its server changes. How it goes depends on the application:

| Method | When | What happens | Downtime |
|---|---|---|---|
| `redeploy` | no volumes | The image it runs is copied to the target (the relay a remote build uses) and started there through the normal deploy, with its health check. Once it is up the application points at the target and the old container is removed. If the deploy fails the application stays where it was. | next to none |
| `stop_copy` | named volumes | It is stopped, each volume is archived to the backup destination you pick and restored on the target (into a volume of the same name), and it is started there. The volumes on the old server are kept until you remove them. If a step fails it is put back and started again where it was. | from the stop until it runs on the target |
| `rebuild` | the old server does not answer | Nothing can be copied: the target builds the branch again (git) or pulls the image reference again (registry). Not possible with volumes. | until it runs on the target |

Refused, with the reason: its own server, a target that is not ready or is draining, a target with an application of the same slug, a move or deploy already in flight, a pull request preview, a Tailscale sidecar, model or MCP links (they go through the old server's gateway), user networks of the old server, and volumes without a backup destination (or on a server that does not answer). The plan also says what you have to do afterwards: the generated address changes (it has the server's address in it), custom domains need their DNS pointed at the new server, and resources of the same environment that stay behind can no longer be reached by name. Older images stay on the old server, so roll back by redeploying. A stopped application is moved without being started. Podman's checkpoint and restore (CRIU) is not used: a restored container would keep the old server's routing labels and addresses.

```sh
A=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/applications/$APP
curl -s -H "Authorization: Bearer $PK_TOKEN" $A/move | jq .
# → {"application_id": …, "server": {"id": 1, "name": "node-01", "status": "active", "draining": false},
#    "volumes": 0, "backup_targets": [{"id": 5, "name": "B2"}], "active": null,
#    "candidates": [{"server": {"id": 2, "name": "node-02", …}, "movable": true, "method": "redeploy",
#      "method_label": "Redeploy the running image", "downtime": "Next to none: …", "starts": true,
#      "refusals": [], "warnings": ["The generated address changes from …"]}]}
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"server_id": 2, "backup_target_id": 5}' $A/move      # backup_target_id only with volumes
# → 202 {"id": …, "status": "queued", "method": "redeploy", "from_server": "node-01", "to_server": "node-02",
#        "step": "waiting for its turn", "deployment_id": null, …}
curl -s -H "Authorization: Bearer $PK_TOKEN" $A/moves      # the last ten, newest first: status, step, error
```

`GET …/move?backup_target_id=5` judges volume moves as if that destination were picked. Reading needs `read application` and `read server`; moving needs `update application` and `read server`, plus `create backup` when volumes are copied, and for a token the `write` scope. A move is `queued`, `running`, then `succeeded`, `failed` or `cancelled`; `step` says what it does now or how it ended, `deployment_id` is the deploy it started on the target. While it runs, deploys, restarts and rollbacks of the application answer `409`. The event is `app.move`.

**Draining** a server moves every application that can move to one server you pick, one at a time (quick ones first, the ones that stop last), and marks the server draining: it is left out of the create forms, creating an application, database, stack or model file on it answers `409`, and builds that would go to it run where the application runs. Databases, stacks, models and model files stay, with the reason in the report; scheduled tasks that run an image of their own are pointed at the target. The mark stays after the drain ends, until you take it off. Applications that other teams run on a server you lent them move too, as long as their team may use the target (lend it to them first); otherwise they stay and the report says so. One with volumes on a lent server is copied through backup destinations of its own team, never one picked for the drain: each volume needs a destination chosen on its Backups page, or the application stays, without being stopped. When archiving or restoring one fails, the drain report does not repeat the storage error; that team reads it on the volume's Backups page.

```sh
S=$PODKIT/api/v1/teams/$TEAM/servers/$SERVER
curl -s -H "Authorization: Bearer $PK_TOKEN" "$S/drain?target_server_id=2" | jq .
# → {"server": {…, "draining": false}, "draining_since": null, "targets": […],
#    "items": [{"kind": "application", "id": …, "name": "web", "project": "shop", "outcome": "pending",
#               "method": "redeploy", "verdict": {…}},
#              {"kind": "database", …, "outcome": "kept", "detail": "Databases are not moved: …"}],
#    "backup_targets": […], "latest": null}
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"target_server_id": 2, "backup_target_id": 5}' $S/drain    # → 202, the drain and its report
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $S/undrain   # take the mark off, stop a running drain
```

Each report item has an `outcome`: `pending`, `moving`, `moved`, `failed`, `kept` (stays, `detail` says why) or `skipped` (the drain was stopped first). The drain ends `succeeded` (everything moved), `partial`, `failed` or `cancelled`. Stopping a drain lets the move in flight finish and starts no other. Reading needs `read server`, draining and undraining `update server` (and `create backup` with a destination). The events are `server.drain` and `server.undrain`.

The **local** server has an address it is reached at from outside, which the generated `<app>.<address>.sslip.io` names use (until it is set they name `127.0.0.1`, which only works on the machine itself). `PUT $S/address` with `{"address": "203.0.113.7"}` sets it (an IPv4 address that is not loopback; a private one is fine) and `{"address": ""}` puts `localhost` back; the answer is the server. The generated names are made either way, but an uptime check is made for one only if podkit's own requests may reach that address ([outbound](outbound.md)): a documentation or reserved address never gets one, and a private address gets one only while `outbound_private` is `allow`. It is refused for a remote server, whose address is its hostname, and needs `update server`. The event is `server.address`. The same field is on the local server's page, under **Public address**.

A server's **reverse proxy** (Traefik or podgate) is chosen with `PUT $S/proxy`:

```sh
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"proxy": "podgate"}' $S/proxy      # "traefik", "podgate", or null / "" for the instance default
# → {"proxy": "podgate", "switched": true, "switching": false}
```

`switched` is `true` when the server ran a proxy and it was replaced before the call answered (routed applications are unreachable meanwhile). Otherwise the server starts the chosen proxy at its next routed deploy: that is also the answer when the server's agent does not answer at the moment of the call, where the choice is stored without a marker and the status sync does not apply it, so send the call again once the agent is back to apply it at once. When the agent could not finish the switch the answer is `202` with `"switching": true`: the choice is stored, and podkit finishes the switch at its next status check, within about 30 seconds of the agent answering. Once an attempt has failed the answer also has `error` (why, as the agent or podkit said it) and `failed_at` (RFC 3339). The attempts are the call itself and then the status sync's checks, every 30 seconds, so podkit stops after about five minutes (ten attempts): `GET /servers` lists the switch as `proxy_switch: {error, failed_at, failures, gave_up}` (`gave_up` is `true` from the tenth failure on), and the server's page shows the same. A new `PUT` starts the count again, which is why its own answer never says `gave_up`. Each failed attempt is in the audit log as `server.ingress_proxy_failed`. The switch runs on its own task, so it ends even if this call's connection drops, which is what happens to a call sent through the proxy being replaced; see [install](install.md#switching-the-proxy) for what was proven live, for which agents, and what an older agent does. Another switch on the same host at the same time answers `409` (the claim is per host: servers that share a host share its proxy). An unknown name answers `422`. It needs `update server` and, for a token, the `write` scope. The event is `server.ingress_proxy`. After switching to podgate, redeploy every application on the server: until then it is not routed. Switching back to Traefik needs no redeploy, except for applications that use raw Traefik labels, which podgate does not read. The proxy belongs to the host: the choice is stored on every server of the host (every team's `local` server, or the servers that reach the same remote agent), so a deploy through any of them asks for the same proxy.

`DELETE /api/v1/teams/{team}/servers/{server}` (permission `delete server`) never deletes the local server. It is refused with `409` while an application, database, model or stack runs on the server, and while scheduled tasks, metric alerts, firewall rules, a Cloudflare tunnel or an environment's server pool still name it: the answer lists them (`This server is still named by scheduled tasks (nightly), metric alerts (disk-high). Remove or move them first.`). What is the server's own goes with it: its firewall settings and state, build settings, egress policy, networks, server grants to other teams, drain and failover history, metrics, image scans with their SBOMs and findings, and the jobs queued or running on it (a running job's last write then finds nothing). Nothing is removed on the host itself.

`DELETE /api/v1/teams/{team}/projects/{project}/applications/{id}` stops new deploys of the application, cancels its queued and running deploys and waits (up to 30 seconds) for them to stop (a deploy that another control plane on the same database runs is not signalled: the delete waits for it to end by itself, and is refused after the 30 seconds if it has not), removes its containers, images and volumes from the server, and only then deletes the application. When a deploy does not stop, or the server cannot be asked or refuses, the answer is `409` with the reason and the application is kept (and takes deploys again), so the delete can be tried again. An application that never ran, or whose server never got an agent, has nothing on a server to remove.

For a server that does not answer, delete anyway with `DELETE …/applications/{id}?force=true&confirm=<the application's slug>`. It needs the same permission and the slug typed as `confirm`. podkit asks the server's agent once more, at that moment (the status in the database is not enough: one missed check marks a server unreachable); an agent that answers is treated as usual, containers removed and `force` ignored. Only when it does not answer, or was never installed, is the application deleted and its containers and volumes left where they are; the answer says `"note": "Containers on <server> were not removed; remove them there."` and the audit event `app.delete` records `containers_removed: false` and the server. The dashboard offers "Delete anyway" in the delete dialog when a delete is refused for that reason. A preview's teardown does the same by itself when its server does not answer. Databases and stacks on a server that is gone have no forced delete yet: today the only way to retire such a server is to bring its agent back, or to move or delete them while it answers; there is no other way.

Databases and stacks are removed by a job, so a server that does not answer leaves the row `failed` and the server cannot be retired. `DELETE …/databases/{id}?force=true&confirm=<the database's name>` and `DELETE …/stacks/{id}?force=true&confirm=<the stack's slug>` work like the application's: the same permission (`delete database`, `delete stack`), the name or slug typed exactly (else `400`), and podkit asks the agent once more; one that answers is treated as usual (`202`, the job removes the containers and then the row, `force` ignored). Only when it does not answer, or was never installed, the row is deleted at once, its queued and running jobs are cancelled, and the answer is `200` with `"id"` and `"note": "Containers on <server> were not removed; remove them there."`. The containers, network and volumes stay where they are, and the audit event `database.delete` or `stack.delete` records `containers_removed: false` and the server.

An environment cannot be deleted while it holds applications, databases, models, stacks, scheduled tasks or shared variables; the answer names them (variables by key, never value).

Image scanning settings are `GET` and `PUT /api/v1/teams/{team}/security/servers/{server}` with `{"enabled", "cpus", "memory_mb", "retention_days"}` (`retention_days` is left unchanged when omitted). A scan is deleted, with its SBOM and findings, once it is older than `retention_days` (1 to 3650, default 30), unless it is the newest scan of a resource, which is kept however old. So a deployment older than the retention no longer shows its scan on the deploy page, only the resource's current one. Scans of deleted resources go too. The prune runs hourly and deletes 1000 scans at a time, so the first one after an upgrade is not one long statement.

## Quotas and default limits

`GET /api/v1/teams/{team}/usage` lists every kind with `used`, `limit`, `percent`, `level` and `source` (`default`,
`admin`, `billing`, or `null` without a limit). `PUT .../usage/limits` (instance administrator only, member of the team or not; owners get `403`) sets or, with `null`,
removes limits.

`GET` and `PUT /api/v1/instance/quota-defaults` read and change what a team made by anyone but the administrator
starts with. Administrator only: anyone else gets `403`. `PUT` takes `{"limits": {"applications": 5, "models":
null}, "container": {"cpu_millis": 500, "memory_mb": 512}}`: a kind to its default (`null` for none), and the
container limit given to what a limited team makes without one. `container` also takes `build_cpu_millis` and
`build_memory_mb`, the cap on the builds of a team with a CPU or memory limit. Left out stays; the answer has every kind. It
changes no team that exists, and is audited as `quota.defaults`. A team with a CPU or memory limit must set one on
what it makes: it is filled in with that container limit, and an update that removes it answers `400` with `This
team has a CPU limit, so set a CPU limit on the application.` See [quotas](quotas.md).

## Instance administration

Nothing under `/api/v1/instance` is for an API token, whatever its scopes and whoever its user is: a token belongs to one team, and the instance's settings (limits, defaults, outbound policy, backup of podkit itself, the console) are the administrator's own, with a signed-in session. `PUT /api/v1/teams/{team}/usage/limits` and `POST /api/v1/templates/refresh` (the catalog is the whole instance's) are the same. A token gets `403` on all of them.

`/api/v1/instance/users`, `/api/v1/instance/teams` and `POST /api/v1/instance/admin/transfer` list, suspend, reset the second factors of and delete
people and teams and hand the administrator role over. Administrator's session only: a token gets `403`, anyone else
`404`. See [administration](administration.md). `GET /api/v1/instance/teams/{id}` also says whether the team can be deleted and why not (`resources.deletable`, `resources.blockers`).

## Outbound limits

`GET` and `PUT /api/v1/instance/egress` read and change what the containers of limited teams (a CPU or memory limit) may not reach. Instance administrator only, and only with a signed-in session: anyone else, and every API token whatever its scopes, gets `403`. `PUT` takes any of `enabled`, `enforcement` (`required` or `best_effort`), `blocked_ports`, `blocked_cidrs`, `max_connections` and `new_per_second` (`0` is no limit); left out stays, an unknown field or a bad port or range answers `400`/`422` and stores nothing. The answer also has `servers`, each with `state` (`enforced`, `not_enforced`, `idle` or `unknown`), `reason`, `backend`, `containers` and `builds` (always `false`), and `exempt_teams`. `PUT /api/v1/instance/egress/teams/{team}` with `{"exempt": true}` exempts a team. The events are `egress.settings` and `egress.exempt`. See [abuse limits](abuse-limits.md).

## Cloudflare Tunnel

Accounts (`/api/v1/teams/{team}/cloudflare-accounts`: `POST {"name", "account_id", "api_token"}`, `GET`, `DELETE /{id}`) hold the API token a tunnel is made with; it is checked with Cloudflare on `POST` and never returned. A server's tunnel is `GET`, `PUT {"cloudflare_account_id"}` and `DELETE` on `/api/v1/teams/{team}/servers/{server}/tunnel`, and a custom domain asks for it with `"via_tunnel": true`. `DELETE` answers `{"enabled": false}`, with a `note` when the server's agent did not answer (asked once, at that moment): the tunnel is then deleted at Cloudflare and forgotten, and `cloudflared` is not stopped on the host. If the account's token expired or was revoked, Cloudflare refuses to delete the tunnel and everything that waits for it refuses too (a tunneled domain, the account, the server). `PUT /cloudflare-accounts/{id}/token` with `{"api_token"}` (permission `update domain`) replaces the token after Cloudflare confirms the new one for the account, and the tunnels made with the account keep working. To give the tunnel up instead, `DELETE …/servers/{server}/tunnel?force=true&confirm=<the server's name>` forgets it whatever Cloudflare and the agent say: both are still tried, the tunnel and the domains served through it are turned off in podkit, and the `note` says what Cloudflare kept (the tunnel, its routes and the DNS records, to be removed in its dashboard). The audit event `server.tunnel_disable` records `forced`, `deleted_at_cloudflare` and `domains_released`; replacing a token records `cloudflare_account.token_replace`. See [Cloudflare Tunnel](cloudflare-tunnel.md).

## Registries

A saved registry is a login for a private container registry. Image applications, stacks and templates pick one with `registry_id` instead of carrying credentials. The password is write-only: no response ever contains it.

```sh
curl -s -X POST $PODKIT/api/v1/teams/$TEAM/registries \
  -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"GitHub","url":"ghcr.io","username":"robot","password":"ghp_…"}'

curl -s -H "Authorization: Bearer $PK_TOKEN" $PODKIT/api/v1/teams/$TEAM/registries
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $PODKIT/api/v1/teams/$TEAM/registries/5/test   # log in from the server
curl -s -X PATCH -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"GitHub","username":"robot","password":"new-token"}' $PODKIT/api/v1/teams/$TEAM/registries/5   # omit password to keep it
curl -s -X DELETE -H "Authorization: Bearer $PK_TOKEN" $PODKIT/api/v1/teams/$TEAM/registries/5     # refused while in use
```

`POST …/registries/test` tries a login without saving it. A registry can only be used for images of its own host.

## Image auto-update

An application deployed from a registry image (`ghcr.io/me/app:latest`) can be kept up to date with its tag. podkit checks on a schedule which image the tag names, and when it is a new one it redeploys through the normal deploy, so the health gate, the zero-downtime swap and the automatic rollback still apply. It is off until turned on. The web UI has it on the application's Webhooks page.

```sh
AU=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/applications/$APP/auto-update
curl -s -H "Authorization: Bearer $PK_TOKEN" $AU                       # settings and the last check
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' $AU \
  -d '{"enabled":true,"interval":"daily","window":{"start":"02:00","end":"05:00","utc_offset_minutes":60}}'
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $AU/check          # check now
```

- `PUT` replaces the settings: a field left out takes its default. `interval` is `hourly`, `6h` or `daily` (the default). `window` is optional: scheduled checks, and the deploys they start, happen only between `start` and `end` (`HH:MM`, in a fixed offset from UTC; `22:00` to `04:00` wraps over midnight). `null` or leaving it out means any time.
- Reading needs `read application` (token scope `read`), changing the settings `update application` (`write`), and `check` needs `create deployment` (token scope `deploy`), because it deploys what it finds. Check now does not wait for the maintenance window; autodeploy freeze windows hold it like a scheduled check. It answers `400` while auto-update is off.
- The application's own server agent asks the registry (the place its pulls go, with the application's saved registry login) for the tag's digest with one manifest `HEAD`; nothing is pulled. The digest is compared with every digest the running image is known by.
- A deploy started by a scheduled check is in the audit log as `app.deploy` with `"trigger": "auto-update"`; one started by Check now is the user's own, and `app.auto_update.check` is logged with its result. Changing the settings logs `app.auto_update`.
- An auto-update that fails, is cancelled, crashes, never gets healthy or is rolled back puts its digest in `bad_digest`: it is not deployed again until the tag names another image, and the team gets one `deploy_failed` notification. A digest auto-update already deployed is not deployed again either, so a manual rollback holds until the tag moves.
- `last_result` is `up_to_date`, `deployed`, `skipped_bad`, `busy` (a deploy was in progress), `frozen`, `outside_window`, `not_running` (nothing runs, so nothing is updated) or `error` (`last_detail` says why). After `busy`, `frozen` and `outside_window` the next check comes after 15 minutes; after `error` within the hour.
- A container under auto-update carries the label `podkit.autoupdate=registry`. podkit does not set `io.containers.autoupdate`: podman's own `podman auto-update` would pick the container up and fail on it, since it is not a systemd unit, and podkit's check is what redeploys it.
- A tag pinned by digest (`app@sha256:…`) and a git application cannot be auto-updated (`400`).

## Containers on a server

Everything on a server's host, under `/teams/{team}/servers/{server}/host`; see [containers.md](containers.md).

## Notifications

Channels say where a message goes, rules say which events go to which channels, metric alerts raise events of their own. Settings → Notifications in the web UI manages the same things. Webhook URLs, bot tokens, signing secrets and the SMTP password are write-only: no response ever contains them (a channel lists only its host as `hint`).

```sh
N=$PODKIT/api/v1/teams/$TEAM/notifications
curl -s -H "Authorization: Bearer ***" $N/events                       # every event kind a rule can list
curl -s -X POST -H "Authorization: Bearer ***" -H 'Content-Type: application/json' $N/channels \
  -d '{"name":"Chat","kind":"discord","url":"https://discord.com/api/webhooks/…"}'
#   kinds: discord, slack (url) · telegram (token, chat_id) · ntfy (server, topic, token?) ·
#          email (to) · webhook (url, signing_secret)
curl -s -X POST -H "Authorization: Bearer ***" $N/channels/5/test      # send a test message now
curl -s -X PATCH -H "Authorization: Bearer ***" -H 'Content-Type: application/json' \
  -d '{"enabled":false}' $N/channels/5                                  # blank secret fields keep the stored ones
curl -s -X PUT -H "Authorization: Bearer ***" -H 'Content-Type: application/json' $N/smtp \
  -d '{"host":"smtp.example.com","port":587,"security":"starttls","username":"u","password":"…","from_addr":"podkit <podkit@example.com>"}'
curl -s -X POST -H "Authorization: Bearer ***" -H 'Content-Type: application/json' $N/rules \
  -d '{"name":"Failures","kinds":["deploy_failed","backup_failed"],"channel_ids":[5],"min_severity":"warning","project_id":null}'
curl -s -X POST -H "Authorization: Bearer ***" -H 'Content-Type: application/json' $N/alerts \
  -d '{"name":"Disk","scope":"server","server_id":3,"metric":"disk","threshold":90,"duration_minutes":10}'
curl -s -X PUT -H "Authorization: Bearer ***" -H 'Content-Type: application/json' $N/settings \
  -d '{"dedup_minutes":10,"quiet_enabled":true,"quiet_start_min":1320,"quiet_end_min":420,"utc_offset_min":0}'
curl -s -H "Authorization: Bearer ***" $N/deliveries                    # recent sends and the dead letters
curl -s -X POST -H "Authorization: Bearer ***" $N/deliveries/9/retry    # put a dead letter back in the queue
curl -s -H "Authorization: Bearer ***" $N/feed                          # the bell: history and unread count
curl -s -X POST -H "Authorization: Bearer ***" $N/feed/read-all
```

A failed send is retried after 30 s, 1, 2, 4 and 8 minutes, then waits as a dead letter. Each channel gets at most 20 messages a minute. The same event inside `dedup_minutes` is sent once, and followed by one "happened N times" message. During quiet hours only critical events are sent at once; the rest leave as one digest when they end. An up/down pair (server unreachable/recovered) that changes state four times in half an hour is reported once as "Flapping" and muted until it settles.

A generic webhook receives a JSON body (`event`, `severity`, `title`, `body`, `link`, `count`, `at`, `team_id`, `project_id`, `environment_id`) with `X-Podkit-Event` and `X-Podkit-Signature: sha256=<hex>`, the HMAC-SHA256 of the raw body keyed with the channel's signing secret. Links in messages need `PUBLIC_URL`; without it they are left out.

Metric alerts: `scope` is `server` (metric `cpu`, `mem`, `disk` or `gpu`, a percent) or `resource` (`resource_kind` application, database, model or stack, with `cpu` as percent of the host or `mem_mb`). An alert fires once the newest sample has been over the threshold for the whole duration, and sends a recovery when it is back under. They are judged after every metrics sample.

## Scheduled backups

A database's scheduled backup is skipped while an earlier backup of it is still queued or running, so a dump slower than its schedule cannot pile up a queue. A backup that has been queued or running for 6 hours with no job of its own (podkit stopped between the row and its job) no longer blocks the schedule, and the hourly prune marks it failed. podkit keeps the newest 10 failed backups of each database (and of its own backups) and deletes the older failed ones hourly; succeeded backups follow `backup_keep`.

## Restore drills

A drill proves a database's backups come back. It takes the newest succeeded backup, restores it on the database's own server into a throwaway container of the same engine and version, and counts the tables (collections for MongoDB) of the copy. The copy has no network at all, no published port and no named volume, runs with memory and CPU limits (the database's own, at least 256 MiB and at most 4 GiB and 2 CPUs; 1 GiB and 1 CPU without limits), is named `podkit-drill-<id>` and is removed when the drill ends, whatever happens. The real database, its volume and its networks are never touched.

A drill passes when the copy has tables and at least as many as the database had when the backup was taken (counted read-only before each dump and kept as the backup's `source_tables`; backups made before this, or by an older agent, have none). A database that was empty at backup time may come back empty. A failed drill raises the `restore_drill_failed` notification, which rules can list like any other event. Redis databases have no backups, so they have no drills.

```sh
D=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/databases/$DB/drills
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $D             # run a drill now → 202 and the queued drill
curl -s -H "Authorization: Bearer $PK_TOKEN" "$D?limit=20"          # history, newest first; ?before=<drill id> pages
curl -s -H "Authorization: Bearer $PK_TOKEN" $D/schedule            # {"schedule": null, "next_run_at": null}
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"schedule":"0 4 * * 0"}' $D/schedule                          # weekly, Sunday 04:00 UTC; null or "" turns it off
```

A drill: `id`, `database_id`, `backup_id` (null once retention removed the backup), `backup_taken_at`, `status` (`queued`, `running`, `passed`, `failed`), `tables_found`, `source_tables`, `error` (why it failed), `triggered_by` (null when scheduled), `created_at`, `started_at`, `finished_at`, `duration_ms`, `pitr_target` (set when the database has point-in-time recovery on: the drill then replays a base backup and WAL to that time instead of restoring a dump; see `docs/pitr.md`).

Scheduled drills are off by default; the schedule is a five-field cron in UTC like the backup schedule. Reading drills needs `read backup`, starting one `create backup`, and changing the schedule `update database`. Starting a drill answers `400` when there is no succeeded backup yet and `409` while another drill of the same database is queued or running; a scheduled drill that finds no backup is recorded as failed and notified. Starting a drill is audited as `backup.drill`, a schedule change as `database.drill_schedule`.

## Deployments and variables

```sh
APP=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/applications/$APP_ID
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $APP/deployments                # queue a deploy (scope deploy)
curl -s -H "Authorization: Bearer $PK_TOKEN" $APP/deployments/42                      # poll it
curl -sN -H "Authorization: Bearer $PK_TOKEN" $APP/deployments/42/build-logs          # SSE: event log {seq,ts,stream,line}, then end
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $APP/deployments/41/rollback     # redeploy 41's image
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"text":"# from .env\nDATABASE_URL=postgres://…\nexport FLAG=\"on\"\n"}' $APP/env-vars/bulk
# → {"saved": 2, "errors": []}
```

A deployment has `status` (`queued`, `building`, `deploying`, `running`, `failed`, `stopped`, `crashed`, `cancelled`) and, when the application has a health gate, `health` (`waiting`, `healthy`, `unhealthy`: the old container kept serving, `rolled_back`: it went live, failed and the previous image was put back) with `health_detail`. Both the list and `GET …/deployments/{id}` carry them.

`POST …/env-vars/bulk` sets every good line of a `.env` text in one transaction, the same rules as the paste box on an application's Variables page: blank lines and `#` comments are skipped, `export ` is allowed, a value in matching quotes is taken as is, an unquoted one loses a trailing ` # comment`. At most 500 lines. Variables not in the text are left alone. Lines that do not parse are skipped and listed in `errors` by `line` and `message`, never by content. It needs `create env_var` (scope `write`) and is audit-logged as `env_var.bulk_set` with the names only. Values are write-only: no endpoint returns one.

## Secret providers

```sh
TEAMS=$PODKIT/api/v1/teams/$TEAM
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"vault","kind":"vault","url":"https://vault.lan:8200","credential":"hvs.…",
       "assignments":[{"project_id":123}]}' $TEAMS/secret-providers
# → {"id": 456, "ok": true}
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"reference":"payments/stripe:key"}' $TEAMS/secret-providers/456/test
# → {"id": 456, "ok": true}
APP=$TEAMS/projects/$PROJECT/applications/$APP_ID
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" $APP/secrets/check
# → {"references":["vault.payments/stripe:key"],"changed":[],"failed":[],"checked_at":"…","redeploy":false}
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"redeploy":true}' $APP/secrets
```

`kind` is `vault`, `openbao` or `infisical`. Vault takes `mount`, `prefix`, `namespace` and, for
AppRole, `role_id` (the credential is then the secret id); Infisical takes `client_id`,
`project_id`, `environment` and `path`. An assignment may name an `environment_id`. `PUT
…/secret-providers/{id}` takes the same body; a `credential` left out keeps the stored one unless
the address or the way to sign in changes. `ok` is the result of the connection test, with
`error` saying why when it failed; the provider is saved either way. `POST …/{id}/test` without
a `reference` tests the connection; with one it says whether the secret is there, never its value.
`GET …/secret-providers/names/{name}?dir=` lists the names under a folder. Reading needs `read
secret_provider` (members get names, not addresses), changing and testing `create`, `update` or
`delete secret_provider`. See [secrets](secrets.md#secrets-from-vault-openbao-and-infisical).

## Sleep when idle

An application on a podgate server can stop after a quiet spell and start on the next request; see [sleep.md](sleep.md).

```sh
APP=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT/applications/$APP_ID
curl -s -H "Authorization: Bearer $PK_TOKEN" $APP/sleep
# → {"sleep_after_s":null,"wake_timeout_s":30,"sleeping":false,"refusals":[]}
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"sleep_after_s":300}' $APP/sleep                      # sleep after 5 minutes without a request
# → {"sleep_after_s":300,"wake_timeout_s":30,"sleeping":false,"refusals":[]}
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"sleep_after_s":null}' $APP/sleep                     # keep it awake again
```

`sleep_after_s` is 60 to 86400 seconds, `null` for off. `wake_timeout_s` is how long a request waits for the container to start, 1 to 3600 seconds, 30 by default. A field left out of the request keeps its value. `sleeping` is what the agent last reported. `refusals` lists why it cannot be turned on yet. A save is `422` with the reason when the server runs Traefik (`Sleeping when idle needs podgate on this server.`), the application runs more than one replica (`Sleeping when idle needs one replica.`) or has automatic failover (`Sleeping when idle and automatic failover cannot be combined.`), and the same rules refuse turning replicas or failover on later. The settings apply from the next deploy. Reading needs `read application`, changing `update application`; a change is audited as `app.sleep`. Switching a server back to Traefik is refused while an application on it sleeps when idle.

## Canary rollouts and the deploy diff

An application on a podgate server can roll a release out as a canary and be pulled back automatically; see [canary.md](canary.md).

```sh
curl -s -H "Authorization: Bearer $PK_TOKEN" $APP/canary
# → {"canary":null,"defaults":{"step_percent":20,"interval_secs":30,"max_error_permille":20},"timeout_secs":null,"refusals":[]}
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"canary":{"step_percent":10,"max_error_permille":50}}' $APP/canary   # turn it on; fields left out start from the defaults
# → {"canary":{"step_percent":10,"interval_secs":30,"max_error_permille":50},"timeout_secs":600,...}
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"canary":null}' $APP/canary                                       # off again
curl -s -H "Authorization: Bearer $PK_TOKEN" $APP/deploy-diff
# → {"previous":{"deployment":41,"commit_sha":null,"image_tag":"traefik/whoami:v1.10"},
#    "source":"traefik/whoami:v1.10","source_was":null,
#    "env":{"added":["NEW_TOKEN"],"removed":["OLD_FLAG"],"changed":["DATABASE_URL"]},
#    "settings":[{"name":"replicas","from":"1","to":"3 (surge 1, unavailable 0)"}],"canary":null}
```

`step_percent` is 1 to 100, `interval_secs` 1 to 86400, `max_error_permille` 1 to 1000. A field left out of an object keeps the stored value (or the default for a canary that was off), `{}` changes nothing, a field that is not one of the three is `422`, and `null` turns the canary off. A save is `422` with the reason when the server runs Traefik (`Canary rollouts need podgate on this server.`), the application sleeps when idle or has automatic failover, or has a volume it cannot share between two containers; the same rules refuse turning those on later, and switching the server back to Traefik. `refusals` lists the reasons while it is off. The settings apply from the next deploy. Reading needs `read application`, changing `update application`.

`deploy-diff` compares what a deploy now would run with the last deployment that succeeded: `previous` is that deployment (absent before the first), `source_was` what the source was when it differs, `env` the variable **names** added, removed and changed (never a value; absent for a caller without `read env_var`), `settings` only the settings that differ with their old and new reading, and `canary` the policy the deploy would roll out with. Reading needs `read application`.

## Quadlet

The Podman Quadlet units that would run a resource under systemd, without podkit; see [quadlet.md](quadlet.md). The view never contains a secret: the environment goes into an env file the unit names, and only its variable names are listed.

```sh
P=$PODKIT/api/v1/teams/$TEAM/projects/$PROJECT
curl -s -H "Authorization: Bearer $PK_TOKEN" $P/applications/12/quadlet | jq .   # also databases/{id}, models/{id}, stacks/{id}
# → {"kind":"application","id":12,"name":"web","server":"node-01","directory":"~/.config/containers/systemd",
#    "units":[{"name":"podkit-app-12.container","path":"~/.config/containers/systemd/podkit-app-12.container","content":"…"}, …],
#    "env_files":[{"name":"podkit-app-12.env","keys":["DATABASE_URL"]}],"mounted_files":[],"services":["podkit-app-12.service"]}

# Eject: every unit of the project (or one environment), one folder per server with a README.
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -o units.tar.gz "$P/quadlet/export?environment_id=3"
# With the env files and mounted files, secret values included:
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -o units.tar.gz "$P/quadlet/export?secrets=true"
# Every project of the team:
curl -s -X POST -H "Authorization: Bearer $PK_TOKEN" -o units.tar.gz $PODKIT/api/v1/teams/$TEAM/quadlet/export
```

The view needs `read` on the resource and `read env_var`. A resource whose spec cannot be built (a stack whose compose file no longer parses, a missing shared variable) answers `409` with the reason a deploy would fail with. The export needs `read` on projects, applications, databases, models, stacks and env vars; `secrets=true` also needs a session or a token with `read:sensitive` (else `403`, missing scope) and `update` on env vars, databases, models and stacks. Every export is written to the audit log as `quadlet.export`, with whether secrets went out. A resource that cannot be exported is listed in the README under "Not exported" instead of failing the archive.
