use super::*;

#[tokio::test]
async fn an_endless_output_without_a_newline_is_refused_at_the_cap() {
	let chunk = bytes::Bytes::from(vec![b'x'; 64 << 10]);
	let endless = stream::repeat_with(move || {
		Ok(LogOutput::StdOut {
			message: chunk.clone(),
		})
	});
	let refused = collect_stdout(endless).await.unwrap_err();
	assert_eq!(refused.to_string(), "the command wrote more than 16 MB");
}

#[test]
fn a_limited_container_drops_the_capabilities_that_change_its_address() {
	assert_eq!(cap_drop(false, &[]), None);
	assert_eq!(
		cap_drop(false, &["MKNOD".to_owned()]),
		Some(vec!["MKNOD".to_owned()])
	);
	assert_eq!(
		cap_drop(true, &["NET_RAW".to_owned()]),
		Some(vec!["NET_RAW".to_owned(), "NET_ADMIN".to_owned()])
	);
}

#[test]
fn a_zero_negative_or_non_finite_limit_is_an_error_and_none_is_fine() {
	assert!(check_limits(None, None).is_ok());
	assert!(check_limits(Some(1 << 20), Some(0.5)).is_ok());
	assert!(check_limits(None, Some(0.01)).is_ok());
	assert!(check_limits(None, Some(f64::from(0.01_f32))).is_ok());
	assert!(check_limits(None, Some(65_536.0)).is_ok());
	for (memory, cpu) in [
		(Some(0), None),
		(Some(-1), None),
		(None, Some(0.0)),
		(None, Some(-1.0)),
		(None, Some(1e-30)),
		(None, Some(1e-6)),
		(None, Some(0.0004)),
		(None, Some(0.0009)),
		(None, Some(0.001)),
		(None, Some(0.0099)),
		(None, Some(70_000.0)),
		(None, Some(f64::NAN)),
		(None, Some(f64::INFINITY)),
	] {
		assert!(check_limits(memory, cpu).is_err(), "{memory:?} {cpu:?}");
	}
}

fn paths(request: &GpuRequest) -> Result<Vec<String>, String> {
	gpu_devices(request).map(|d| d.into_iter().map(|m| m.path_on_host.unwrap()).collect())
}

fn req(vendor: GpuVendor, devices: GpuDevices) -> GpuRequest {
	GpuRequest { vendor, devices }
}

#[test]
fn gpu_nvidia_maps_to_cdi_names() {
	assert_eq!(
		paths(&req(GpuVendor::Nvidia, GpuDevices::All)).unwrap(),
		["nvidia.com/gpu=all"]
	);
	assert_eq!(
		paths(&req(GpuVendor::Nvidia, GpuDevices::Count(2))).unwrap(),
		["nvidia.com/gpu=0", "nvidia.com/gpu=1"]
	);
	assert_eq!(
		paths(&req(
			GpuVendor::Nvidia,
			GpuDevices::Ids(vec!["1".into(), "GPU-abc-123".into()])
		))
		.unwrap(),
		["nvidia.com/gpu=1", "nvidia.com/gpu=GPU-abc-123"]
	);
}

#[test]
fn container_sysctls_lower_the_unprivileged_port_floor_unless_told_otherwise() {
	let key = "net.ipv4.ip_unprivileged_port_start";
	assert_eq!(
		container_sysctls(&[], false),
		HashMap::from([(key.to_string(), "0".to_string())])
	);
	let own = [(key.to_string(), "1024".to_string())];
	assert_eq!(
		container_sysctls(&own, false),
		HashMap::from([(key.to_string(), "1024".to_string())]),
		"a value the spec sets wins"
	);
	let other = [("net.core.somaxconn".to_string(), "1024".to_string())];
	assert_eq!(
		container_sysctls(&other, false),
		HashMap::from([
			("net.core.somaxconn".to_string(), "1024".to_string()),
			(key.to_string(), "0".to_string()),
		])
	);
	assert!(
		!container_sysctls(&other, true).contains_key(key),
		"a container with no network keeps the host's floor"
	);
}

