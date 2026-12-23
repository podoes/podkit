# Canary rollouts

An application on a podgate server can roll a new release out as a **canary**: the new containers start beside the running ones, podgate sends them a small share of the sessions, and the share grows step by step while their responses stay healthy. When the new release answers too many requests with a server error, it is pulled back, the deploy fails, and the running release has never stopped serving. Traefik cannot split traffic between two releases, so a server that runs it refuses the setting.

It is **off by default** and an explicit choice per application (the application's Canary page, or `PUT /api/v1/teams/{team}/projects/{project}/applications/{app}/canary`, see [api.md](api.md#canary-rollouts-and-the-deploy-diff)).

## What you set

- **Step**, 1 to 100 percent of new sessions. The canary starts with this share and gains it again every interval until it reaches 100.
- **Interval**, at least 1 second. How long podgate watches the canary before the next step.
- **Error limit**, 1 to 1000 per thousand. The canary is pulled back when this share of its responses are `5xx`, judged over the last interval. podgate judges nothing until the canary has had 20 requests, so a quiet canary neither advances nor regresses.

New canaries start at 20 percent, every 30 seconds, limit 20 per thousand. The settings reach podgate as the label `podgate.canary` on the canary containers of the next deploy; saving restarts nothing. A deploy that is already running keeps the policy it was started with (it is read once, when the deploy is taken off the queue), so a policy set or cleared meanwhile takes effect from the next deploy of the application.

## What happens in a deploy

1. The new containers start under their own revision (`d-<deployment id>c`) next to every running container, with the label `podgate.canary` naming that revision and the three settings. Both releases are `serving`, so podgate splits new sessions between them. A session that already met a release stays on it (skew protection).
2. The deploy log says `Canary` and stays running. The agent reads podgate's overview every second for the canary's share and its verdict.
3. **Promotion.** podgate keeps ramping and sends no event when the share reaches 100: it just stops judging. The agent sees `share_percent` 100 in `GET /v1/overview` and promotes. It starts the final containers of the deployment (the revision `d-<deployment id>`, without the canary label: podgate refuses a canary that has no other serving revision to share with, so the label has to go before the old revision does), waits for them to be healthy, then removes the canary containers and the old ones, as a normal rolling deploy would. The deployment is `running`.
4. **Regression.** podgate emits `canary_regressed` (`app`, `revision`, `error_permille`) once and drops the canary to a share of 0. The agent keeps the event in its log (`GET /v1/podgate/events`) and reads it the moment it arrives. The canary containers are removed, the deployment fails with `Canary rolled back: <error_permille>‰ errors, limit <max>‰`, and the running release is untouched.
5. **Time.** A canary that has not reached 100 percent after `ceil(100 / step) * interval + 300` seconds is treated like a regression: `Canary did not finish in time`. The deploy job that waits for it is allowed that long on top of the instance's deploy deadline (`DEPLOY_DEADLINE_MINUTES`, 60 minutes by default, see `docs/builds.md`), so a rollout is never cut by the deadline that stops a stalled build. The ramp (`ceil(100 / step) * interval`) may not exceed 24 hours: a policy above that is refused when saved, and a policy saved before the limit fails its deploy with the message `This canary would take N seconds ... Raise the step or shorten the interval.` (change the policy, then deploy again). At most one canary deploy runs per server at a time; a second one waits in the queue, so a rollout never takes both job places of a server. The same goes for a canary podgate never shows in its overview within 30 seconds (it refused the revision; the log says why).

While a rollout runs, a new deploy of the same application waits for it: deploys of one application never run at the same time.

Capacity: with N replicas, a rollout runs 2N containers while the canary ramps (the old N and the canary N), and 3N for the few seconds the final N take to become healthy, before the canary and the old ones go. Memory and CPU limits apply to each.

Promotion has one visible moment: while the final containers start, there are three revisions and podgate shares new sessions evenly between them. The old release takes a third of them for the few seconds the health check takes.

Known limit (#517, podoes/podgate#63): when the old containers stop at the end of a promotion, podgate still lists the stopped container for about a second, and a request it sends there waits for the connection until the client gives up. A busy application can see a few failed requests at that moment, as it can at the end of any rolling deploy on podgate.

A canary needs requests to judge. An application that gets no traffic during the ramp never reaches 100 percent, so its canary always ends in `Canary did not finish in time`; send it traffic, or turn the canary off for it. With `step_percent` 100 the canary starts with every session and is promoted at once, without being judged.

The first deploy of an application, or a deploy where nothing of the application runs, has nothing to roll out beside and goes out directly (the log says so).

## What it asks of an application

Turning it on is refused, with every reason, when:

- the server runs **Traefik**: `Canary rollouts need podgate on this server.` Switching a server back to Traefik is refused while an application on it has a canary;
- the application has a **volume** of its own and one replica, which cannot be mounted by two containers at once: `Canary rollouts need the old and the new container side by side, ...`. Replicas that share their volumes roll side by side and can use it;
- it **sleeps when idle**: `Canary rollouts and sleeping when idle cannot be combined.`;
- it has **automatic failover**: `Canary rollouts and automatic failover cannot be combined.`;
- its server's **agent is too old** (it would ignore the policy and promote at once): `The agent on this server is too old for canary rollouts; update podkit-agent`. A canary deploy to such a server fails with the same message before anything starts;
- it is served by **another server's proxy** (an edge, [remote-routing.md](remote-routing.md)).

The same rules refuse turning sleeping or failover on later for an application that has a canary, and adding a volume (or dropping to one replica) while it has volumes that cannot be shared. Replicas work: every replica of the canary revision starts together, and the ramp is about the revision.

## If the control plane or the agent restarts

The agent holds the deploy, the control plane only watches its stream.

- **The control plane restarts** (or the stream breaks): the agent notices the closed stream, removes the canary containers and the old release keeps serving. When the control plane starts again it marks the job failed (`interrupted: podkit restarted`); deploy again.
- **The agent restarts**: containers called `podkit-<service>-canary-*` that it finds at start are removed, because the deploy that judged them is gone, and podgate would keep ramping a revision nobody watches. The old release keeps serving.
- **podgate restarts** during a rollout: its ramp starts over from the first step with the same policy, and the deploy goes on.

Events are handled idempotently and are harmless when they concern nothing running: the control plane only logs `canary_regressed` and `revision_drained` for a deployment that is over, repeated, or unknown.

## The deploy diff

The Deploy button opens a confirmation that shows what the deploy would change compared with the last deployment that **succeeded**:

- the image, or the repository and branch, as the application is configured, and what it was. Not the digest or the build tag the agent reports, so a deploy that changed nothing shows no change;
- the environment variables that were **added**, **changed** or **removed**, by name. A value is never shown: podkit keeps, per deployment, a keyed tag of each value (HMAC of the value under the instance's secret key), enough to tell that one changed and nothing else. The names are shown only to someone who may read the application's variables;
- the settings that differ: replicas, memory and CPU limits, domains, health check, canary, sleeping when idle.

`GET /api/v1/teams/{team}/projects/{project}/applications/{id}/deploy-diff` returns the same. Reading needs `read application`. Deployments made before the diff existed carry no tag, so until the next deploy succeeds the diff has nothing to compare with and lists every variable as added.

## How it relates to the health gate

The health gate (the application's Advanced page) judges the new containers before the swap and watches the release after it. A canary adds a judgment of real traffic before the swap. Both apply: a canary container must pass the gate before it receives any traffic, and a promoted release is watched like any other.
