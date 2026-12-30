use std::time::Duration;

use bytes::Bytes;
use hyper::body::Incoming;
use hyper::{Method, Response, StatusCode};

use crate::client::{
	AgentClient, EventStream, MAX_ERROR_BODY_BYTES, answer_bytes, encode, read_limited, reason_of,
	with_timeout,
};
use crate::error::FleetError;

/// Starts work on a server with no check of any quota. A program that limits its users wraps
/// this and exposes only the wrapper.
pub trait LaunchUnguarded {
	/// Starts a container from `spec` (`POST /v1/deploy`) and streams what the agent does.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	fn deploy(
		&self,
		spec: &proto::DeploySpec,
	) -> impl Future<Output = Result<EventStream, FleetError>> + Send;

	/// Runs a command or a one-shot container (`POST /v1/cron/run`) and streams its output.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	fn cron_run(
		&self,
		request: &proto::CronRunRequest,
	) -> impl Future<Output = Result<EventStream, FleetError>> + Send;

	/// Clones and builds (`POST /v1/build`) and streams the build.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	fn build(
		&self,
		request: &proto::BuildRequest,
	) -> impl Future<Output = Result<EventStream, FleetError>> + Send;

	/// Has the agent create and start a sandbox (`POST /v1/sandboxes`).
	///
	/// # Errors
	/// As [`AgentClient::sandbox`].
	fn create_sandbox(
		&self,
		spec: &proto::sandbox::SandboxSpec,
		limit: Duration,
	) -> impl Future<Output = Result<(), FleetError>> + Send;
}

impl LaunchUnguarded for AgentClient {
	async fn deploy(&self, spec: &proto::DeploySpec) -> Result<EventStream, FleetError> {
		self.require_egress(spec.egress.as_ref()).await?;
		self.require_sources(&spec.volumes).await?;
		let body = encode(Some(spec))?;
		self.events_of(self.send_request(Method::POST, "/v1/deploy", body)?)
			.await
	}

	async fn cron_run(&self, request: &proto::CronRunRequest) -> Result<EventStream, FleetError> {
		if let proto::CronTarget::Container { egress, .. } = &request.target {
			self.require_egress(egress.as_deref()).await?;
		}
		if let proto::CronTarget::Container { volumes, .. } = &request.target {
			self.require_sources(volumes).await?;
		}
		let body = encode(Some(request))?;
		self.events_of(self.send_request(Method::POST, "/v1/cron/run", body)?)
			.await
	}

	async fn build(&self, request: &proto::BuildRequest) -> Result<EventStream, FleetError> {
		let body = encode(Some(request))?;
		self.events_of(self.send_request(Method::POST, "/v1/build", body)?)
			.await
	}

	async fn create_sandbox(
		&self,
		spec: &proto::sandbox::SandboxSpec,
		limit: Duration,
	) -> Result<(), FleetError> {
		self.require_egress(spec.egress.as_ref()).await?;
		let body = encode(Some(spec))?;
		let request = self.send_request(Method::POST, "/v1/sandboxes", body);
		sandbox_answer(limit, request).await.map(drop)
	}
}

pub(crate) async fn sandbox_answer<F>(
	limit: Duration,
	request: Result<F, FleetError>,
) -> Result<Bytes, FleetError>
where
	F: Future<Output = Result<Response<Incoming>, FleetError>>,
{
	with_timeout(limit, async {
		let resp = request?.await?;
		let status = resp.status();
		if status.is_success() {
			return answer_bytes(resp).await;
		}
		let bytes = read_limited(resp.into_body(), MAX_ERROR_BODY_BYTES).await?;
		let Ok(answer) = serde_json::from_slice::<proto::ErrorBody>(&bytes) else {
			tracing::warn!(%status, "the agent refused a sandbox call without a reason");
			return Err(FleetError::Unavailable);
		};
		let reason = reason_of(&answer.error);
		Err(match status {
			StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => FleetError::Invalid(reason),
			StatusCode::CONFLICT => FleetError::Conflict(reason),
			StatusCode::PAYLOAD_TOO_LARGE => FleetError::TooLarge(reason),
			_ => FleetError::Failed(reason),
		})
	})
	.await
}
