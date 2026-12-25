# Networks

Every environment gets a private Podman network on each server it has resources on
(`podkit-env-<environment id>`), so production and staging cannot reach each
other. Apps, databases and models join their environment's network the first
time they are deployed; Traefik joins the networks that hold a routed
container, and the LLM gateway joins the networks of the apps that use a model
and of the models. Podman's shared `podkit` network is left to those two system
containers. A compose stack keeps its own network and joins others only when you
attach it.

Traefik stays on a network after its last routed container is gone and leaves it
only when the network is removed. When a container leaves a network, rootless
Podman resets every connection open through that container's published ports,
so letting Traefik go whenever an environment emptied cut off every client in
flight, the answer to the request that deleted the last application included.

Deleting an environment or a project removes its Podman network, and a network
no environment owns is removed too (see below).

To connect resources on purpose, open a server's **Networks** tab and create a
network (or import one that already exists on the server). Then open an
application, database, model or stack, go to its **Networks** tab and attach
the network under the names it should answer to there. Attaching is saved at
once and applies on the next deploy. A network with resources on it cannot be
deleted, and `No outbound` creates it without access to the outside.

## Cleanup of deleted environments

A Podman network `podkit-env-<id>` belongs to an environment. When podkit recorded the
network and no environment has that id any more, the network is an orphan and podkit removes
it. A network this database never had is left alone, so two podkit installations can share
an agent. Networks of environments deleted before this release are not recorded: remove them
with `podman network rm`.

- Deleting an environment, a project or a team starts the removal on each server that
  held one of its networks. It runs in the background, so the delete answers first.
  A host has one agent however many servers point at it (every team has its own local
  server), so the removal runs once per agent.
- Once an hour podkit does the same on every server, and once when it starts. Each
  sweep tries three times, 20 seconds apart, when no agent answers. This clears
  networks left by a delete made while the agent was down.
- Removing a network takes Traefik (or podgate) off it, and that resets the
  connections open through a rootless proxy. So the removal waits until the proxy has
  no open connection, checking every 15 seconds, and goes ahead after 5 minutes
  whatever the answer. All orphans of a server go together, so clients see one reset
  and not one per network.
- A network that still has a container of yours on it stays, stopped ones included,
  and the server's log says which. The proxy stays on such a network too, so nothing is
  reset for a removal that cannot happen. Networks you made (`podkit-net-*`) and stack
  networks (`podkit-stack-*`) have their own deletion and are never swept.

A project can only be deleted while it holds no applications, databases, models or
stacks: the request is refused with a 409 that names them.

Upgrade remote agents together with the control plane. An agent from before this
cleanup does not count stopped containers: it takes the proxy off a network that a
stopped container keeps in place, and the removal is refused anyway.

An environment has a network only after something was deployed in it, so the number
of networks on a server follows the resource quotas. There is no separate limit on
environments. Podman itself allows about 250 networks per server.

## Moving a server that already runs resources

A resource moves to its environment's network on its next deploy. To move
everything running without a restart, use **Migrate** on the server's Networks
tab (or `POST /api/v1/teams/{team}/servers/{server}/networks/migrate`). For each
running app, database and model it connects the container to its environment's
network (and any network attached to it) and only then disconnects it from
`podkit`, so its address never disappears. Traefik does not notice a container
changing networks, so the agent starts a throwaway container after every
connect and disconnect to make it re-read the addresses (no restart).

Which address Traefik uses depends on the container's `traefik.docker.network`
label. A container deployed by podkit has one that names its environment network
(or `podkit`, if it was deployed before environments had networks). With one, the
move has no gap when the label names the environment network. A container without
the label gets a random one of its networks on every reload, so Traefik joins all
of them, and the agent nudges Traefik until it routes the container to an address
that is not on `podkit`, waits a second for any reload still on its way, and only
then disconnects it (at most 10 s). In the live test (`networks_live`), requests
sent 20 ms apart to such a container all get a 200 while it moves.

