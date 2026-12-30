use hyper::Method;

use crate::client::{AgentClient, EventStream, HEALTH_TIMEOUT, REQUEST_TIMEOUT};
use crate::error::FleetError;

impl AgentClient {
	/// The last `tail` lines a container printed; with `follow`, also what it prints from now on.
	/// `container` is its id or its name.
	///
	/// # Errors
	/// As [`AgentClient::stream`]; `Invalid` when there is no such container.
	pub async fn container_logs(
		&self,
		container: &str,
		tail: u32,
		follow: bool,
	) -> Result<EventStream, FleetError> {
		let path = format!(
			"/v1/containers/{}/logs?tail={tail}&follow={follow}",
			urlencode(container)
		);
		self.stream(Method::GET, &path, None::<&()>).await
	}

	/// Searches the container logs the agent keeps.
	///
	/// # Errors
	/// `Invalid` carrying the agent's message for a query it refuses (a regular expression
	/// that does not compile); see [`AgentClient::health`] otherwise.
	pub async fn log_search(
		&self,
		req: &proto::LogSearchRequest,
	) -> Result<proto::LogSearchResult, FleetError> {
		self.json_within_messages(REQUEST_TIMEOUT, Method::POST, "/v1/logs/search", Some(req))
			.await
	}

	/// Tells the agent how long and how much to keep, and where to forward.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn log_config(&self, config: &proto::LogConfig) -> Result<(), FleetError> {
		self.send_json(Method::PUT, "/v1/logs/config", config).await
	}

	/// What the agent's log store holds and how forwarding is doing.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn log_status(&self) -> Result<proto::LogStatus, FleetError> {
		self.json_within(HEALTH_TIMEOUT, Method::GET, "/v1/logs/status", None::<&()>)
			.await
	}
}

/// Percent-encodes a query value or a path segment: everything but unreserved characters.
pub(crate) fn urlencode(value: &str) -> String {
	use std::fmt::Write;
	value.bytes().fold(String::new(), |mut out, b| {
		if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
			out.push(char::from(b));
		} else {
			let _ = write!(out, "%{b:02X}");
		}
		out
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures_util::StreamExt;

	#[tokio::test]
	async fn a_container_name_stays_one_segment_of_the_path() {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("agent.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		let app = axum::Router::new().fallback(|uri: hyper::Uri| async move {
			let line = uri.to_string();
			let event = proto::Event::Log {
				stream: proto::Stream::Stdout,
				line,
			};
			serde_json::to_string(&event).unwrap()
		});
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let client = AgentClient::local(socket);
		for (name, path) in [
			(
				"app-1_web.x",
				"/v1/containers/app-1_web.x/logs?tail=5&follow=false",
			),
			(
				"a/../b?c#d",
				"/v1/containers/a%2F..%2Fb%3Fc%23d/logs?tail=5&follow=false",
			),
		] {
			let mut events = client.container_logs(name, 5, false).await.unwrap();
			let Some(Ok(proto::Event::Log { line, .. })) = events.next().await else {
				panic!("no line for {name}");
			};
			assert_eq!(line, path);
		}
	}
}
