use super::*;

/// What this build reads for a name no version of it has.
fn newer<T: serde::de::DeserializeOwned>() -> T {
	serde_json::from_str("\"added_later\"").unwrap()
}

#[test]
fn an_event() {
	let event: Event = serde_json::from_str(r#"{"type":"added_later","detail":1}"#).unwrap();
	assert_eq!(event, Event::Unknown);
}

#[test]
fn a_phase() {
	assert_eq!(newer::<Phase>(), Phase::Unknown);
}

#[test]
fn a_stream() {
	assert_eq!(newer::<Stream>(), Stream::Unknown);
}

#[test]
fn a_log_level() {
	assert_eq!(newer::<LogLevel>(), LogLevel::Unknown);
}

#[test]
fn a_container_event_kind() {
	assert_eq!(newer::<ContainerEventKind>(), ContainerEventKind::Unknown);
}

#[test]
fn a_container_state() {
	assert_eq!(newer::<ContainerState>(), ContainerState::Unknown);
}

#[test]
fn a_health_status() {
	assert_eq!(newer::<HealthStatus>(), HealthStatus::Unknown);
}

#[test]
fn an_egress_state() {
	assert_eq!(newer::<EgressState>(), EgressState::Unknown);
}
