# Roles

A role is a set of permissions. Every member of a team has one role in it, and what they may do is decided by that role alone, read from the database on each request: changing a role reaches its members on their next click or API call.

podkit ships five built-in roles, the same in every team and never editable, and each team may define its own.

| Role | For |
| --- | --- |
| **Owner** | Everything, including deleting the team. |
| **Admin** | Everything an Owner can do except ending the team. See below. |
| **Developer** | Builds and runs what the team deploys. Reads the rest, except [host containers](containers.md). |
| **Member** | Reads. The role an invite or an added member gets unless you pick another. |
| **Viewer** | The same permissions as Member, named for intent. A test keeps the two identical. |

## What each built-in role holds

Each cell lists the actions the role has on the resource, as `CRUD`: **C**reate, **R**ead (view), **U**pdate (change), **D**elete. A dash is an action it lacks. The table is generated from the database by a test (`UPDATE_ROLES_DOC=1 cargo test -p podkit-core -- the_roles_doc`), so it cannot drift from the migrations.

<!-- matrix:start -->
| Resource | Owner | Admin | Developer | Member | Viewer |
| --- | --- | --- | --- | --- | --- |
| Team settings | `CRUD` | `-RU-` | `-R--` | `-R--` | `-R--` |
| Projects | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Members and invites | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Roles | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Servers | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Applications | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Deployments | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Environment variables | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Domains | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Databases | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Volumes | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Backups | `CRUD` | `CRUD` | `CR--` | `-R--` | `-R--` |
| Model files | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Models | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Stacks | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| SSH keys | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Registries | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Git providers | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Image scans | `CRUD` | `CRUD` | `CRU-` | `-R--` | `-R--` |
| Notifications | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| Scheduled tasks | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Audit log | `-R--` | `-R--` | `----` | `----` | `----` |
| Uptime checks | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Terminal | `C---` | `C---` | `C---` | `----` | `----` |
| Log search | `-RU-` | `-RU-` | `-RU-` | `-R--` | `-R--` |
| Usage and limits | `-R--` | `-R--` | `-R--` | `-R--` | `-R--` |
| Members' API tokens | `-R-D` | `----` | `----` | `----` | `----` |
| Secret providers | `CRUD` | `CRUD` | `-R--` | `-R--` | `-R--` |
| External resources | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Sandboxes | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Database upgrades | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
| Host containers | `CRUD` | `CRUD` | `----` | `----` | `----` |
| Storage buckets | `CRUD` | `CRUD` | `CRUD` | `-R--` | `-R--` |
<!-- matrix:end -->

Choices behind the table:

- **Admin** is Owner without `delete team` and without `create team`. Only the instance administrator creates teams (see `TEAM_CREATION`), so `create team` is in no role a team can hand out. An Admin can still invite, add and change members, but never grants or changes a role that can do more than their own, so an Admin can't make an Owner or touch one.
- **Developer** reads what Member reads and works with what a team deploys: projects, applications, deployments, environment variables, domains, databases, database upgrades (a permission of their own, since an upgrade takes the database offline), external resources, storage buckets, volumes, models, stacks, scheduled tasks and uptime checks in full. It creates backups and backup destinations but can't delete them, runs image scans, ignores their findings and changes their settings, and saves log searches. It opens a terminal: that is one permission, `create terminal`, which reaches the team's own applications, databases and stacks and never the host. Servers, SSH keys, registries, git providers and notification channels are read only. It can't manage members, invites or roles, change team settings, read the audit log or change limits.
- **Viewer** and **Member** are the same set. A later migration that gives Member a permission must give it to Viewer too; the test fails otherwise.
- Nobody holds `update quota`: a team's limits are the instance administrator's to change, not a role's.

## Deleting a team

Only the **Owner** role holds `delete team`: Admin does not, and no role a team defines can be given it by someone who lacks it (see the escalation rule below). An Owner deletes the team in **Settings → Team → Danger zone**, or with `DELETE /api/v1/teams/{team}` and the team's slug as `?confirm=` (see [api.md](api.md#delete-a-team)). Either way they type the slug, exactly as shown, and nothing is deleted if it differs.

