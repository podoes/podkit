//! Putting a deployment's archive on the server that builds it.

use futures_util::{StreamExt, TryStreamExt};
use tokio_util::io::ReaderStream;

use super::store;
use crate::agents::AgentClient;
use crate::bundle::data::Staged;
use crate::error::ServerError;
use crate::ids::DeploymentId;
use crate::jobs::JobFailure;
use crate::state::AppState;

const GONE: &str =
	"The archive of this deployment is no longer kept: run `podkit up` in its directory again.";

fn failed(message: impl Into<String>) -> JobFailure {
	JobFailure::Failed(message.into())
}

/// Sends the archive of `deployment` to the agent of the server `name`. Returns where it is
/// there, with a guard that removes it when dropped.
///
/// # Errors
/// The archive is gone, the agent is too old to build one, or it did not arrive whole.
pub(crate) async fn stage(
	state: &AppState,
	client: &AgentClient,
	name: &str,
	deployment: DeploymentId,
) -> Result<(Staged, String), JobFailure> {
	let upload = store::of_deployment(&state.db, deployment)
		.await
		.map_err(|e| {
			tracing::error!("cannot read a deployment's upload: {e}");
			failed("database error")
		})?
		.ok_or_else(|| failed(GONE))?;
	let health = client
		.health()
		.await
		.map_err(|_| failed("the agent did not answer"))?;
	let has = |f: &str| health.features.iter().any(|have| have == f);
	if !has(proto::upload::FEATURE_UPLOAD) || !has(proto::bundle::FEATURE_BUNDLE) {
		return Err(failed(format!(
			"the agent on {name} (version {}) is too old to build an uploaded directory: update podkit-agent",
			health.version
		)));
	}
	let file = tokio::fs::File::open(store::file(state, &upload.sha256))
		.await
		.map_err(|_| failed(GONE))?;
	let body = ReaderStream::new(file)
		.map_err(|e| {
			tracing::error!("cannot read an upload: {e}");
			ServerError::Internal
		})
		.boxed();
	let token = format!("up-{}-{}", deployment.0, crate::ids::BackupId::generate().0);
	let size = u64::try_from(upload.size_bytes).unwrap_or(0);
	let sent = client
		.bundle_write(&token, size, proto::upload::MAX_TAR_BYTES, body)
		.await
		.map_err(|e| failed(format!("the archive could not be sent to {name}: {e}")))?;
	let path = sent.path.clone();
	let staged = Staged(vec![(client.clone(), sent.path)]);
	if sent.sha256 != upload.sha256 {
		return Err(failed("the archive changed on the way: deploy again"));
	}
	Ok((staged, path))
}
