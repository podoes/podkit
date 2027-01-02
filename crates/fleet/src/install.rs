//! Installing `podkit-agent`, and the root helper of the server firewall, on a server over ssh.
//!
//! Every step is one call, so the caller reports progress between them. Dropping a future cancels
//! its step and kills its ssh child.

use std::fmt::Display;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use crate::client::AgentClient;
use crate::tunnel::{self, SshTarget, TunnelError};

/// The release of this crate; the agent it installs must be the same one.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const HEALTH_ATTEMPTS: u32 = 20;
const HEALTH_INTERVAL: Duration = Duration::from_millis(500);

const PROBE_CMD: &str = "uname -m; printf '%s\\n' \"$HOME\"; printf 'path=%s\\n' \"$PATH\"; command -v podman >/dev/null 2>&1 && echo podman=ok || echo podman=missing; command -v git >/dev/null 2>&1 && echo git=ok || echo git=missing";

const UPLOAD_CMD: &str = "mkdir -p \"$HOME/.podkit/bin\" && cat > \"$HOME/.podkit/bin/podkit-agent.new\" && chmod 755 \"$HOME/.podkit/bin/podkit-agent.new\" && mv -f \"$HOME/.podkit/bin/podkit-agent.new\" \"$HOME/.podkit/bin/podkit-agent\"";

// `systemctl --user` over a non-login ssh session has no XDG_RUNTIME_DIR unless
// pam_systemd set it, so fall back to the conventional path.
const INSTALL_USER_CMD: &str = "export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\" && mkdir -p \"$HOME/.config/systemd/user\" && cat > \"$HOME/.config/systemd/user/podkit-agent.service\" && systemctl --user daemon-reload && systemctl --user enable --now podman.socket && systemctl --user enable podkit-agent.service && systemctl --user restart podkit-agent.service && (loginctl enable-linger \"$(id -un)\" || true)";

const INSTALL_ROOT_CMD: &str = "cat > /etc/systemd/system/podkit-agent.service && systemctl daemon-reload && systemctl enable --now podman.socket && systemctl enable podkit-agent.service && systemctl restart podkit-agent.service";

/// Why a step of an install failed. Messages are safe to store in a server's `status_message`.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
	/// `ssh` could not be run.
	#[error(transparent)]
	Ssh(#[from] TunnelError),
	/// The command of a step exited unsuccessfully.
	#[error("{what} failed: {why}")]
	Step {
		/// The step.
		what: &'static str,
		/// What the command wrote to stderr, or its exit status.
		why: String,
	},
	/// The server, or a value meant for it, cannot be used.
	#[error("{0}")]
	Unsupported(String),
	/// The binary to upload cannot be opened.
	#[error("cannot read {}: {source}", path.display())]
	Binary {
		/// The local file.
		path: PathBuf,
		/// Why it cannot be read.
		source: std::io::Error,
	},
	/// A local file operation failed.
	#[error("io error: {0}")]
	Io(std::io::Error),
	/// The agent never answered its health check.
	#[error("agent did not become healthy: {0}")]
	Unhealthy(String),
	/// Another release of the agent answered.
	#[error("agent reports version {0}, expected {VERSION}")]
	Version(String),
}

fn stderr_summary(output: &Output) -> String {
	let stderr = String::from_utf8_lossy(&output.stderr);
	let stderr = stderr.trim();
	if stderr.is_empty() {
		return output.status.to_string();
	}
	stderr.chars().take(300).collect()
}

async fn exec(
	target: &SshTarget,
	what: &'static str,
	cmd: &str,
	stdin: Option<Stdio>,
) -> Result<Output, InstallError> {
	let output = tunnel::ssh_exec(target, cmd, stdin).await?;
	if !output.status.success() {
		return Err(InstallError::Step {
			what,
			why: stderr_summary(&output),
		});
	}
	Ok(output)
}

fn open_binary(binary: &Path) -> Result<Stdio, InstallError> {
	std::fs::File::open(binary)
		.map(Stdio::from)
		.map_err(|source| InstallError::Binary {
			path: binary.to_path_buf(),
			source,
		})
}

/// What an install needs to know about a server. Its fields go into file paths and a systemd unit,
/// and only [`Host::probe`] checks them.
pub struct Host {
	arch: String,
	home: String,
	path: String,
}