- **What goes.** The team's members' memberships, roles, invites, API tokens, settings, backup targets, DNS providers with their secrets, Cloudflare accounts, notification settings and audit log, and the cron tasks of the team's own projects (they are not counted as resources, so they do not stop the delete). The people keep their accounts and their other teams. The event, `team.delete`, is written to the audit log of the first remaining team where the Owner can view it; the deleted team's own log goes with it. An Owner with no such team gets no audit row, and the event goes to the server log.
- **What stops it.** The team must hold no application, database, model, stack or server of its own (the `local` server does not count). Delete those first: the answer says how many are left (`409`). It also stops while the team has model files or Cloudflare tunnels (their volumes and tunnels would stay on the host and at Cloudflare), while podkit's own backups use one of its servers or backup targets, while it holds the host's last `local` server and still has DNS providers, and while another team still has an application, database, model, stack, model file or cron task on a server the team lends. The answer says what to do first. This is the rule the instance administrator's delete has, and it is one function, so the two cannot differ. A delete that meets an invite being accepted, a token or project being made, or any other write under the team at the same moment waits for it, then runs or refuses; the one that comes later gets `404` (the invite link: the usual "invite not found" answer), never a server error.
- **Suspended teams.** A team the instance administrator suspended cannot be deleted by its Owner (`403`): ending it is the administrator's decision ([administration](administration.md#teams)).
- **Last Owner.** The check that keeps every team's last Owner (see below) does not get in the way: it guards a team that stays, and deleting the team removes it with its Owners.
- **After deleting.** The dashboard opens the person's next team, or the page that says they have none.

## Your own roles

Settings → Roles lists the built-in roles and the team's own, with how many members hold each, and makes new ones. A role has a name (1 to 30 characters, unique in the team in any letter case, and never a built-in role's name) and at least one permission, picked in a matrix of resources and actions. The same is in the API: see [api.md](api.md#roles).

Rules:

- **Nobody gives more than they hold.** A role can only contain permissions its author holds in the team. The form greys out the rest, and the API answers `403` naming them. Editing a role needs the same, and also that the role does not already do more than yours: you can read such a role but not change it. The rule for giving a role to a person (invite, add, change) is the same one that applied before: the role can't do more than yours, and you can't change the role of someone who can do more than you.
- **`create team` can't be given.** It is not in the list of permissions a role may hold.
- **Built-in roles are fixed.** Editing or deleting one answers `409`.
- **A role in use is not deleted.** While members hold it, or an open invite names it, or a single sign-on group maps to it, deleting answers `409` with the count. Give those members another role first (Members page, or `PATCH /api/v1/teams/{team}/members/{user_id}`).
- **Everything is audited.** `role.create`, `role.update` (with its name and permissions) and `role.delete` are in the audit log, next to `member.add`, `member.update` and `invite.create` for who got which role.
- **API tokens** act as their user, limited to their scopes, so a change to a role reaches them too. Changing roles over the API needs the `root` scope, like members and invites.
- **The only Owner stays Owner.** The last Owner of a team can't be given another role (by the Members page, the API or a single sign-on group); make someone else Owner first. The check and the change run under a lock on the team, so two Owners demoting each other at the same moment, or a demotion beside an Owner's removal (the administrator console deleting an account) can't both pass: one is refused with the same sentence. A database trigger refuses a commit that would leave a team that still exists with no Owner, as a backstop for any path that skips the check. Deleting the team itself is not affected.
- **Removing a member.** `delete membership` removes a member from the team (Members page, or `DELETE /api/v1/teams/{team}/members/{user_id}`, see [api.md](api.md#remove-a-member-and-a-members-tokens)). The member's role may not do more than the remover's, nobody removes themselves, and the team's only Owner stays: the check is the one a demotion uses, under the same lock. The member's API tokens in the team go with them, and the team's identity provider does not add them again. Secrets they saw are not rotated for you: see [api.md](api.md#remove-a-member-and-a-members-tokens).
- **Members' API tokens.** `read api_token` and `delete api_token` let an Owner see and revoke the tokens other members made in the team. Only Owner holds them, so Admin does not, and a role can only be given them by someone who holds them. As for removing, nobody sees or revokes the tokens of a member whose role can do more than their own.
- **Deleting a role** needs the same standing as editing it: you can't delete a role that can do more than yours.
- **Single sign-on** group mappings name roles by name and work with the team's own roles. A mapping gives its role to whoever the identity provider puts in the group, so it is authority delegated by whoever saves it: to create, change (any field, including switching it off or replacing its secret), or delete a team's provider you must be able to hand out every role it maps, both as it is stored and as it will be (`403 This provider maps a role that can do more than yours.`). An Admin therefore can't touch a provider an Owner mapped to Owner, and nobody can map a role stronger than their own. At sign-in a mapped role is applied only if it is a built-in role or one of the team's own.

`podkit iac` describes a project's resources and does not export or apply members or roles, so custom roles are not part of it.