#[test]
fn gpu_amd_maps_to_kfd_and_dri() {
	assert_eq!(
		paths(&req(GpuVendor::Amd, GpuDevices::All)).unwrap(),
		["/dev/kfd", "/dev/dri"]
	);
	assert_eq!(
		paths(&req(
			GpuVendor::Amd,
			GpuDevices::Ids(vec!["renderD128".into()])
		))
		.unwrap(),
		["/dev/kfd", "/dev/dri/renderD128"]
	);
	assert!(paths(&req(GpuVendor::Amd, GpuDevices::Count(1))).is_err());
}

#[test]
fn gpu_rejects_empty_and_hostile_requests() {
	assert!(paths(&req(GpuVendor::Nvidia, GpuDevices::Count(0))).is_err());
	assert!(paths(&req(GpuVendor::Nvidia, GpuDevices::Ids(vec![]))).is_err());
	for bad in ["", "../x", "a=b", "0 /dev/mem"] {
		for vendor in [GpuVendor::Nvidia, GpuVendor::Amd] {
			assert!(
				paths(&req(vendor, GpuDevices::Ids(vec![bad.into()]))).is_err(),
				"{bad:?}"
			);
		}
	}
}

#[test]
fn registry_host_cases() {
	for (input, host) in [
		("alpine:3", "docker.io"),
		("traefik/whoami", "docker.io"),
		("ghcr.io/me/app:1", "ghcr.io"),
		("localhost:5000/app", "localhost:5000"),
		("localhost/app", "localhost"),
	] {
		assert_eq!(registry_host(input), host, "{input}");
	}
}

#[test]
fn stack_health_checks_are_sent_in_nanoseconds() {
	let config = health_config(&proto::Healthcheck {
		test: vec!["CMD-SHELL".into(), "true".into()],
		interval_ms: Some(2_000),
		timeout_ms: Some(500),
		retries: Some(4),
		start_period_ms: None,
	});
	assert_eq!(config.test, Some(vec!["CMD-SHELL".into(), "true".into()]));
	assert_eq!(config.interval, Some(2_000_000_000));
	assert_eq!(config.timeout, Some(500_000_000));
	assert_eq!(config.retries, Some(4));
	assert_eq!(config.start_period, None);
}

#[test]
fn stack_health_status_comes_from_the_inspect_state() {
	use bollard::models::{ContainerState, Health, HealthStatusEnum};
	let inspect = |health: Option<HealthStatusEnum>| ContainerInspectResponse {
		state: Some(ContainerState {
			health: health.map(|status| Health {
				status: Some(status),
				..Default::default()
			}),
			..Default::default()
		}),
		..Default::default()
	};
	assert_eq!(health_of(&inspect(None)), None, "no health check");
	assert_eq!(health_of(&inspect(Some(HealthStatusEnum::NONE))), None);
	assert_eq!(
		health_of(&inspect(Some(HealthStatusEnum::STARTING))),
		Some(proto::HealthStatus::Starting)
	);
	assert_eq!(
		health_of(&inspect(Some(HealthStatusEnum::HEALTHY))),
		Some(proto::HealthStatus::Healthy)
	);
	assert_eq!(
		health_of(&inspect(Some(HealthStatusEnum::UNHEALTHY))),
		Some(proto::HealthStatus::Unhealthy)
	);
	assert_eq!(health_of(&ContainerInspectResponse::default()), None);
}

#[test]
fn split_reference_cases() {
	let cases = [
		("alpine:3.21", ("alpine", Some("3.21"))),
		("alpine", ("alpine", Some("latest"))),
		("localhost:5000/app", ("localhost:5000/app", Some("latest"))),
		("localhost:5000/app:v1", ("localhost:5000/app", Some("v1"))),
		(
			"docker.io/library/alpine@sha256:abc",
			("docker.io/library/alpine@sha256:abc", None),
		),
	];
	for (input, (image, tag)) in cases {
		assert_eq!(
			split_reference(input),
			(image.to_string(), tag.map(str::to_string)),
			"{input}"
		);
	}
}

#[test]
fn rootless_is_read_from_the_security_options() {
	let opts = |o: &[&str]| o.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
	assert!(lists_rootless(&opts(&[
		"name=seccomp,profile=default",
		"name=rootless"
	])));
	assert!(lists_rootless(&opts(&["name=seccomp,name=rootless"])));
	assert!(!lists_rootless(&opts(&[
		"name=seccomp,profile=default",
		"name=selinux"
	])));
	assert!(!lists_rootless(&[]));
}
