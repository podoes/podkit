//! A game panel in one file: installs the agent on a server, runs one game server there, and takes
//! it down again. No podkit, no database.
//!
//! ```text
//! cargo run -p podkit-fleet --example game-panel \
//!   --features ssh,install,containers,volumes,logs,stats,terminal -- \
//!   <host> <user> <private key file> <folder with podkit-agent-x86_64> <backup file>
//! ```
//!
//! The "game" is a few lines of Python that answer on a UDP port and keep a world in a file. A real
//! panel takes the image, the port and the limits from its own database.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use podkit_fleet::install::{self, Host};
use podkit_fleet::proto::{
	ContainerOptions, ContainerState, DeploySpec, EXEC_STDOUT, Event, Ingress, Protocol, Proxy,
	PublishedPort, Source, Strategy, TerminalControl, TerminalNotice, VolumeDumpRequest,
	VolumeMount, VolumeSource,
};
use podkit_fleet::tungstenite::Message;
use podkit_fleet::tunnel::{self, SshTarget, SshTunnel, TunnelError};
use podkit_fleet::{AgentClient, EventStream, LaunchUnguarded};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

/// `app-<number>`: the agent counts the CPU and memory only of services it can tell apart by name.
const SERVICE: &str = "app-1";
const VOLUME: &str = "game-1-world";
const PORT: u16 = 27015;
const MEMORY: i64 = 128 * 1024 * 1024;
const PATIENCE: Duration = Duration::from_secs(60);

const GAME: &str = "
import signal, socket, sys
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
with open('/data/world', 'a') as world:
    world.write('a castle\\n')
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(('', 27015))
print('ready for players')
while True:
    message, player = s.recvfrom(1500)
    print('a player says', message.decode())
    s.sendto(b'welcome', player)
";

#[tokio::main]
async fn main() -> Result<()> {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let [host, user, key, agents, backup] = args.as_slice() else {
		bail!("usage: game-panel <host> <user> <private key file> <agent folder> <backup file>");
	};
	let target = SshTarget {
		host: host.clone(),
		port: 22,
		user: user.clone(),
		private_key: std::fs::read_to_string(key).context("read the key")?.into(),
		// A real panel scans once, when the server is added, and stores the answer.
		host_key: tunnel::keyscan(host, 22).await?,
	};
	let agent = install_agent(&target, Path::new(agents)).await?;
	let played = play(&agent, &target, Path::new(backup)).await;
	// Also after a failure: nothing but the agent stays on the server.
	agent.remove_service(SERVICE).await?;
	agent.remove_volume(VOLUME).await?;
	println!("removed the game server");
	played
}

async fn install_agent(target: &SshTarget, agents: &Path) -> Result<AgentClient> {
	let host = Host::probe(target).await?;
	println!("installing the agent on {} ({})", target.host, host.arch());
	let binary = agents.join(format!("podkit-agent-{}", host.arch()));
	install::upload_agent(target, &binary).await?;
	let podman = if target.user == "root" {
		"/run/podman/podman.sock".to_owned()
	} else {
		let uid = on_server(target, "id -u").await?;
		let uid = String::from_utf8(uid)?;
		format!("/run/user/{}/podman/podman.sock", uid.trim())
	};
	install::install_unit(target, &host, &podman).await?;
	let socket = host.agent_socket();
	install::await_agent(|| connect(target, &socket)).await?;
	Ok(connect(target, &socket).await?)
}

async fn connect(target: &SshTarget, socket: &str) -> Result<AgentClient, TunnelError> {
	Ok(Arc::new(SshTunnel::open(target, socket).await?).client())
}

async fn play(agent: &AgentClient, target: &SshTarget, backup: &Path) -> Result<()> {
	let Event::Deployed { container_id, .. } = finish(agent.deploy(&game()).await?).await? else {
		bail!("the deploy ended without a container");
	};
	println!("the game server runs as {container_id}");

	let mut log = agent.container_logs(&container_id, 100, true).await?;
	greet(&target.host).await?;
	timeout(PATIENCE, async {
		while let Some(event) = log.next().await {
			if let Event::Log { line, .. } = event? {
				println!("game: {line}");
				if line.contains("a player says hello") {
					return Ok(());
				}
			}
		}
		bail!("the log ended")
	})
	.await
	.context("the log never showed the player")??;

	let stats = agent.stats().await?;
	let used = stats
		.containers
		.iter()
		.find(|c| c.name.starts_with("podkit-app-1-"))
		.context("no stats for the game server")?
		.mem_used;
	println!("it uses {used} of {MEMORY} bytes");

	let world = run(agent, &container_id, &["cat", "/data/world"]).await?;
	ensure!(world == "a castle\n", "the world is {world:?}");
	println!("a command in the container reads the world");

	back_up(agent, target, backup).await?;

	agent.stop_container(&container_id).await?;
	let left = agent.list_containers(Some("podkit-app-1-")).await?;
	ensure!(
		left.len() == 1 && left[0].state == ContainerState::Exited,
		"not stopped: {left:?}"
	);
	println!("stopped");
	Ok(())
}

