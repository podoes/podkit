# Policies

A policy is a rule about what may be deployed. Roles say what a person may do; policies say
what anyone may make. A policy applies to every way of creating or changing a resource: the
dashboard, the API, `podkit.toml`, templates, importers, bundles, MCP servers, clones and
pull request previews.

## Rules

| Rule | What it stops |
|---|---|
| `no_public_database_ports` | A database or connection pooler published on a server port, a public bucket, and a stack service that publishes a database. |
| `allowed_registries` | An image from a registry that is not on the list: applications, stack services, templates, custom model engines, sandboxes, scheduled tasks with an image of their own and static-site builder images. |
| `allowed_git_hosts` | A git application or git provider on a host that is not on the list. |
| `no_privileged_container_options` | Added capabilities (`cap_add`) and mounted folders of a server (volume sources). |
| `require_access_rules_on_public_apps` | A public application with no basic auth and no IP allow list, and any domain of a stack. |

A stack service publishes a database when it publishes port 5432, 6432, 3306, 33060, 27017,
6379 or 8123 of its container, or any port from an image named `postgres`, `postgresql`,
`postgis`, `pgvector`, `timescaledb`, `mysql`, `mariadb`, `percona`, `mongo`, `mongodb`,
`redis`, `valkey`, `clickhouse` or `clickhouse-server`. A port bound to `127.0.0.1` is not
public. A stack made from a template also counts every published port of the services that are
databases in the template, even after their image is renamed. A database under another name on
another port cannot be seen.

An allow list that covers every IPv4 or every IPv6 address, such as `0.0.0.0/0` or
`0.0.0.0/1` with `128.0.0.0/1`, is no protection.

A stack has no access rules. Use an application for anything that needs a domain while
`require_access_rules_on_public_apps` is on, or ask for an exception.

## Who sets them

- The instance administrator sets rules for every team.
- A member who may update the team sets rules for that team. A team can only tighten: it cannot
  turn an instance rule off, or allow a host the instance does not.

An API token needs the `root` scope to set a team rule. It cannot set instance rules.

Set them under **Settings, Policies**, or with `PUT /api/v1/teams/{team}/policies/rules/{rule}`
and `PUT /api/v1/instance/policies/{rule}`, with `{"enabled": true, "allowed": ["ghcr.io"]}`.

## How hosts are compared

The whole host is compared: `ghcr.io.example.com` and `sub.ghcr.io` are not `ghcr.io`.

- Registries: an image without a host is on `docker.io`. `index.docker.io` is `docker.io`.
  A port other than 443 must be on the list with the host.
- Git hosts: URLs and `git@host:path` addresses are read. An entry without a port allows only
  the usual port of the address: 443, 80, 22 or 9418. Write `git.example.com:2222` for another.
  An IP address matches only the same address.

## When a rule is checked

A rule is checked when a resource is saved and again when it is deployed. A resource that
already breaks a new rule keeps running. The **Settings, Policies** page lists it, and its next
deploy is refused with the rule's name and what to change.

A save is judged on what it turns on. Turning something off or making it stricter is never
refused. Changing the domain of a public bucket publishes it again, so it is judged. You can
pause a task, remove a public port, make an application internal or detach a
folder, even while something else on the resource breaks a rule.

A new deploy is judged on everything: a deploy you start, a push, an image auto-update, a
promotion, a preview and a `podkit up`. A stack deploy judges the services it changes. The old container keeps serving when one
is refused.

Putting back what already ran keeps exactly what the container last ran with, and judges the
rest. This covers a restart, a rollback (by hand or by the health gate), a move, a failover,
restarting or putting back a stack service, and the redeploy of a database, pooler, bucket or
model. A rollback or restart also keeps what the deployment it goes back to ran with, so you can
always return to something that ran. So a restart is refused when it would apply a saved change that breaks
a rule, such as a folder mounted or a port published since the last deploy.

- A failover or a rebuild pulls the image by the digest that ran. When no digest is known, the
  image is judged like any new one.
- A rollback to a deployment that never ran, such as a failed one, is judged on its own image.
- A resource that ran before podkit was upgraded to 0.3.0 keeps everything on its first re-run,
  which is then recorded. For an application, the image and whether it was internal only are
  taken from its last deployment.
- Waking a sleeping application deploys nothing and checks nothing.
- A scheduled run of an existing task is not checked. A change to the task is.

## Exceptions

The instance administrator can lift one rule for one resource, with a reason. The exception is
in the audit log and on the Policies page. A copy of the resource, such as a clone or a preview,
has no exception. It does have its source's access rules: the allow and deny lists, internal
only and the basic-auth users.

- A preview takes the rules again on every deploy, so a user you remove is removed there too.
- A clone is a copy made at one moment. Later changes to the source do not reach it.
- A preview of a fork's pull request gets none of the application's users: its code could read
  the password a reviewer types. If the application has users, the preview gets one user,
  `preview`, with a password of its own. Members who may update the application can show it on
  the application's Previews page. It is never put in the pull request comment.

`GET /api/v1/teams/{team}/policies` returns the rules, what breaks them and the exceptions.
`POST` and `DELETE /api/v1/teams/{team}/policies/exceptions` grant and remove one, with
`{"resource_kind": "application", "resource_id": 1, "rule": "allowed_registries", "reason": "..."}`.
The kinds are `application`, `database`, `stack`, `bucket`, `model`, `cron_task` and
`git_provider`. An API token cannot grant or remove an exception.

## Limits

- The first re-run of something that ran before the upgrade to 0.3.0 uses the settings saved
  before it, and is not judged.
- A `FROM` line in a Dockerfile, the images Nixpacks and Railpack choose, and git submodules are
  not checked.
- `upload` applications (`podkit up`) have no git host. Their builder image is checked.
- The images of databases, poolers, buckets, catalog model engines and podkit's own helpers are
  not checked.
- A requested GPU is not a privileged option.
- A sandbox's network mode is not covered by any rule.
