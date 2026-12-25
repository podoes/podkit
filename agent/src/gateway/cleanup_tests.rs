//! The chat and MCP containers are gone however their run ends.

use proto::{Event, GatewayChatRequest, GatewayMcpToolsRequest};
use tokio::sync::mpsc;

use super::{chat, mcp};
use crate::test_podman::{Behaviour, Fake};

fn chat_request() -> GatewayChatRequest {
	GatewayChatRequest {
		key: "pk-secret".to_owned(),
		body: r#"{"model":"a"}"#.to_owned(),
		timeout_s: 5,
	}
}

fn mcp_request() -> GatewayMcpToolsRequest {
	serde_json::from_value(serde_json::json!({
		"key": "pk-secret", "name": "docs", "timeout_s": 5,
	}))
	.unwrap()
}

async fn run(fake: &Fake, mcp: bool) -> Vec<Event> {
	let (tx, mut rx) = mpsc::channel(16);
	if mcp {
		mcp::tools(fake.podman.clone(), mcp_request(), tx).await;
	} else {
		chat::run(fake.podman.clone(), chat_request(), tx).await;
	}
	let mut events = Vec::new();
	while let Some(event) = rx.recv().await {
		events.push(event);
	}
	events
}

#[tokio::test]
async fn a_finished_run_forwards_lines_and_removes_its_container() {
	for (is_mcp, kind) in [(false, "chat"), (true, "mcp")] {
		let fake = Fake::new(Behaviour {
			logs: "one\n\ntwo\npartial",
			..Behaviour::default()
		});
		let events = run(&fake, is_mcp).await;
		let text: Vec<String> = events
			.iter()
			.map(|e| serde_json::to_string(e).unwrap())
			.collect();
		assert_eq!(
			text,
			[
				r#"{"type":"log","stream":"stdout","line":"one"}"#,
				r#"{"type":"log","stream":"stdout","line":"two"}"#,
				r#"{"type":"done"}"#,
			]
		);
		let removed = fake.await_removed(1).await;
		assert_eq!(removed.len(), 1, "{removed:?}");
		assert!(removed[0].starts_with(&format!("podkit-{kind}-")));
	}
}

#[tokio::test]
async fn a_refused_container_is_reported_and_removed() {
	for (is_mcp, what) in [(false, "chat"), (true, "MCP")] {
		let fake = Fake::new(Behaviour {
			refuse_create: true,
			..Behaviour::default()
		});
		let events = run(&fake, is_mcp).await;
		assert!(
			matches!(&events[..], [Event::Failed { message }]
				if message.starts_with(&format!("{what} create failed: "))),
			"{events:?}"
		);
		assert_eq!(fake.await_removed(1).await.len(), 1);
	}
}

#[tokio::test]
async fn a_dropped_run_removes_its_container() {
	for is_mcp in [false, true] {
		let fake = Fake::new(Behaviour {
			hang_logs: true,
			..Behaviour::default()
		});
		let waited =
			tokio::time::timeout(std::time::Duration::from_millis(300), run(&fake, is_mcp)).await;
		assert!(waited.is_err());
		assert_eq!(fake.await_removed(1).await.len(), 1);
	}
}
