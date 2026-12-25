//! `PUT /v1/containers/{id}/pooler-auth`: makes or drops [`proto::POOLER_ROLE`] in a Postgres
//! container, as the database's own user.

use bollard::Docker;
use futures_util::StreamExt;
use proto::{PoolerAuth, PoolerAuthResult};
use tokio::io::AsyncWriteExt;

use crate::backup::{exec_sh, exit_code};

/// Waits for the server to listen on TCP (the image's first start listens on the socket only),
/// then reads SQL from stdin.
const PSQL: &str = "for i in $(seq 1 60); do pg_isready -q -h 127.0.0.1 -U \"$POSTGRES_USER\" \
	&& break; sleep 1; done; \
	exec psql -X -q -A -t -v ON_ERROR_STOP=1 -U \"$POSTGRES_USER\" -d postgres";

fn parse(output: &str) -> Option<(u32, bool)> {
	let (max, md5) = output
		.lines()
		.rev()
		.find(|l| !l.trim().is_empty())?
		.trim()
		.split_once('|')?;
	Some((max.parse().ok()?, md5 == "t"))
}

/// Runs the setup, or the drop when `request` has no password, inside `container`.
///
/// # Errors
/// A message safe to show the database's owner: it never holds the password.
pub async fn apply(
	docker: &Docker,
	container: &str,
	request: &PoolerAuth,
) -> Result<PoolerAuthResult, String> {
	let sql = request
		.password
		.as_deref()
		.map_or_else(proto::pooler_drop_sql, |password| {
			proto::pooler_setup_sql(&request.owner, password)
		});
	let mut exec = exec_sh(docker, container, PSQL.to_owned(), true).await?;
	exec.input
		.write_all(sql.as_bytes())
		.await
		.map_err(|e| format!("cannot write to psql: {e}"))?;
	exec.input
		.shutdown()
		.await
		.map_err(|e| format!("cannot write to psql: {e}"))?;
	let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
	while let Some(item) = exec.output.next().await {
		match item.map_err(|e| format!("exec stream: {e}"))? {
			bollard::container::LogOutput::StdErr { message } => stderr.extend_from_slice(&message),
			other => stdout.extend_from_slice(&other.into_bytes()),
		}
	}
	if exit_code(docker, &exec.id).await? != 0 {
		// Only the error line: the lines under it quote the statement.
		let stderr = String::from_utf8_lossy(&stderr);
		let reason = stderr
			.lines()
			.find(|l| l.contains("ERROR:") || l.contains("FATAL:"))
			.unwrap_or("psql failed");
		return Err(format!(
			"the pooler's login role could not be set up: {reason}"
		));
	}
	let (max_connections, md5) =
		parse(&String::from_utf8_lossy(&stdout)).ok_or_else(|| "psql gave no answer".to_owned())?;
	if md5 {
		return Err(format!(
			"the password of {} is stored as an md5 hash, which the pooler does not use: rotate \
			 the password with password_encryption = scram-sha-256, then enable pooling",
			request.owner
		));
	}
	Ok(PoolerAuthResult { max_connections })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_answer_is_the_last_line() {
		assert_eq!(parse("\n100|f\n"), Some((100, false)));
		assert_eq!(parse("20|t"), Some((20, true)));
		assert_eq!(parse(""), None);
	}
}
