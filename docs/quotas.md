# Quotas and defaults

A team may have a hard limit on each of: applications, databases, models, stacks, previews, CPU, memory, disk,
GPUs, model tokens (per month) and build minutes (per month). Only the instance administrator, the oldest
account, sets them: Settings, Usage & limits, or `PUT /api/v1/teams/{team}/usage/limits`. A team with no limit
on a kind has none on it. Passing 80% of a limit sends one notification; reaching it refuses creating and
deploying more until something is freed or the limit is raised. Every member sees the usage and where each
limit came from: *Default for new teams*, *Set by the administrator* or *Set by the plan*.

## Defaults for new teams

A team made by anyone but the instance administrator starts with the instance's default limits. The
administrator's own teams get none. This matters when `TEAM_CREATION=anyone` or sign-up is open
([registration](registration.md#who-creates-teams)): without defaults a new team has no limit on anything.

A fresh install has these defaults, in each kind's own unit:

| Kind | Default |
| --- | --- |
| Applications | 10 |
| Databases | 3 |
| Models | 0 |
| GPUs | 0 |
| Model tokens per month | 0 |
| CPU | 2 cores |
| Memory | 4 GB |
| Disk | 20 GB |
| Build minutes per month | 300 |
| Stacks, previews | no limit |

Models, GPUs and model tokens start at 0, so a new team runs no model until the administrator raises them. The
administrator edits the defaults under Settings, Usage & limits, "Defaults for new teams"; an empty field is
`unlimited`. Over the API:

```sh
curl -s -H "Authorization: Bearer $PK_TOKEN" "$HOST/api/v1/instance/quota-defaults"
curl -s -X PUT -H "Authorization: Bearer $PK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"limits": {"applications": 5, "models": null}, "container": {"cpu_millis": 500, "memory_mb": 512}}' \
  "$HOST/api/v1/instance/quota-defaults"
```

`limits` maps a kind (`applications`, `databases`, `models`, `stacks`, `previews`, `cpu_millis`, `memory_mb`,
`disk_mb`, `gpus`, `model_tokens`, `build_minutes`) to its new default, `null` for none; kinds left out stay.
The answer lists every kind. Both calls are for the administrator only (`403` for anyone else) and the change is
audited as `quota.defaults`.

Changing the defaults changes nothing for a team that exists: the limits are copied into the team when it is
made, and from then on they are the team's own. The upgrade that added them changed no existing team. A hosted
build ([cloud-extension](cloud-extension.md)) should set its defaults before it opens sign-up, or let its
billing provider set each team's limits when the team is made.

## A CPU and memory limit on every container

CPU and memory are counted as what a team *reserves*, not what it uses at the moment. A resource with no
limit would reserve nothing and let a team run past its quota, so when a team has a CPU limit, or a memory
limit, what it makes must carry one:

- An application or a database made without a CPU or memory limit gets the instance's **default container
  limit**: 0.5 cores and 512 MB on a fresh install, editable by the administrator next to the defaults above
  (`container` in the API). The limit counts against the quota like any other, so it can be refused with "limit
  reached".
- An update cannot take a limit away (`This team has a CPU limit, so set a CPU limit on the application.`,
  memory likewise). An older resource that never had one is given the default when it is next saved.
- A model has no sensible default for memory, so one made without a memory limit is refused
  (`This team has a memory limit, so set a memory limit on the model.`).
- A stack service or a scheduled task that names no limit runs with the default container limit.
- Only the kind the team has a limit on is required: a team limited on memory only is not made to set CPU.

This lives in the services every path uses, so the dashboard, the API, `podkit apply` and the importers, the
templates, environment clones and PITR restores are all covered. A team without a CPU or memory limit, the
administrator's own among them, is not touched.

### What is counted

A limit is checked when something that reserves CPU or memory is made, changed or deployed, and the team's
usage is the sum of:

- **Applications:** the limit of each, times its **replicas**. Saving more replicas, or a bigger surge, is
  refused when the copies would not fit.
- **Databases:** their limits. Changing a database's limits, or an application's, is refused when the
  increase does not fit, so a raised limit cannot take a team past its quota; lowering one is never refused.
- **Models:** their memory.
- **Stack services:** the limit of each service of a stack, as its compose file sets it (or the default
  container limit). A stack is still not counted as a stack unless the team has a `stacks` limit, but its
  containers are counted: creating, updating or deploying a stack whose services would not fit is refused, and
  a stack's services are measured again when its deploy job starts.

A deploy also needs room for the containers that run next to the old ones while it swaps them: the **surge** of
an application with replica settings (`(replicas + surge)` copies at the peak), and, with a canary, two more
copies of the whole set ([canary](canary.md#what-happens-in-a-deploy)). A deploy is refused when the peak would
pass the limit, even though the steady state fits. An application without replica settings swaps one container
for one and reserves no extra.

Environment clones count the CPU and memory of every copy they make.

### Builds

A team that has a CPU or memory limit has its builds capped: every build runs with at most the instance's
**build cap** (2 cores and 4 GB on a fresh install, editable by the administrator next to the container limits
above), and a team's own Builds settings can lower the cap but not raise it (the form refuses it, and a cap
stored before the instance's was lowered is lowered too). The cap is the same on a remote build server, which
gets the same options as the application's own server. A team with such a limit may also have **2 builds
queued or running at once**, over all its servers: another deploy that would build is refused with `Build limit
reached` until one finishes. A team with neither limit builds as it always did.

## Who changes a team's limits

Only the instance administrator, and no membership is needed: `PUT /api/v1/teams/{team}/usage/limits` works on
any team, and reading its usage does too, so a team that abuses its defaults can be lowered without joining it.
The audit entry says the administrator was not a member. The web pages of a team are for its members, so the
administrator uses the API for a team they are not in, or joins it. Owners of a team get `403`.