fn game() -> DeploySpec {
	DeploySpec {
		service: SERVICE.to_owned(),
		// A new number for each deploy; it ends the container's name.
		instance_id: 1,
		source: Source::Image {
			reference: "docker.io/library/python:3.13-alpine".to_owned(),
			pull: true,
			auth: None,
		},
		env: Vec::new(),
		command: Some(["python", "-u", "-c", GAME].map(str::to_owned).to_vec()),
		volumes: vec![VolumeMount {
			name: VOLUME.to_owned(),
			path: "/data".to_owned(),
			read_only: false,
			source: VolumeSource::default(),
		}],
		published_ports: vec![PublishedPort {
			host: PORT,
			container: PORT,
			protocol: Protocol::Udp,
			host_ip: None,
		}],
		memory_bytes: Some(MEMORY),
		cpu_cores: Some(1.0),
		// The old container has to let go of the volume and the port first.
		strategy: Strategy::Recreate,
		// Without a domain the agent starts no proxy, and these ports stay free.
		routing: None,
		container_port: None,
		ingress: Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: None,
			proxy: Proxy::default(),
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		},
		network_aliases: Vec::new(),
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: None,
		networks: Vec::new(),
		options: ContainerOptions::default(),
		attach: Vec::new(),
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		predeploy: None,
		ready: None,
	}
}

/// Follows a job of the agent to its last event.
async fn finish(mut events: EventStream) -> Result<Event> {
	while let Some(event) = events.next().await {
		match event? {
			Event::Log { line, .. } => println!("agent: {line}"),
			Event::Phase { .. } | Event::Progress { .. } | Event::Unknown => {}
			Event::Failed { message } => bail!(message),
			last => return Ok(last),
		}
	}
	bail!("lost the connection to the agent")
}

/// Says hello as a player would. UDP may lose a message, so it is said again.
async fn greet(host: &str) -> Result<()> {
	let socket = UdpSocket::bind("0.0.0.0:0").await?;
	socket.connect((host, PORT)).await?;
	let mut answer = [0; 64];
	for _ in 0..30 {
		// An error here is "nobody listens yet", reported for the message before.
		let _ = socket.send(b"hello").await;
		if let Ok(Ok(n)) = timeout(Duration::from_secs(1), socket.recv(&mut answer)).await {
			ensure!(&answer[..n] == b"welcome", "an unexpected answer");
			println!("a player joined over UDP");
			return Ok(());
		}
		sleep(Duration::from_secs(1)).await;
	}
	bail!("the game does not answer on UDP port {PORT}")
}

/// Runs a command in the container and returns what it prints.
async fn run(agent: &AgentClient, container: &str, argv: &[&str]) -> Result<String> {
	let mut terminal = agent.exec("game-host", container, 80, 24).await?;
	let command = TerminalControl::Exec {
		argv: argv.iter().map(|&a| a.to_owned()).collect(),
		tty: false,
	};
	let command = serde_json::to_string(&command)?;
	terminal.socket.send(Message::text(command)).await?;
	let mut output = Vec::new();
	while let Some(frame) = terminal.socket.next().await {
		match frame? {
			Message::Binary(bytes) => {
				if let Some((&EXEC_STDOUT, text)) = bytes.split_first() {
					output.extend_from_slice(text);
				}
			}
			Message::Text(notice) => match serde_json::from_str(&notice)? {
				TerminalNotice::Exit { code: Some(0) } => return Ok(String::from_utf8(output)?),
				TerminalNotice::Exit { code } => bail!("{argv:?} ended with {code:?}"),
				TerminalNotice::Error { message } => bail!(message),
			},
			_ => {}
		}
	}
	bail!("lost the terminal")
}

/// Archives the world on the server and brings the file here. With an S3 bucket,
/// `upload_volume_dump` sends it there straight from the server, and `restore_volume` gets it back.
async fn back_up(agent: &AgentClient, target: &SshTarget, backup: &Path) -> Result<()> {
	let request = VolumeDumpRequest {
		backup_id: 1,
		volume: VOLUME.to_owned(),
	};
	let Event::VolumeDumped { path, size, .. } = finish(agent.dump_volume(&request).await?).await?
	else {
		bail!("the backup ended without a file");
	};
	// shortcut: the whole file passes through memory, use a bucket for worlds that are big.
	let archive = on_server(target, &format!("cat '{path}' && rm '{path}'")).await?;
	ensure!(archive.len() as u64 == size, "the backup is cut short");
	std::fs::write(backup, archive)?;
	println!("backed the world up to {}", backup.display());
	Ok(())
}

async fn on_server(target: &SshTarget, command: &str) -> Result<Vec<u8>> {
	let output = tunnel::ssh_exec(target, command, None).await?;
	let why = String::from_utf8_lossy(&output.stderr);
	ensure!(output.status.success(), "{command}: {why}");
	Ok(output.stdout)
}
