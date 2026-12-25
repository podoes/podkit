use serde_json::json;

use super::*;
use crate::test_podman::{Behaviour, Fake};

#[tokio::test]
async fn an_admin_call_sends_the_payload_on_stdin_and_reads_the_answer() {
	let fake = Fake::new(Behaviour {
		stdout: r#"{"id":"b1"}"#,
		..Behaviour::default()
	});
	let got = admin(
		fake.podman.docker(),
		"g",
		"CreateKey",
		&json!({ "secret": "s" }),
	)
	.await;
	assert_eq!(got, Ok(json!({ "id": "b1" })));
	let seen = fake.seen.lock().unwrap();
	assert_eq!(seen.stdin, r#"{"secret":"s"}"#);
	assert_eq!(
		seen.execs[0]["Cmd"],
		json!(["/garage", "json-api", "CreateKey", "-"])
	);
}

#[tokio::test]
async fn a_failed_admin_call_reports_the_engines_reason() {
	let fake = Fake::new(Behaviour {
		stderr: "noise\nError: no such key\n",
		exit: 1,
		..Behaviour::default()
	});
	let got = admin(fake.podman.docker(), "g", "GetKeyInfo", &json!({})).await;
	assert_eq!(got, Err("GetKeyInfo: no such key".to_owned()));
}
