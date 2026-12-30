use hyper::Method;

use crate::client::AgentClient;
use crate::encode::urlencode;
use crate::error::FleetError;

/// The agent creates and removes only networks whose name starts with
/// [`proto::USER_NETWORK_PREFIX`] or another podkit prefix, and moves only podkit's containers.
impl AgentClient {
	/// Every network of the server, with the containers on it.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn list_networks(&self) -> Result<Vec<proto::NetworkInfo>, FleetError> {
		self.json(Method::GET, "/v1/networks", None::<&()>).await
	}

	/// One network with the containers on it.
	///
	/// # Errors
	/// `Invalid` when there is no such network; as [`AgentClient::json`] otherwise.
	pub async fn network(&self, name: &str) -> Result<proto::NetworkInfo, FleetError> {
		self.json(Method::GET, &route(name), None::<&()>).await
	}

	/// Creates a network. One that exists is left as it is and returned.
	///
	/// # Errors
	/// `Invalid` for a name the agent does not manage; as [`AgentClient::json`] otherwise.
	pub async fn create_network(
		&self,
		network: &proto::NetworkCreate,
	) -> Result<proto::NetworkInfo, FleetError> {
		self.json(Method::POST, "/v1/networks", Some(network)).await
	}

	/// Removes a network. One that does not exist counts as removed.
	///
	/// # Errors
	/// `Conflict` naming the containers still on it, `Invalid` for a name the agent does not
	/// manage; as [`AgentClient::json`] otherwise.
	pub async fn remove_network(&self, name: &str) -> Result<(), FleetError> {
		self.send(Method::DELETE, &route(name)).await
	}

	/// Puts a container on a network. One that is on it already stays as it is.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn connect_network(
		&self,
		name: &str,
		member: &proto::NetworkMember,
	) -> Result<(), FleetError> {
		let path = format!("{}/connect", route(name));
		self.send_json(Method::POST, &path, member).await
	}

	/// Takes a container off a network. One that is not on it is fine.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn disconnect_network(&self, name: &str, container: &str) -> Result<(), FleetError> {
		let path = format!("{}/disconnect", route(name));
		let member = proto::NetworkMember {
			container: container.to_owned(),
			aliases: Vec::new(),
		};
		self.send_json(Method::POST, &path, &member).await
	}
}

fn route(name: &str) -> String {
	format!("/v1/networks/{}", urlencode(name))
}
