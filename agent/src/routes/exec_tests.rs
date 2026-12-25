use super::is_exec_service;

#[test]
fn exec_is_for_tailnet_sidecars_only() {
	assert!(is_exec_service(Some("ts-app-7")));
	assert!(!is_exec_service(Some("app-7")));
	assert!(!is_exec_service(Some("db-3")));
	assert!(!is_exec_service(None));
}