impl Host {
	/// Checks that the server has what the agent needs.
	///
	/// # Errors
	/// `ssh` or the probe fails, a tool is missing, or the server reports a value that cannot go
	/// into a path or a unit.
	pub async fn probe(target: &SshTarget) -> Result<Self, InstallError> {
		let output = exec(target, "probe", PROBE_CMD, None).await?;
		parse_probe(&String::from_utf8_lossy(&output.stdout)).map_err(InstallError::Unsupported)
	}

	/// The server's `uname -m`.
	#[must_use]
	pub fn arch(&self) -> &str {
		&self.arch
	}

	/// The login user's home directory.
	#[must_use]
	pub fn home(&self) -> &str {
		&self.home
	}

	/// Where the agent listens once installed.
	#[must_use]
	pub fn agent_socket(&self) -> String {
		format!("{}/.podkit/agent.sock", self.home)
	}
}

/// Puts `binary` in place as the login user's `podkit-agent`.
///
/// # Errors
/// `binary` cannot be opened, or the upload fails.
pub async fn upload_agent(target: &SshTarget, binary: &Path) -> Result<(), InstallError> {
	let file = open_binary(binary)?;
	exec(target, "agent upload", UPLOAD_CMD, Some(file)).await?;
	Ok(())
}

/// Writes the agent's systemd unit and (re)starts it: a system unit for `root`, else a user unit.
///
/// # Errors
/// `podman_socket` cannot go into a unit, or the install fails.
pub async fn install_unit(
	target: &SshTarget,
	host: &Host,
	podman_socket: &str,
) -> Result<(), InstallError> {
	check_podman_socket(podman_socket)?;
	let root = target.user == "root";
	let unit = stdin_from_bytes(unit_file(podman_socket, root, &host.path).as_bytes())
		.map_err(InstallError::Io)?;
	let install_cmd = if root {
		INSTALL_ROOT_CMD
	} else {
		INSTALL_USER_CMD
	};
	exec(target, "unit install", install_cmd, Some(unit)).await?;
	Ok(())
}

/// Polls the agent's health until it answers, requires it to be this release, and returns the
/// client that reached it.
///
/// # Errors
/// The agent does not answer in time, or is another release.
pub async fn await_agent<F, Fut, E>(mut connect: F) -> Result<AgentClient, InstallError>
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Result<AgentClient, E>>,
	E: Display,
{
	let mut last_error = String::new();
	for attempt in 0..HEALTH_ATTEMPTS {
		if attempt > 0 {
			tokio::time::sleep(HEALTH_INTERVAL).await;
		}
		let health = match connect().await {
			Ok(client) => match client.health().await {
				Ok(health) => Ok((client, health)),
				Err(e) => Err(e.to_string()),
			},
			Err(e) => Err(e.to_string()),
		};
		match health {
			Ok((client, health)) if health.version == VERSION => return Ok(client),
			Ok((_, health)) => return Err(InstallError::Version(health.version)),
			Err(e) => last_error = e,
		}
	}
	Err(InstallError::Unhealthy(last_error))
}

/// Parses the output of [`PROBE_CMD`]. `arch` and `home` end up in file paths
/// and a stored socket path, and `path` is written verbatim into the systemd
/// unit, so all three are restricted to a safe alphabet.
fn parse_probe(stdout: &str) -> Result<Host, String> {
	let mut lines = stdout.lines().map(str::trim);
	let arch = lines.next().unwrap_or_default();
	let home = lines.next().unwrap_or_default();
	let rest: Vec<&str> = lines.collect();

	if !rest.contains(&"podman=ok") {
		return Err("podman not found on server".to_string());
	}
	if !rest.contains(&"git=ok") {
		return Err("git not found on server".to_string());
	}
	if arch.is_empty() || !arch.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
		return Err(format!("unsupported architecture {arch:?}"));
	}
	if !abs_path(home) {
		return Err(format!("unsupported home directory {home:?}"));
	}
	let path = rest
		.iter()
		.find_map(|line| line.strip_prefix("path="))
		.unwrap_or_default();
	if path.is_empty() {
		return Err("remote PATH is empty".to_string());
	}
	if !path.bytes().all(is_path_byte) {
		return Err("remote PATH contains unsupported characters".to_string());
	}
	Ok(Host {
		arch: arch.to_string(),
		home: home.to_string(),
		path: path.to_string(),
	})
}

fn is_path_byte(c: u8) -> bool {
	c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b':' | b'+' | b'-')
}

