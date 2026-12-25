# Policies

A policy is a rule about what may be deployed. Roles say what a person may do; policies say
what anyone may make. A policy applies to every way of creating or changing a resource: the
dashboard, the API, `podkit.toml`, templates, importers, bundles, MCP servers, clones and
pull request previews.

## Rules

| Rule | What it stops |
|---|---|
| `no_public_database_ports` | A database or connection pooler published on a server port, and a public bucket. |
| `allowed_registries` | An image from a registry that is not on the list: applications, stack services, templates, custom model engines, sandboxes, scheduled tasks with an image of their own and static-site builder images. |
| `allowed_git_hosts` | A git application or git provider on a host that is not on the list. |
| `no_privileged_container_options` | Added capabilities (`cap_add`) and mounted folders of a server (volume sources). |
| `require_access_rules_on_public_apps` | A public application with no basic auth and no IP allow list. |

## Who sets them

- The instance administrator sets rules for every team.
- A member who may update the team sets rules for that team. A team can only tighten: it cannot
  turn an instance rule off, or allow a host the instance does not.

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

| What happens | Checked |
|---|---|
| A deploy you start, a push, an image auto-update, a promotion, a preview | Yes. The old container keeps serving. |
| A restart, a rollback, a redeploy of an image that already ran | No. |
| A failover or a move to another server | No. |
| Waking a sleeping application | No. |
| A database, pooler, bucket or model that has run before | No. |
| A stack deploy | Yes, the whole stack. |
| A scheduled run of an existing task | No. A change to the task is checked. |

## Exceptions

The instance administrator can lift one rule for one resource, with a reason. The exception is
in the audit log and on the Policies page. A copy of the resource, such as a clone or a preview,
has no exception.

`GET /api/v1/teams/{team}/policies` returns the rules, what breaks them and the exceptions.
`POST` and `DELETE /api/v1/teams/{team}/policies/exceptions` grant and remove one, with
`{"resource_kind": "application", "resource_id": 1, "rule": "allowed_registries", "reason": "..."}`.
The kinds are `application`, `database`, `stack`, `bucket`, `model`, `cron_task` and
`git_provider`. An API token cannot grant or remove an exception.

## Limits

- A `FROM` line in a Dockerfile, the images Nixpacks and Railpack choose, and git submodules are
  not checked.
- `upload` applications (`podkit up`) have no git host. Their builder image is checked.
- The images of databases, poolers, buckets, catalog model engines and podkit's own helpers are
  not checked.
- A requested GPU is not a privileged option.
- A stack service with a domain is not covered by `require_access_rules_on_public_apps`: a stack
  has no access rules.
- A sandbox's network mode is not covered by any rule.
- A clone or preview does not copy access rules. With
  `require_access_rules_on_public_apps` on, add them to the copy before you deploy it.
