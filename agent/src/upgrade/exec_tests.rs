use super::*;
use crate::test_podman::{Behaviour, Fake};

#[tokio::test]
async fn an_exec_passes_env_and_stdin_and_returns_both_streams() {
	let fake = Fake::new(Behaviour {
		stdout: "out",
		stderr: "err",
		exit: 3,
		..Behaviour::default()
	});
	let got = exec(
		fake.podman.docker(),
		"db",
		"psql",
		&[("PGPASSWORD", "x")],
		Some("select 1;"),
	)
	.await
	.unwrap();
	assert_eq!(got, (3, "out".to_owned(), "err".to_owned()));
	let seen = fake.seen.lock().unwrap();
	assert_eq!(seen.stdin, "select 1;");
	assert_eq!(
		seen.execs[0]["Cmd"],
		serde_json::json!(["sh", "-c", "psql"])
	);
	assert_eq!(seen.execs[0]["Env"], serde_json::json!(["PGPASSWORD=x"]));
	assert_eq!(seen.execs[0]["AttachStdin"], true);
	assert!(seen.calls[0].ends_with("/containers/db/exec"));
}
