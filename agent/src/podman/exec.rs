use super::{LogOutput, LogsOptions, Podman, PodmanError, Stream, StreamExt};

/// The most of a command's stdout [`Podman::exec_output`] keeps: what runs in a container
/// decides how much it writes, and the agent's memory is every team's.
pub const EXEC_OUTPUT_MAX: usize = 16 << 20;

pub(super) async fn collect_stdout(
	output: impl Stream<Item = Result<LogOutput, bollard::errors::Error>>,
) -> Result<Vec<u8>, PodmanError> {
	let mut output = std::pin::pin!(output);
	let mut stdout = Vec::new();
	while let Some(item) = output.next().await {
		if let LogOutput::StdOut { message } | LogOutput::Console { message } = item? {
			if message.len() > EXEC_OUTPUT_MAX - stdout.len() {
				return Err(PodmanError::Invalid(format!(
					"the command wrote more than {} MB",
					EXEC_OUTPUT_MAX >> 20
				)));
			}
			stdout.extend_from_slice(&message);
		}
	}
	Ok(stdout)
}

impl Podman {
	/// Container logs. `tail: None` returns everything.
	pub fn logs(
		&self,
		name: &str,
		tail: Option<u32>,
		follow: bool,
	) -> impl Stream<Item = Result<LogOutput, PodmanError>> + '_ {
		self.docker
			.logs(
				name,
				Some(LogsOptions {
					follow,
					stdout: true,
					stderr: true,
					tail: tail.map_or_else(|| "all".to_string(), |n| n.to_string()),
					..Default::default()
				}),
			)
			.map(|item| item.map_err(PodmanError::from))
	}

	/// Container logs with Podman's own timestamp in front of every line, from `since` (unix
	/// seconds; 0 for the beginning) on, following new output when `follow`. The stream ends
	/// when the container stops, or at the end of what is stored when not following.
	///
	/// Never follow with a `tail`: see [`crate::logstream`].
	pub fn logs_stamped(
		&self,
		name: &str,
		tail: Option<u32>,
		since: i64,
		follow: bool,
	) -> impl Stream<Item = Result<LogOutput, PodmanError>> + '_ {
		self.docker
			.logs(
				name,
				Some(LogsOptions {
					follow,
					stdout: true,
					stderr: true,
					timestamps: true,
					since: i32::try_from(since).unwrap_or(i32::MAX),
					tail: tail.map_or_else(|| "all".to_string(), |n| n.to_string()),
					..Default::default()
				}),
			)
			.map(|item| item.map_err(PodmanError::from))
	}

	/// Starts `cmd` in a running container and hands back its stdin and output, for a command
	/// that is talked to for as long as it runs.
	///
	/// # Errors
	/// Podman is unreachable or refuses the exec.
	pub async fn exec_duplex(
		&self,
		container: &str,
		cmd: &[&str],
	) -> Result<bollard::exec::StartExecResults, PodmanError> {
		let created = self
			.docker
			.create_exec(
				container,
				bollard::exec::CreateExecOptions::<String> {
					attach_stdin: Some(true),
					attach_stdout: Some(true),
					cmd: Some(cmd.iter().map(|c| (*c).to_owned()).collect()),
					..Default::default()
				},
			)
			.await?;
		Ok(self.docker.start_exec(&created.id, None).await?)
	}

	/// Runs `cmd` in a running container and returns its exit status and stdout. Stderr is
	/// dropped. Nothing is written to the command's stdin.
	///
	/// # Errors
	/// Podman is unreachable or refuses the exec (no such container, not running), or the
	/// command writes more than [`EXEC_OUTPUT_MAX`] bytes to stdout.
	pub async fn exec_output(
		&self,
		container: &str,
		cmd: &[&str],
	) -> Result<(i64, String), PodmanError> {
		let created = self
			.docker
			.create_exec(
				container,
				bollard::exec::CreateExecOptions::<String> {
					attach_stdout: Some(true),
					attach_stderr: Some(true),
					cmd: Some(cmd.iter().map(|c| (*c).to_owned()).collect()),
					..Default::default()
				},
			)
			.await?;
		let stdout = match self.docker.start_exec(&created.id, None).await? {
			bollard::exec::StartExecResults::Attached { output, .. } => {
				collect_stdout(output).await?
			}
			bollard::exec::StartExecResults::Detached => Vec::new(),
		};
		// Podman can report the exec as still running for a moment after its output closed.
		for _ in 0..20 {
			let info = self.docker.inspect_exec(&created.id).await?;
			if info.running != Some(true) {
				return Ok((
					info.exit_code.unwrap_or(-1),
					String::from_utf8_lossy(&stdout).into_owned(),
				));
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
		Ok((-1, String::from_utf8_lossy(&stdout).into_owned()))
	}
}
