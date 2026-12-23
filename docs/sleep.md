# Sleep when idle

An application on a podgate server can **sleep**: after a quiet spell podkit stops its container, and the next request starts it again. The visitor of that request waits while it starts, then gets the normal answer. It suits small hosts with applications that are used now and then: a staging site, an internal tool, a demo.

It is **off by default** and an explicit choice per application (the application's Failover & sleep page, or `PUT /api/v1/teams/{team}/projects/{project}/applications/{app}/sleep`, see [api.md](api.md#sleep-when-idle)).

## What you set

- **Sleep after**, 60 to 86400 seconds without a request. Empty keeps the application awake.
- **A request waits for it to start**, 1 to 3600 seconds, 30 by default. When the container is not serving by then, the visitor gets a `503`.

The settings reach podgate as the labels `podgate.scale_to_zero.idle_secs` and `podgate.scale_to_zero.wake_timeout_secs` on the next deploy. Saving does not restart anything.

## What it asks of an application

Turning it on is refused, with every reason, when:

- the server runs **Traefik**. Only podgate counts idle time and holds a request while a container starts. `Sleeping when idle needs podgate on this server.` Switching a server back to Traefik is refused while an application on it sleeps when idle;
- the application runs **more than one replica**. `Sleeping when idle needs one replica.`;
- it has **automatic failover**. `Sleeping when idle and automatic failover cannot be combined.`;
- it is served by **another server's proxy** (an edge, [remote-routing.md](remote-routing.md)).

The same rules refuse turning replicas or failover on later for an application that sleeps.

## How it works

```mermaid
sequenceDiagram
    participant V as Visitor
    participant P as podgate
    participant A as podkit agent
    participant C as Control plane
    P->>A: app_idle (no request for idle_secs)
    A->>A: stop the container, remember it in sleeping.json
    A-->>C: app_idle (next 30 s sweep: "Sleeping")
    V->>P: request
    P->>P: hold it (up to wake_timeout_secs)
    P->>A: wake_requested
    A->>A: start the container
    P->>V: answer, once the container serves
    A-->>C: wake_requested ("Running")
```

The agent follows podgate's event feed (`GET /v1/events` on `<data_dir>/podgate/run/admin.sock`) and keeps its place in `<data_dir>/podgate/events.cursor`. When podgate restarted or the place fell out of its ring (`410`), the agent starts from the newest event and replays nothing. A stopped container that still has the label stays in podgate's snapshot, which is how a request for a sleeping application is held instead of answered with a `503`.

- **One start per wake.** podgate sends `wake_requested` once per wake cycle, however many requests wait. Starting a container that already runs does nothing.
- **Only what the agent put to sleep wakes.** The agent stops a container only when it carries `podgate.scale_to_zero.idle_secs`, and removes it from the supervisor's list first, so it is not started again. A wake starts only the containers listed in `sleeping.json`. An application you **stop** (Stop in the header) keeps its label but is taken off that list, so a request does not start it: it answers `503` until you deploy or restart it.
- **`sleeping.json`** (`<data_dir>/podgate/sleeping.json`) lists the containers the agent stopped for being idle. A start, a stop by hand and removing the service take a container off it. The control plane never counts a listed container as a crash.
- **The control plane** reads what the agent did (`GET /v1/podgate/events`, a log of 1024 entries) on its 30 second sweep and shows **Sleeping** in the application's header. A restart of the agent starts a new log; the control plane then reads the state back from the containers.

## Good to know

- **An uptime monitor keeps it awake.** Every probe is a request. An application with a monitor never reaches its idle time, and so does anything else that calls it: a health check of another tool, a crawler, a webhook. Pause the monitor, or point it at something else, when you want it to sleep.
- **The first request is slow.** It waits for the container to start, which is the start time of the application plus the time of its health check, if it has one. Size the wake timeout for it.
- **The order of a stop.** The agent records a container in `sleeping.json` before it stops it, and takes it off again if the stop fails. An agent that dies between the two leaves a container that is recorded and running, which shows as awake and is never woken; the other order left a stopped container no wake could start. A stop by hand (Stop in the header) forgets the name, so one that lands between the record and the stop is not recorded as sleep afterwards.
- **An event the control plane or agent cannot read is skipped.** podgate's feed and the agent's log are read entry by entry: an entry of a kind this build knows with fields it does not (another version) is logged with the server and position and skipped, and the entries behind it are handled. A wake or stop that Podman refuses for good (not one that failed because Podman was unreachable) is skipped the same way by the agent. Both move the position past it, so one bad entry no longer holds back a server's feed.
- **Failover and a lapsed lease.** An application cannot sleep and have automatic failover (the settings refuse both ways), and a lapsed failover lease only holds and restarts the containers of failover applications. So a failover restart never starts a sleeping container, and `sleeping.json` has no part in it.
- **A request just after it fell asleep can fail.** podgate drops the stopped container from its snapshot a few seconds after the stop: Podman still reports the container's address when the provider first looks. A request in that window goes to the stopped container and fails (`504`, up to 30 seconds). Every later request is held and wakes it.
- **A deploy wakes it.** A deploy starts the new container, and the application is awake until the next quiet spell. Restarting or stopping it by hand clears the "Sleeping" mark.
- **While the agent restarts.** podgate keeps holding a request while the agent is down and records the wake in its event feed. The agent reads the feed from its saved place (`events.cursor`) when it comes back, so it starts the container then and the held request is answered, provided it comes back before the wake timeout. A request whose wake timeout ends first gets a `503`; the application then wakes when the agent is back, and the next request is answered normally.
- **Databases do not sleep.** Only applications do. An application that depends on a database starts as before and finds it running.

## Where it is proven

The scenario `sleep.agent.restart` (VM lab) puts an application to sleep, stops the agent, sends a request and starts the agent: the request is answered `200` and one container runs. With a wake timeout shorter than the time the agent is away, the request gets `503` and the application wakes when the agent is back. `sleep.wake.redeploy` covers waking and a redeploy of a sleeper.

The agent's feed, cursor, log and labels, the control plane's flag, and the refusals have tests. `agent/tests/podgate.rs` has a live test (`podgate_sleeps_an_idle_app_and_wakes_it_with_one_start`, run with `--ignored`) against the real podgate image: an application with `idle_secs=5` is stopped after idle, and a request to it is held, starts the container once and is answered `200`.
