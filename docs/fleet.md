# podkit-fleet: podkit's agent in a program of your own

`podkit-fleet` is the Rust crate podkit uses to talk to the agent on a server. Another program, such
as a panel for game servers, can use it without podkit: it installs the agent over SSH, and then
runs containers, follows their logs and backs up their volumes. The crate has no database and no
accounts. It keeps nothing: what you want to know later, you store.

The crate is not on crates.io, and its interface can change with every podkit release. Pin a commit:

```toml
[dependencies]
podkit-fleet = { git = "https://github.com/podoes/podkit", rev = "<commit>", features = ["ssh", "install", "containers", "volumes", "logs"] }
```

## Features

Nothing is on by default. Turn on what you use.

| Feature | What it gives |
|---|---|
| `ssh` | Reach the agent of another server through a tunnel. Runs the system's `ssh` and `ssh-keyscan` |
| `install` | Install or update the agent over SSH. Turns on `ssh` |
| `containers` | Start, stop, list and remove containers, read their health |
| `networks` | Create and remove networks, connect containers to them |
| `volumes` | Remove, archive, upload and restore volumes |
| `logs` | Follow the log of a container, search the logs the agent keeps |
| `stats` | CPU and memory of the server and its containers, restarts and crashes |
| `terminal` | A shell or a command in a container |
| `full` | All of these, and what only podkit needs |

The types of requests and answers are in `podkit_fleet::proto`. The frames of a terminal are in
`podkit_fleet::tungstenite`.

## The example

[`crates/fleet/examples/game-panel.rs`](../crates/fleet/examples/game-panel.rs) installs the agent on
a server and runs one game server there, with a UDP port, a volume and a memory limit. It follows the
log, runs a command, backs the volume up, and removes the game server. The agent stays installed.

The server needs Podman and Git, and a user who can sign in with an SSH key. Use a user that podkit
does not use, because the example replaces the agent of that user.

```sh
cargo run -p podkit-fleet --example game-panel \
  --features ssh,install,containers,volumes,logs,stats,terminal -- \
  <host> <user> <private key file> <folder with podkit-agent-x86_64> <backup file>
```

The agent for each architecture is in podkit's image. Take the image of the same version as the crate:

```sh
c=$(podman create ghcr.io/podoes/podkit:<version>)
podman cp $c:/usr/lib/podkit/agents/. agents/
podman rm $c
```

The VM lab runs the example for every pull request (`fleet.game_panel`).

## What your program has to do

- **Check limits.** The trait that starts containers is called `LaunchUnguarded` because it checks
  nothing: no quota, no owner, no permission. Wrap it, and give the rest of your program only the
  wrapper.
- **Store the SSH host key.** Call `tunnel::keyscan` once, when a server is added, and use that answer
  from then on. A scan before each connection trusts whoever answers.
- **Keep the client.** Each `SshTunnel::open` starts an `ssh` process. Open one for each server and
  clone its client. The tunnel closes when the last clone is dropped. When `is_alive` is false, open a
  new one.
- **Install the agent of the same release.** `await_agent` refuses another version. Update the crate
  and the agents together.
- **Set limits.** `DeploySpec::new` fills in everything but the name, the image and the strategy, and
  sets no limit. Without `memory_bytes`, one game server can use all the memory of the machine.
- **Name services `app-<number>`.** `stats` leaves out containers whose service has a name the agent
  does not know. The container is then `podkit-app-<number>-<instance>`. Use a new instance number for
  each deploy.
- **Choose ports.** The agent publishes the port you ask for, and the deploy fails when it is taken.
- **Use `Strategy::Recreate` with a volume or a fixed port.** `Rolling` starts the new container while
  the old one still holds them.
- **Remember that a job goes on only while you listen.** Dropping the stream of a deploy or of a backup
  stops the agent's work.
- **Give each program its own agent.** podkit and your program must not share one. Use a separate
  server, or a separate user on it.