/// The socket is written into the unit's `ExecStart`, where a space or a line break would add
/// arguments or directives.
fn check_podman_socket(socket: &str) -> Result<(), InstallError> {
	if socket.is_empty() || socket.chars().any(|c| c.is_whitespace() || c.is_control()) {
		return Err(InstallError::Unsupported(format!(
			"unsupported podman socket path {socket:?}"
		)));
	}
	Ok(())
}

/// Absolute path other than `/`, with no `..` component, using only
/// `[A-Za-z0-9._/-]`.
fn abs_path(s: &str) -> bool {
	s.starts_with('/')
		&& s != "/"
		&& s.split('/').all(|part| part != "..")
		&& s.bytes()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'-'))
}

/// The server's `PATH` with the system binary directories added when it lacks them: `nft` is in
/// `/usr/sbin` on Debian-family hosts, which a service `PATH` often leaves out.
fn with_system_dirs(path: &str) -> String {
	let mut dirs: Vec<&str> = path.split(':').collect();
	for dir in ["/usr/sbin", "/sbin"] {
		if !dirs.contains(&dir) {
			dirs.push(dir);
		}
	}
	dirs.join(":")
}

fn unit_file(podman_socket: &str, root: bool, path: &str) -> String {
	let path = with_system_dirs(path);
	let wanted_by = if root {
		"multi-user.target"
	} else {
		"default.target"
	};
	format!(
		"[Unit]\n\
		Description=podkit agent\n\
		Wants=podman.socket\n\
		After=podman.socket\n\
		\n\
		[Service]\n\
		Environment=PATH={path}\n\
		ExecStart=%h/.podkit/bin/podkit-agent --data-dir %h/.podkit --podman-socket {podman_socket}\n\
		Restart=always\n\
		RestartSec=2\n\
		\n\
		[Install]\n\
		WantedBy={wanted_by}\n"
	)
}

fn stdin_from_bytes(bytes: &[u8]) -> std::io::Result<Stdio> {
	let mut file = tempfile::tempfile()?;
	file.write_all(bytes)?;
	file.rewind()?;
	Ok(Stdio::from(file))
}

/// What installing the firewall helper needs to know about a server.
pub struct FirewallHelper {
	uid: u32,
	nft: String,
}

impl FirewallHelper {
	/// Asks for the agent's user id and where `nft` is.
	///
	/// # Errors
	/// `ssh` or the probe fails, or `nft` is missing or at an unusable path.
	pub async fn probe(target: &SshTarget) -> Result<Self, InstallError> {
		let output = exec(target, "helper probe", HELPER_PROBE_CMD, None).await?;
		let (uid, nft) = parse_helper_probe(&String::from_utf8_lossy(&output.stdout))
			.map_err(InstallError::Unsupported)?;
		Ok(Self { uid, nft })
	}

	/// Uploads `binary` and runs it as a root service; needs a `root` login or passwordless sudo.
	///
	/// # Errors
	/// `binary` cannot be opened, or the upload or the unit install fails.
	pub async fn install(&self, target: &SshTarget, binary: &Path) -> Result<(), InstallError> {
		let root = target.user == "root";
		let file = open_binary(binary)?;
		exec(
			target,
			"helper upload (needs passwordless sudo)",
			&helper_upload_cmd(root),
			Some(file),
		)
		.await?;
		let unit = stdin_from_bytes(helper_unit(self.uid, &self.nft).as_bytes())
			.map_err(InstallError::Io)?;
		exec(
			target,
			"helper unit install",
			&helper_install_cmd(root),
			Some(unit),
		)
		.await?;
		Ok(())
	}
}

/// Where the helper's binary lives: root-owned, so no one who owns the agent can swap it.
const HELPER_DIR: &str = "/usr/local/lib/podkit";

/// The agent's uid and where `nft` is.
const HELPER_PROBE_CMD: &str =
	"id -u; PATH=\"$PATH:/usr/sbin:/sbin\" command -v nft || echo missing";

/// Runs `body` as root: directly for `root`, else through `sudo -n` (never asks for a password).
fn as_root(root: bool, body: &str) -> String {
	if root {
		format!("sh -c '{body}'")
	} else {
		format!("sudo -n sh -c '{body}'")
	}
}

