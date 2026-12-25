use super::{
	EndpointSettings, HashMap, ListContainersOptions, NetworkConnectRequest, NetworkCreateRequest,
	Podman, PodmanError, VolumeCreateRequest, summary_name,
};

impl Podman {
	/// Creates the network unless it exists.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn ensure_network(&self, name: &str) -> Result<(), PodmanError> {
		match self
			.docker
			.create_network(NetworkCreateRequest {
				name: name.to_string(),
				..Default::default()
			})
			.await
		{
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 409, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Creates the network, without outbound access when `internal`, unless
	/// it exists (it is then left as it is).
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn create_network(&self, name: &str, internal: bool) -> Result<(), PodmanError> {
		match self
			.docker
			.create_network(NetworkCreateRequest {
				name: name.to_string(),
				internal: internal.then_some(true),
				..Default::default()
			})
			.await
		{
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 409, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Every network of the server, with the names of its containers.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn list_networks(&self) -> Result<Vec<proto::NetworkInfo>, PodmanError> {
		let all = self
			.docker
			.list_networks(None::<bollard::query_parameters::ListNetworksOptions>)
			.await?;
		let mut out = Vec::new();
		for network in all {
			let Some(name) = network.name else { continue };
			// The list call does not carry the members; inspect for them.
			let members = self.inspect_network(&name).await?;
			out.push(proto::NetworkInfo {
				internal: network.internal.unwrap_or(false),
				driver: network.driver.unwrap_or_default(),
				containers: members.map(|m| m.containers).unwrap_or_default(),
				name,
			});
		}
		out.sort_by(|a, b| a.name.cmp(&b.name));
		Ok(out)
	}

	/// One network; `None` when it does not exist.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn inspect_network(
		&self,
		name: &str,
	) -> Result<Option<proto::NetworkInfo>, PodmanError> {
		match self
			.docker
			.inspect_network(
				name,
				None::<bollard::query_parameters::InspectNetworkOptions>,
			)
			.await
		{
			Ok(n) => {
				let mut containers: Vec<String> = n
					.containers
					.unwrap_or_default()
					.into_values()
					.filter_map(|c| c.name)
					.collect();
				containers.sort();
				Ok(Some(proto::NetworkInfo {
					name: n.name.unwrap_or_else(|| name.to_string()),
					internal: n.internal.unwrap_or(false),
					driver: n.driver.unwrap_or_default(),
					containers,
				}))
			}
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// The names of every container on `network`, stopped and created ones too. Podman's
	/// network inspect lists only the running ones, yet removing the network is refused for all
	/// of them.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn network_members(&self, network: &str) -> Result<Vec<String>, PodmanError> {
		let filters = HashMap::from([("network".to_string(), vec![network.to_string()])]);
		let all = self
			.docker
			.list_containers(Some(ListContainersOptions {
				all: true,
				filters: Some(filters),
				..Default::default()
			}))
			.await?;
		let mut names: Vec<String> = all
			.iter()
			.filter_map(summary_name)
			.map(str::to_owned)
			.collect();
		names.sort();
		Ok(names)
	}

	/// The IPv4 subnet of a network (`10.89.0.0/24`); `None` when it does not exist or has none.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn network_subnet(&self, name: &str) -> Result<Option<String>, PodmanError> {
		match self
			.docker
			.inspect_network(
				name,
				None::<bollard::query_parameters::InspectNetworkOptions>,
			)
			.await
		{
			Ok(n) => Ok(n
				.ipam
				.and_then(|ipam| ipam.config)
				.into_iter()
				.flatten()
				.filter_map(|c| c.subnet)
				.find(|subnet| !subnet.contains(':'))),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// Joins a running or stopped container to a network. Already being on it
	/// is fine.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn connect_network(
		&self,
		network: &str,
		container: &str,
		aliases: &[String],
	) -> Result<(), PodmanError> {
		match self
			.docker
			.connect_network(
				network,
				NetworkConnectRequest {
					container: container.to_string(),
					endpoint_config: Some(EndpointSettings {
						aliases: (!aliases.is_empty()).then(|| aliases.to_vec()),
						..Default::default()
					}),
				},
			)
			.await
		{
			Ok(())
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 409, ..
			}) => Ok(()),
			Err(bollard::errors::Error::DockerResponseServerError { message, .. })
				if message.contains("already") =>
			{
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// Takes a container off a network. Not being on it is fine.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn disconnect_network(
		&self,
		network: &str,
		container: &str,
	) -> Result<(), PodmanError> {
		match self
			.docker
			.disconnect_network(
				network,
				bollard::models::NetworkDisconnectRequest {
					container: container.to_string(),
					force: Some(true),
				},
			)
			.await
		{
			Ok(()) => Ok(()),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404 | 409 | 500,
				message,
			}) if message.contains("not connected")
				|| message.contains("no such")
				|| message.contains("not found")
				|| message.contains("No such") =>
			{
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// Removes a network. Podman answers 409 while containers are on it and
	/// 404 when it does not exist; a missing one is fine here.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn remove_network(&self, name: &str) -> Result<(), PodmanError> {
		match self.docker.remove_network(name).await {
			Ok(())
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Creates the volume unless it exists.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn ensure_volume(&self, name: &str) -> Result<(), PodmanError> {
		match self.docker.inspect_volume(name).await {
			Ok(_) => Ok(()),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => {
				self.docker
					.create_volume(VolumeCreateRequest {
						name: Some(name.to_string()),
						..Default::default()
					})
					.await?;
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// Removes a volume. Podman answers 409 while a container uses it and 404
	/// when it does not exist; callers decide what those mean.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn remove_volume(&self, name: &str) -> Result<(), PodmanError> {
		self.docker
			.remove_volume(name, None::<bollard::query_parameters::RemoveVolumeOptions>)
			.await?;
		Ok(())
	}
}
