use std::any::Any;
use std::sync::Arc;

use hyper::StatusCode;
use tokio::net::UnixStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as WsError;

use crate::client::{AgentClient, HEALTH_TIMEOUT, REQUEST_TIMEOUT, unavailable, with_timeout};
use crate::encode::urlencode;
use crate::error::FleetError;

/// An open terminal on an agent: the WebSocket, plus the tunnel it runs through (kept
/// alive while the shell is).
pub struct AgentTerminal {
	/// Carries the frames of the shell.
	pub socket: WebSocketStream<UnixStream>,
	_tunnel: Option<Arc<dyn Any + Send + Sync>>,
}

impl AgentClient {
	/// Opens an interactive shell in `container` and returns the agent's WebSocket (the
	/// frames are described at [`proto::TerminalControl`]). The handshake happens here, so
	/// a container that is gone or not running fails now, before the caller upgrades its
	/// own client. There is no timeout once it is open; dropping the socket ends the shell.
	///
	/// # Errors
	/// `Conflict` when the container is not running, `Invalid` when it does not exist,
	/// `Unavailable` otherwise.
	pub async fn terminal(
		&self,
		container: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, FleetError> {
		let container = urlencode(container);
		self.shell(&format!(
			"/v1/containers/{container}/terminal?cols={cols}&rows={rows}"
		))
		.await
	}

	/// [`AgentClient::terminal`] in a container of the server that podkit did not make.
	///
	/// # Errors
	/// As [`AgentClient::terminal`].
	pub async fn host_terminal(
		&self,
		container: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, FleetError> {
		let container = urlencode(container);
		self.shell(&format!(
			"/v1/host/containers/{container}/terminal?cols={cols}&rows={rows}"
		))
		.await
	}

	/// Opens the socket a command is run over (`GET /v1/containers/{container}/command`).
	///
	/// # Errors
	/// As [`AgentClient::terminal`], and `Conflict` naming `server` when its agent is too old.
	pub async fn exec(
		&self,
		server: &str,
		container: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, FleetError> {
		let health = self.health().await?;
		if !health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_TERMINAL_EXEC)
		{
			return Err(FleetError::Conflict(format!(
				"the agent of server {server} (version {}) is too old to run a command: update podkit-agent",
				health.version
			)));
		}
		let container = urlencode(container);
		self.shell(&format!(
			"/v1/containers/{container}/command?cols={cols}&rows={rows}"
		))
		.await
	}

	async fn shell(&self, path: &str) -> Result<AgentTerminal, FleetError> {
		match self.websocket(path).await? {
			Ok(terminal) => Ok(terminal),
			Err(WsError::Http(resp)) => {
				let message = resp
					.body()
					.as_deref()
					.and_then(|b| serde_json::from_slice::<proto::ErrorBody>(b).ok())
					.map(|b| b.error);
				Err(match (resp.status(), message) {
					(StatusCode::CONFLICT, _) => {
						FleetError::Conflict("The container is not running.".to_owned())
					}
					(StatusCode::NOT_FOUND, _) => {
						FleetError::Invalid("The container does not exist.".to_owned())
					}
					(status, message) => {
						tracing::warn!(%status, ?message, "agent refused the terminal");
						FleetError::Unavailable
					}
				})
			}
			Err(e) => Err(unavailable("agent terminal handshake")(e)),
		}
	}

	/// Opens a WebSocket on the agent. The inner error is the agent's answer to the handshake.
	pub(crate) async fn websocket(
		&self,
		path: &str,
	) -> Result<Result<AgentTerminal, WsError>, FleetError> {
		let stream = with_timeout(HEALTH_TIMEOUT, async {
			UnixStream::connect(&self.socket)
				.await
				.map_err(unavailable("connect to agent"))
		})
		.await?;
		let handshake = tokio_tungstenite::client_async(format!("ws://agent{path}"), stream);
		let opened = with_timeout(REQUEST_TIMEOUT, async { Ok(handshake.await) }).await?;
		Ok(opened.map(|(socket, _)| AgentTerminal {
			socket,
			_tunnel: self.keep_alive.clone(),
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

	/// Answers one handshake with `status`, and returns what the client asked for.
	async fn refused(status: &str, host: bool) -> (String, FleetError) {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("agent.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		let agent = async {
			let (stream, _) = listener.accept().await.unwrap();
			let mut stream = BufReader::new(stream);
			let mut first = String::new();
			stream.read_line(&mut first).await.unwrap();
			let mut line = String::new();
			while line != "\r\n" {
				line.clear();
				stream.read_line(&mut line).await.unwrap();
			}
			let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
			stream.write_all(answer.as_bytes()).await.unwrap();
			first.split(' ').nth(1).unwrap().to_owned()
		};
		let client = AgentClient::local(socket);
		let call = async {
			if host {
				client.host_terminal("web", 80, 24).await
			} else {
				client.terminal("web", 80, 24).await
			}
		};
		let (path, answer) = tokio::join!(agent, call);
		(path, answer.err().unwrap())
	}

	#[tokio::test]
	async fn a_refused_shell_says_why() {
		let (path, error) = refused("409 Conflict", false).await;
		assert_eq!(path, "/v1/containers/web/terminal?cols=80&rows=24");
		assert!(matches!(error, FleetError::Conflict(m) if m == "The container is not running."));
		let (path, error) = refused("404 Not Found", true).await;
		assert_eq!(path, "/v1/host/containers/web/terminal?cols=80&rows=24");
		assert!(matches!(error, FleetError::Invalid(m) if m == "The container does not exist."));
	}
}
