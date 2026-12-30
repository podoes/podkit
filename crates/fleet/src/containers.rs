use std::time::Duration;

use hyper::Method;

use crate::client::{AgentClient, REQUEST_TIMEOUT};
use crate::encode::urlencode;
use crate::error::FleetError;

/// A container is named by its id or its name.
impl AgentClient {
	/// The containers podkit made on the server, stopped ones too. With `prefix`, those whose name
	/// starts with it.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn list_containers(
		&self,
		prefix: Option<&str>,
	) -> Result<Vec<proto::ContainerInfo>, FleetError> {
		let path = match prefix {
			Some(prefix) => format!("/v1/containers?prefix={}", urlencode(prefix)),
			None => "/v1/containers".to_owned(),
		};
		self.json(Method::GET, &path, None::<&()>).await
	}

	/// Starts a stopped container, and keeps it running from then on.
	///
	/// # Errors
	/// `Invalid` when there is no such container; as [`AgentClient::json`] otherwise.
	pub async fn start_container(&self, container: &str) -> Result<(), FleetError> {
		let path = format!("/v1/containers/{}/start", urlencode(container));
		self.send(Method::POST, &path).await
	}

	/// Stops a container and leaves it stopped. One that does not exist counts as stopped.
	///
	/// # Errors
	/// `Unavailable` also when the container takes longer to stop than an ordinary call waits:
	/// use [`AgentClient::stop_container_within`] for one with a long grace period.
	pub async fn stop_container(&self, container: &str) -> Result<(), FleetError> {
		self.stop_container_within(REQUEST_TIMEOUT, container).await
	}

	/// [`AgentClient::stop_container`] with a time limit of its own.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn stop_container_within(
		&self,
		limit: Duration,
		container: &str,
	) -> Result<(), FleetError> {
		let path = format!("/v1/containers/{}/stop", urlencode(container));
		self.send_within(limit, Method::POST, &path).await
	}

	/// The state of a container, and what its health check says.
	///
	/// # Errors
	/// `Invalid` when there is no such container; as [`AgentClient::json`] otherwise.
	pub async fn container_health(
		&self,
		container: &str,
	) -> Result<proto::ContainerHealth, FleetError> {
		let path = format!("/v1/containers/{}/health", urlencode(container));
		self.json(Method::GET, &path, None::<&()>).await
	}

	/// Sends one HTTP request to a port of a container.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn probe_container(
		&self,
		request: &proto::ProbeRequest,
	) -> Result<proto::ProbeResponse, FleetError> {
		self.json(Method::POST, "/v1/probes", Some(request)).await
	}

	/// Removes every container of a service, running or not. A service with none is fine.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn remove_service(&self, service: &str) -> Result<(), FleetError> {
		let path = format!("/v1/services/{}", urlencode(service));
		self.send(Method::DELETE, &path).await
	}
}
