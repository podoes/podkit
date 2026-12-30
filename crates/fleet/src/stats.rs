use hyper::Method;

use crate::client::{AgentClient, HARDWARE_TIMEOUT};
use crate::error::FleetError;

impl AgentClient {
	/// One live sample of the host and its containers.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn stats(&self) -> Result<proto::Stats, FleetError> {
		self.json_within(HARDWARE_TIMEOUT, Method::GET, "/v1/stats", None::<&()>)
			.await
	}

	/// Restarts, OOM kills and crashes of podkit containers in `since..until` (unix seconds),
	/// from Podman's event log.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn events(
		&self,
		since: i64,
		until: i64,
	) -> Result<Vec<proto::ContainerEvent>, FleetError> {
		self.json_within(
			HARDWARE_TIMEOUT,
			Method::GET,
			&format!("/v1/events?since={since}&until={until}"),
			None::<&()>,
		)
		.await
	}
}