A container labelled `podkit` cannot be switched ahead: Traefik keeps using the
`podkit` address while it exists, so a request that arrives in the fraction of a
second between the disconnect and Traefik's next read can fail (it times out after
at most 0.5 s). An agent from before this change disconnects at once for every
container, so upgrade remote agents too.

The first run also replaces a Traefik started by an earlier version (its
config hash differs): that one is recreated, so ingress is briefly down while
the new one starts. Stacks are left alone and move on their next deploy.
Running it again is harmless.

## Measured

`scripts/live-proxy-networks.sh` runs four live tests on a private Podman store: the library calls and
the real agent (`DELETE /v1/services/…`, `DELETE /v1/networks/…`), each on Traefik 3.8.0 and podgate 0.3.0.
Two apps run on two environment networks, five keep-alive connections are open to each, and the last app of
one network is deleted. The rows count connections that got no answer (of 5):

- **Other app.** The connections to the app that stays, cut by deleting the last app of the other network.
  This is what the 0.1.5 fix is about. It is 0 of 5 in every row below.
- **Release.** The connections to the app that stays, cut by removing the emptied network. This is the one
  reset left, because the proxy leaves the network first.
- **Control.** The same connections while the proxy is taken off the network of the app they reach with a plain
  `podman network disconnect`. It shows whether the mechanism exists on that Podman. Where it is 0 of 5, a green row
  only means there is no regression.

Every row also removes the emptied network (`DELETE` answers `204`), and the proxy keeps routing the other app and
stays on its network. Releasing a network that still holds an app changes nothing, and Podman refuses to remove it.

| Podman | Mode | Agent | Proxy | Other app | Release | Control |
| --- | --- | --- | --- | --- | --- | --- |
| 5.4.2 (Debian 13) | rootless | 0.1.5 release | Traefik, podgate | 0 of 5 | 5 of 5 closed | 5 of 5 closed |
| 5.8.11 (static) | rootless | 0.1.5 release | Traefik, podgate | 0 of 5 | 5 of 5 closed | 5 of 5 closed |
| 6.2.1 (static) | rootless | 0.1.5 release | Traefik, podgate | 0 of 5 | 5 of 5 closed | 5 of 5 closed |
| 6.2.1 (NixOS) | rootless | built from the tree | Traefik, podgate | 0 of 5 | 5 of 5 closed | 5 of 5 closed |
| 4.9.3 (static) | rootless | 0.1.5 release | Traefik, podgate | 0 of 5 | 5 of 5 closed | 5 of 5 closed |
| 5.4.2 (Debian 13) | rootful | 0.1.5 release | Traefik | 0 of 5 | 0 of 5 | 0 of 5, no reset: no regression only |
| 5.4.2 (Debian 13) | rootful | 0.1.5 release | podgate | 0 of 5 | 0 of 5 | 5 of 5 silent: no answer for 5 s, not a reset: no regression only |

Rootless, the forwarder closes every connection through the proxy when it leaves a network, on both proxies and every
Podman measured: the fix is needed there, and putting the old disconnect loop back in `join_networks` turns every
rootless row red (5 of 5 cut). Rootful, `network disconnect` resets nothing. Putting the loop back left the rootful
rows green, so they show that the change breaks nothing, not that it fixes anything.

What else the runs showed:

- Podman 4.9.3, 5.4.2, 5.8.11 and 6.2.1 answer `500` (`has associated containers`), not `409`, to the removal of a
  network that still has a container on it. The agent passes the error on.
- With podgate, a connection to the app that was just deleted can get no answer for a few seconds, until podgate has
  read the change (5 of 5 silent for 5 s in the library runs, answered in the runs through the agent). Traefik answers
  `404` at once. Connections to the other apps are not affected.
- Traefik does not notice a proxy joining a network: the agent starts a throwaway container afterwards, as described under Moving a server above.
  podgate routed a new app within about half a second of the join (206 to 509 ms in the library runs, the first request the test sent).

Not run: rootful Podman other than 5.4.2, Podman 4.9.3 from the Ubuntu 24.04 package (the static build was used),
and a Podman 5.4.x static build.