fn helper_upload_cmd(root: bool) -> String {
	as_root(
		root,
		&format!(
			"umask 022 && mkdir -p {HELPER_DIR} && cat > {HELPER_DIR}/podkit-firewall.new && chmod 755 {HELPER_DIR}/podkit-firewall.new && chown root:root {HELPER_DIR}/podkit-firewall.new && mv -f {HELPER_DIR}/podkit-firewall.new {HELPER_DIR}/podkit-firewall"
		),
	)
}

fn helper_install_cmd(root: bool) -> String {
	as_root(
		root,
		"cat > /etc/systemd/system/podkit-firewall.service && systemctl daemon-reload && systemctl enable podkit-firewall.service && systemctl restart podkit-firewall.service",
	)
}

/// The agent's uid and the absolute path of `nft`, from [`HELPER_PROBE_CMD`].
fn parse_helper_probe(stdout: &str) -> Result<(u32, String), String> {
	let mut lines = stdout.lines().map(str::trim);
	let uid: u32 = lines
		.next()
		.and_then(|l| l.parse().ok())
		.ok_or("cannot read the agent's user id")?;
	let nft = lines.next().unwrap_or_default();
	if nft.is_empty() || nft == "missing" {
		return Err("nft (nftables) is not installed on the server".to_owned());
	}
	if !abs_path(nft) || !nft.bytes().all(is_path_byte) {
		return Err(format!("unsupported nft path {nft:?}"));
	}
	Ok((uid, nft.to_owned()))
}

