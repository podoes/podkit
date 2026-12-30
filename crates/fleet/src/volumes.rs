use hyper::Method;

use crate::client::{AgentClient, EventStream};
use crate::encode::urlencode;
use crate::error::FleetError;

impl AgentClient {
	/// Removes a volume and its data. A volume that does not exist counts as removed.
	///
	/// # Errors
	/// `Conflict` while a container uses it; see [`AgentClient::json`] otherwise.
	pub async fn remove_volume(&self, name: &str) -> Result<(), FleetError> {
		let path = format!("/v1/volumes/{}", urlencode(name));
		self.send(Method::DELETE, &path).await
	}

	/// Asks whether the server can read `root`, a folder to mount volumes from.
	///
	/// # Errors
	/// What the agent said of the folder, or that it is too old to be asked.
	pub async fn probe_volume_source(&self, root: String) -> Result<(), FleetError> {
		self.require_volume_sources().await?;
		self.send_json(
			Method::POST,
			"/v1/volume-sources/probe",
			&proto::ProbeSourceRequest { root },
		)
		.await
	}

	/// Archives a volume to a file on the server. Ends with `VolumeDumped`, which names the file.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	pub async fn dump_volume(
		&self,
		request: &proto::VolumeDumpRequest,
	) -> Result<EventStream, FleetError> {
		self.stream(Method::POST, "/v1/volume-backups/dump", Some(request))
			.await
	}

	/// Uploads the file of [`AgentClient::dump_volume`] in parts and deletes it. Ends with
	/// `PartsUploaded`. A request without urls is refused, and deletes the file as well.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	pub async fn upload_volume_dump(
		&self,
		request: &proto::UploadPartsRequest,
	) -> Result<EventStream, FleetError> {
		self.stream(Method::POST, "/v1/volume-backups/upload", Some(request))
			.await
	}

	/// Replaces what is in a volume with an archive the server downloads. Ends with `Done`.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	pub async fn restore_volume(
		&self,
		request: &proto::VolumeRestoreRequest,
	) -> Result<EventStream, FleetError> {
		self.stream(Method::POST, "/v1/volume-backups/restore", Some(request))
			.await
	}
}
