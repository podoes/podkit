//! The launch requests of the agent, behind what [`crate::quotas::guard`] admitted.

use podkit_fleet::{AgentClient, EventStream, FleetError, LaunchUnguarded};

use crate::quotas::guard::Admitted;
use crate::sandboxes::service::CREATE_LIMIT;

/// Starts work on a server. Every method takes what the guard admitted.
pub trait Launch {
	/// Starts a container from `spec` and streams what the agent does.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	fn deploy(
		&self,
		spec: Admitted<'_, proto::DeploySpec>,
	) -> impl Future<Output = Result<EventStream, FleetError>> + Send;

	/// Runs a command or a one-shot container and streams its output.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	fn cron_run(
		&self,
		request: Admitted<'_, proto::CronRunRequest>,
	) -> impl Future<Output = Result<EventStream, FleetError>> + Send;

	/// Clones and builds, and streams the build.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	fn build(
		&self,
		request: Admitted<'_, proto::BuildRequest>,
	) -> impl Future<Output = Result<EventStream, FleetError>> + Send;

	/// Has the agent create and start a sandbox.
	///
	/// # Errors
	/// As [`AgentClient::sandbox`].
	fn create_sandbox(
		&self,
		spec: Admitted<'_, proto::sandbox::SandboxSpec>,
	) -> impl Future<Output = Result<(), FleetError>> + Send;
}

impl Launch for AgentClient {
	async fn deploy(
		&self,
		spec: Admitted<'_, proto::DeploySpec>,
	) -> Result<EventStream, FleetError> {
		LaunchUnguarded::deploy(self, spec.get()).await
	}

	async fn cron_run(
		&self,
		request: Admitted<'_, proto::CronRunRequest>,
	) -> Result<EventStream, FleetError> {
		LaunchUnguarded::cron_run(self, request.get()).await
	}

	async fn build(
		&self,
		request: Admitted<'_, proto::BuildRequest>,
	) -> Result<EventStream, FleetError> {
		LaunchUnguarded::build(self, request.get()).await
	}

	async fn create_sandbox(
		&self,
		spec: Admitted<'_, proto::sandbox::SandboxSpec>,
	) -> Result<(), FleetError> {
		LaunchUnguarded::create_sandbox(self, spec.get(), CREATE_LIMIT).await
	}
}