/// The helper's unit: runs as root, owns one table, and gives its socket to `uid` only.
fn helper_unit(uid: u32, nft: &str) -> String {
	format!(
		"[Unit]\n\
		Description=podkit firewall helper (owns the nftables table inet podkit)\n\
		After=network-pre.target\n\
		\n\
		[Service]\n\
		ExecStart={HELPER_DIR}/podkit-firewall --uid {uid} --nft {nft}\n\
		Restart=always\n\
		RestartSec=2\n\
		RuntimeDirectory=podkit-firewall\n\
		RuntimeDirectoryMode=0755\n\
		StateDirectory=podkit-firewall\n\
		NoNewPrivileges=yes\n\
		ProtectHome=yes\n\
		ProtectSystem=strict\n\
		PrivateTmp=yes\n\
		\n\
		[Install]\n\
		WantedBy=multi-user.target\n"
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn probe_parses_a_complete_host() {
		let p = parse_probe(
			"x86_64\n/home/deploy\npath=/run/wrappers/bin:/home/deploy/.nix-profile/bin\npodman=ok\ngit=ok\n",
		)
		.unwrap();
		assert_eq!(p.arch, "x86_64");
		assert_eq!(p.home, "/home/deploy");
		assert_eq!(p.path, "/run/wrappers/bin:/home/deploy/.nix-profile/bin");
	}

	#[test]
	fn probe_reports_missing_tools_before_anything_else() {
		assert_eq!(
			parse_probe("aarch64\n/root\npath=/usr/bin\npodman=missing\ngit=ok\n")
				.err()
				.as_deref(),
			Some("podman not found on server")
		);
		assert_eq!(
			parse_probe("aarch64\n/root\npath=/usr/bin\npodman=ok\ngit=missing\n")
				.err()
				.as_deref(),
			Some("git not found on server")
		);
	}

	#[test]
	fn probe_rejects_unsafe_arch_and_home() {
		assert!(parse_probe("x86 64\n/root\npath=/usr/bin\npodman=ok\ngit=ok\n").is_err());
		assert!(parse_probe("x86_64\n/home/my user\npath=/usr/bin\npodman=ok\ngit=ok\n").is_err());
		assert!(parse_probe("x86_64\n\npath=/usr/bin\npodman=ok\ngit=ok\n").is_err());
	}

	#[test]
	fn probe_rejects_empty_or_unsafe_path() {
		assert!(parse_probe("x86_64\n/root\npath=\npodman=ok\ngit=ok\n").is_err());
		assert!(parse_probe("x86_64\n/root\npodman=ok\ngit=ok\n").is_err());
		assert_eq!(
			parse_probe("x86_64\n/root\npath=/usr/bin:/my dir\npodman=ok\ngit=ok\n")
				.err()
				.as_deref(),
			Some("remote PATH contains unsupported characters")
		);
		assert!(parse_probe("x86_64\n/root\npath=/usr/bin$X\npodman=ok\ngit=ok\n").is_err());
	}

	#[test]
	fn unit_targets_match_the_install_scope() {
		let user = unit_file("/run/user/1000/podman/podman.sock", false, "/usr/bin:/bin");
		assert!(user.contains("WantedBy=default.target\n"));
		assert!(user.contains(
			"ExecStart=%h/.podkit/bin/podkit-agent --data-dir %h/.podkit --podman-socket /run/user/1000/podman/podman.sock\n"
		));
		let root = unit_file("/run/podman/podman.sock", true, "/usr/bin:/bin");
		assert!(root.contains("WantedBy=multi-user.target\n"));
		assert!(!root.contains("default.target"));
	}

	#[test]
	fn unit_sets_the_remote_path_before_exec_start() {
		let unit = unit_file(
			"/run/podman/podman.sock",
			false,
			"/usr/bin:/home/u/.nix-profile/bin",
		);
		let env = unit
			.find("Environment=PATH=/usr/bin:/home/u/.nix-profile/bin:/usr/sbin:/sbin\n")
			.unwrap();
		assert!(unit.find("[Service]\n").unwrap() < env);
		assert!(env < unit.find("ExecStart=").unwrap());
	}

	#[test]
	fn the_unit_path_gains_the_system_binary_directories_once() {
		assert_eq!(
			with_system_dirs("/usr/bin:/bin"),
			"/usr/bin:/bin:/usr/sbin:/sbin"
		);
		assert_eq!(
			with_system_dirs("/sbin:/usr/bin:/usr/sbin"),
			"/sbin:/usr/bin:/usr/sbin"
		);
	}

	#[test]
	fn the_helper_probe_needs_a_uid_and_an_absolute_nft() {
		assert_eq!(
			parse_helper_probe("1000\n/usr/sbin/nft\n").unwrap(),
			(1000, "/usr/sbin/nft".to_owned())
		);
		assert!(parse_helper_probe("1000\nmissing\n").is_err());
		assert!(parse_helper_probe("abc\n/usr/sbin/nft\n").is_err());
		assert!(parse_helper_probe("1000\nnft\n").is_err());
		assert!(parse_helper_probe("1000\n/usr/sbin/n ft\n").is_err());
	}

	#[test]
	fn the_helper_unit_runs_one_binary_for_one_user() {
		let unit = helper_unit(1001, "/usr/sbin/nft");
		assert!(unit.contains(
			"ExecStart=/usr/local/lib/podkit/podkit-firewall --uid 1001 --nft /usr/sbin/nft\n"
		));
		assert!(unit.contains("WantedBy=multi-user.target\n"));
		assert!(unit.contains("ProtectSystem=strict\n"));
	}

	#[test]
	fn the_helper_goes_in_through_sudo_unless_the_login_is_root() {
		assert!(helper_upload_cmd(false).starts_with("sudo -n sh -c '"));
		assert!(helper_install_cmd(false).starts_with("sudo -n sh -c '"));
		assert!(helper_upload_cmd(true).starts_with("sh -c '"));
		// The binary is made root's before it is moved to its name.
		let up = helper_upload_cmd(false);
		assert!(up.find("chown root:root").unwrap() < up.find("mv -f").unwrap());
		// Single quotes inside would end the sh -c argument.
		assert!(!up["sudo -n sh -c '".len()..up.len() - 1].contains('\''));
	}

	#[test]
	fn default_socket_renders_systemd_specifier() {
		let unit = unit_file("%t/podman/podman.sock", false, "/usr/bin");
		assert!(unit.contains("--podman-socket %t/podman/podman.sock\n"));
	}

	#[test]
	fn a_podman_socket_that_would_break_the_unit_is_refused() {
		assert!(check_podman_socket("%t/podman/podman.sock").is_ok());
		for bad in ["", "/a b", "/a\nExecStartPre=/bin/x", "/a\u{7}"] {
			assert!(check_podman_socket(bad).is_err(), "{bad:?}");
		}
	}

	#[tokio::test]
	async fn an_agent_of_another_release_is_refused_at_once() {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("agent.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		let health = serde_json::json!({ "version": "0.0.1", "podman_version": "5" }).to_string();
		let app = axum::Router::new().route("/v1/health", axum::routing::get(|| async { health }));
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let connect = || async { Ok::<_, crate::FleetError>(AgentClient::local(socket.clone())) };
		let refused = await_agent(connect).await.err().unwrap().to_string();
		assert_eq!(
			refused,
			format!("agent reports version 0.0.1, expected {VERSION}")
		);
	}
}
