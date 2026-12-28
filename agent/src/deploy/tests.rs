use super::*;
use proto::{Ingress, Routing};

fn spec() -> DeploySpec {
	DeploySpec {
		service: "app-1".to_string(),
		instance_id: 9,
		source: Source::Image {
			reference: "alpine:3".to_string(),
			pull: true,
			auth: None,
		},
		env: vec![("A".to_string(), "b".to_string())],
		command: None,
		container_port: Some(8080),
		routing: Some(Routing {
			http_hosts: vec!["x.example.com".to_string()],
			https_hosts: vec![],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![],
			https_port: None,
			access: None,
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			request_log: false,
		}),
		network_aliases: vec!["db".to_string()],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Rolling,
		ingress: Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: None,
			proxy: proto::Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		},
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: None,
		networks: Vec::new(),
		options: proto::ContainerOptions::default(),
		attach: Vec::new(),
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		predeploy: None,
		ready: None,
	}
}

#[test]
fn routed_labels_name_the_podgate_revision_of_a_deployment() {
	let labels = traefik_labels(&spec());
	assert!(labels.contains(&("podgate.revision".to_string(), "d-9".to_string())));
}

#[test]
fn a_routed_service_on_podgate_retries_and_bounds_its_dial() {
	let mut s = spec();
	s.ingress.proxy = proto::Proxy::Podgate;
	let labels = traefik_labels(&s);
	let service = &s.service;
	assert_eq!(label(&labels, "podgate.dial_timeout_secs"), Some("1"));
	assert_eq!(
		label(
			&labels,
			&format!("traefik.http.middlewares.{service}-retry.retry.attempts")
		),
		Some("3")
	);
	assert_eq!(
		label(
			&labels,
			&format!("traefik.http.routers.{service}.middlewares")
		),
		Some(format!("{service}-retry").as_str())
	);

	let traefik = traefik_labels(&spec());
	assert_eq!(label(&traefik, "podgate.dial_timeout_secs"), None);
	assert!(traefik.iter().all(|(k, _)| !k.contains("-retry")));
}

fn sleeping_spec() -> DeploySpec {
	let mut s = spec();
	s.ingress.proxy = proto::Proxy::Podgate;
	s.sleep = Some(proto::Sleep {
		idle_secs: 300,
		wake_timeout_secs: 20,
	});
	s
}

#[test]
fn a_sleeping_application_on_podgate_carries_the_scale_to_zero_labels() {
	let labels = traefik_labels(&sleeping_spec());
	assert_eq!(
		label(&labels, "podgate.scale_to_zero.idle_secs"),
		Some("300")
	);
	assert_eq!(
		label(&labels, "podgate.scale_to_zero.wake_timeout_secs"),
		Some("20")
	);
	assert_eq!(validate(&sleeping_spec()), Ok(()));
	let awake = traefik_labels(&spec());
	assert!(awake.iter().all(|(k, _)| !k.contains("scale_to_zero")));
}

#[test]
fn sleeping_is_refused_where_it_cannot_work() {
	let mut traefik = sleeping_spec();
	traefik.ingress.proxy = proto::Proxy::Traefik;
	assert_eq!(
		validate(&traefik),
		Err("Sleeping when idle needs podgate on this server.".to_string())
	);
	let mut copies = sleeping_spec();
	copies.replicas = Some(proto::Replicas {
		count: 2,
		max_surge: 1,
		max_unavailable: 0,
		sticky: false,
	});
	assert_eq!(
		validate(&copies),
		Err("Sleeping when idle needs one replica.".to_string())
	);
	let mut unrouted = sleeping_spec();
	unrouted.routing = None;
	assert_eq!(
		validate(&unrouted),
		Err("Sleeping when idle needs a routed service.".to_string())
	);
	let mut impatient = sleeping_spec();
	impatient.sleep = Some(proto::Sleep {
		idle_secs: 0,
		wake_timeout_secs: 30,
	});
	assert!(validate(&impatient).is_err());
}

fn canary_spec() -> DeploySpec {
	let mut s = spec();
	s.ingress.proxy = proto::Proxy::Podgate;
	s.canary = Some(proto::Canary {
		step_percent: 25,
		interval_secs: 10,
		max_error_permille: 30,
	});
	s
}

#[test]
fn a_canary_container_is_its_own_revision_with_the_policy_and_the_final_one_has_neither() {
	let s = canary_spec();
	let policy = s.canary.unwrap();
	let mut beside = container_spec(&s, "img", "podkit-app-1-canary-9", &[]);
	crate::canary::relabel(&mut beside.labels, &crate::canary::revision(9), &policy);
	assert_eq!(label(&beside.labels, "podgate.revision"), Some("d-9c"));
	let policy_json: serde_json::Value =
		serde_json::from_str(label(&beside.labels, "podgate.canary").unwrap()).unwrap();
	assert_eq!(
		policy_json,
		serde_json::json!({
			"revision": "d-9c", "step_percent": 25, "interval_secs": 10, "max_error_permille": 30
		})
	);
	let last = container_spec(&s, "img", "podkit-app-1-9", &[]);
	assert_eq!(label(&last.labels, "podgate.revision"), Some("d-9"));
	assert_eq!(label(&last.labels, "podgate.canary"), None);
	assert_eq!(validate(&s), Ok(()));
}

#[test]
fn a_canary_is_refused_where_it_cannot_work() {
	let mut traefik = canary_spec();
	traefik.ingress.proxy = proto::Proxy::Traefik;
	assert_eq!(
		validate(&traefik),
		Err("Canary rollouts need podgate on this server.".to_string())
	);
	let mut unrouted = canary_spec();
	unrouted.routing = None;
	assert_eq!(
		validate(&unrouted),
		Err("Canary rollouts need a routed service.".to_string())
	);
	let mut recreated = canary_spec();
	recreated.strategy = Strategy::Recreate;
	assert!(validate(&recreated).unwrap_err().contains("side by side"));
	let mut asleep = canary_spec();
	asleep.sleep = Some(proto::Sleep {
		idle_secs: 300,
		wake_timeout_secs: 20,
	});
	assert_eq!(
		validate(&asleep),
		Err("Canary rollouts and sleeping when idle cannot be combined.".to_string())
	);
	for (step_percent, interval_secs, max_error_permille) in [
		(0, 10, 30),
		(101, 10, 30),
		(25, 0, 30),
		(25, 10, 0),
		(25, 10, 1001),
	] {
		let mut bad = canary_spec();
		bad.canary = Some(proto::Canary {
			step_percent,
			interval_secs,
			max_error_permille,
		});
		assert!(
			validate(&bad).is_err(),
			"{step_percent} {interval_secs} {max_error_permille}"
		);
	}
}

fn dns_podgate_spec(hosts: &[&str]) -> DeploySpec {
	let mut s = spec();
	s.ingress.proxy = proto::Proxy::Podgate;
	s.ingress.acme_email = Some("a@example.com".to_string());
	s.ingress.dns = vec![proto::DnsResolver {
		id: 5,
		kind: proto::DnsKind::Webhook,
		zones: vec!["example.com".to_string()],
		version: 1,
	}];
	let routing = s.routing.as_mut().unwrap();
	routing.http_hosts.clear();
	routing.dns_hosts = hosts
		.iter()
		.map(|h| proto::DnsHost {
			host: (*h).to_string(),
			provider: 5,
			cert: None,
		})
		.collect();
	s
}

#[test]
fn podgate_is_asked_for_dns01_only_when_a_host_needs_it() {
	let challenge =
		|s: &DeploySpec| label(&traefik_labels(s), "podgate.tls.challenge").map(str::to_string);
	let wildcard = dns_podgate_spec(&["*.example.com"]);
	assert_eq!(challenge(&wildcard).as_deref(), Some("dns-01"));
	let labels = traefik_labels(&wildcard);
	assert!(
		labels.iter().all(|(k, _)| !k.contains(".tls.domains[")),
		"podgate has no equivalent of tls.domains"
	);
	assert_eq!(
		label(&labels, "traefik.http.routers.app-1-secure-dns5-wild.rule"),
		Some("Host(`*.example.com`)"),
		"podgate matches a wildcard with Host, and refuses the regular expression as a catch-all"
	);
	assert_eq!(
		label(&traefik_labels(&wildcard), "podgate.tls"),
		Some("acme")
	);

	let mut http01 = dns_podgate_spec(&[]);
	http01.routing.as_mut().unwrap().https_hosts = vec!["a.example.com".to_string()];
	assert_eq!(challenge(&http01), None);

	let mut path = dns_podgate_spec(&[]);
	path.routing.as_mut().unwrap().paths = vec![proto::PathRoute {
		host: "a.example.com".to_string(),
		prefix: "/api".to_string(),
		strip: false,
		provider: Some(5),
		upstream_host: None,
	}];
	assert_eq!(challenge(&path).as_deref(), Some("dns-01"));

	let mut traefik = dns_podgate_spec(&["*.example.com"]);
	traefik.ingress.proxy = proto::Proxy::Traefik;
	assert_eq!(challenge(&traefik), None);
}

#[test]
fn a_podgate_dns01_application_may_route_only_hosts_inside_the_zones_and_at_most_four() {
	assert_eq!(validate(&dns_podgate_spec(&["*.example.com"])), Ok(()));
	let mut s = dns_podgate_spec(&["*.example.com"]);
	s.routing.as_mut().unwrap().http_hosts = vec!["x.1-2-3-4.sslip.io".to_string()];
	assert_eq!(
		validate(&s),
		Ok(()),
		"the generated address is only claimed over HTTP"
	);
	s.routing.as_mut().unwrap().https_hosts = vec!["x.other.org".to_string()];
	let err = validate(&s).unwrap_err();
	assert!(
		err.contains("x.other.org") && err.contains("outside the zones"),
		"{err}"
	);

	let hosts = ["a", "b", "c", "d", "e"].map(|l| format!("{l}.example.com"));
	let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
	assert!(
		validate(&dns_podgate_spec(&hosts))
			.unwrap_err()
			.contains("at most 4")
	);
	assert_eq!(validate(&dns_podgate_spec(&hosts[..4])), Ok(()));

	let mut traefik = dns_podgate_spec(&["*.other.org"]);
	traefik.ingress.proxy = proto::Proxy::Traefik;
	assert_eq!(validate(&traefik), Ok(()));
}

#[test]
fn a_user_label_cannot_claim_a_host_from_podgate() {
	let mut s = spec();
	s.options.labels = vec![("podgate.host".to_string(), "evil.example.com".to_string())];
	assert_eq!(
		validate_options(&s),
		Err(r#"label "podgate.host" is reserved"#.to_string())
	);
}

#[test]
fn replica_retry_and_access_rules_share_one_middleware_chain() {
	let mut s = spec();
	s.replicas = Some(proto::Replicas {
		count: 2,
		max_surge: 1,
		max_unavailable: 0,
		sticky: false,
	});
	s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
		security_headers: true,
		..proto::AccessRules::default()
	});
	let labels = traefik_labels(&s);
	let chains: Vec<&String> = labels
		.iter()
		.filter(|(k, _)| k == "traefik.http.routers.app-1.middlewares")
		.map(|(_, v)| v)
		.collect();
	assert_eq!(chains, vec!["app-1-retry,app-1-headers"]);
}

fn edge_spec() -> DeploySpec {
	let mut s = spec();
	s.ingress.private = Some(proto::PrivateEntry {
		host_ip: "10.0.0.7".to_string(),
		port: 8480,
	});
	s.routing.as_mut().unwrap().edge_hosts = vec![
		"shop.example.com".to_string(),
		"*.shop.example.com".to_string(),
	];
	s
}

#[test]
fn every_router_of_a_logging_application_logs_and_no_router_of_another() {
	let logged = |spec: &DeploySpec| {
		traefik_labels(spec)
			.into_iter()
			.filter(|(k, _)| k.contains(".observability."))
			.collect::<Vec<_>>()
	};
	let mut s = spec();
	s.ingress.private = Some(proto::PrivateEntry {
		host_ip: "10.0.0.2".to_string(),
		port: 8480,
	});
	let routing = s.routing.as_mut().unwrap();
	routing.https_hosts = vec!["x.example.com".to_string()];
	routing.edge_hosts = vec!["x.example.com".to_string()];
	assert_eq!(logged(&s), []);
	s.routing.as_mut().unwrap().request_log = true;
	let on = |router: &str| {
		(
			format!("traefik.http.routers.{router}.observability.accesslogs"),
			"true".to_string(),
		)
	};
	let mut got = logged(&s);
	got.sort();
	assert_eq!(got, [on("app-1-edge"), on("app-1-secure"), on("app-1")]);
	s.ingress.proxy = proto::Proxy::Podgate;
	assert_eq!(logged(&s), []);
}

#[test]
fn edge_hosts_get_private_routers_without_tls_and_the_plain_router_stays() {
	let labels = traefik_labels(&edge_spec());
	let get = |k: &str| label(&labels, &format!("traefik.http.routers.app-1-edge{k}"));
	assert_eq!(get(".rule"), Some("Host(`shop.example.com`)"));
	assert_eq!(get(".entrypoints"), Some("private"));
	assert_eq!(get(".service"), Some("app-1"));
	assert_eq!(get(".tls"), None);
	assert_eq!(get(".tls.certresolver"), None);
	assert_eq!(get(".middlewares"), None, "one container, no retries");
	assert_eq!(
		get("-wild.rule"),
		Some("HostRegexp(`^[^.]+\\.shop\\.example\\.com$`)")
	);
	assert_eq!(get("-wild.priority"), Some("1"));
	assert_eq!(get("-wild.entrypoints"), Some("private"));
	assert_eq!(
		label(&labels, "traefik.http.routers.app-1.rule"),
		Some("Host(`x.example.com`)")
	);
	assert_eq!(
		label(
			&labels,
			"traefik.http.services.app-1.loadbalancer.server.port"
		),
		Some("8080")
	);
}

#[test]
fn replicas_retry_on_the_private_routers_with_or_without_a_plain_one() {
	for plain in [true, false] {
		let mut s = edge_spec();
		s.replicas = Some(proto::Replicas {
			count: 2,
			max_surge: 1,
			max_unavailable: 0,
			sticky: false,
		});
		if !plain {
			s.routing.as_mut().unwrap().http_hosts.clear();
		}
		let labels = traefik_labels(&s);
		for router in ["app-1-edge", "app-1-edge-wild"] {
			assert_eq!(
				label(
					&labels,
					&format!("traefik.http.routers.{router}.middlewares")
				),
				Some("app-1-retry"),
				"{router} plain={plain}"
			);
		}
		assert_eq!(
			label(
				&labels,
				"traefik.http.middlewares.app-1-retry.retry.attempts"
			),
			Some("3")
		);
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1.middlewares").is_some(),
			plain
		);
	}
}

#[test]
fn the_private_routers_skip_access_rules_and_redirects_which_the_edge_applies() {
	let mut s = edge_spec();
	let routing = s.routing.as_mut().unwrap();
	routing.https_hosts = vec!["shop.example.com".to_string()];
	routing.access = Some(proto::AccessRules {
		security_headers: true,
		redirect_https: true,
		..proto::AccessRules::default()
	});
	let labels = traefik_labels(&s);
	let options: Vec<&str> = labels
		.iter()
		.filter_map(|(k, _)| k.strip_prefix("traefik.http.routers.app-1-edge"))
		.collect();
	assert!(
		options.iter().all(|k| matches!(
			k.rsplit('.').next(),
			Some("rule" | "entrypoints" | "service" | "priority")
		)),
		"{options:?}"
	);
	assert_eq!(
		label(&labels, "traefik.http.routers.app-1-secure.middlewares"),
		Some("app-1-headers")
	);
}

#[test]
fn validate_refuses_edge_hosts_without_a_private_entrypoint_or_with_a_bad_name() {
	assert!(validate(&edge_spec()).is_ok());
	let mut s = edge_spec();
	s.ingress.private = None;
	assert!(validate(&s).unwrap_err().contains("private entrypoint"));
	let mut s = edge_spec();
	s.ingress.proxy = proto::Proxy::Podgate;
	assert!(validate(&s).unwrap_err().contains("Traefik"));
	for host in ["a`b.example.com", "a b.example.com", "*", "a..b", ""] {
		let mut s = edge_spec();
		s.routing.as_mut().unwrap().edge_hosts = vec![host.to_string()];
		assert!(
			validate(&s).unwrap_err().contains("invalid edge host"),
			"{host:?}"
		);
	}
	let mut s = edge_spec();
	s.ingress.private.as_mut().unwrap().port = 443;
	assert!(validate(&s).unwrap_err().contains("private port"));
}

fn tunnel_spec() -> DeploySpec {
	let mut s = spec();
	let routing = s.routing.as_mut().unwrap();
	routing.https_hosts = vec!["shop.example.com".to_string()];
	routing.tunnel_hosts = vec!["tunnel.example.com".to_string()];
	routing.access = Some(proto::AccessRules {
		security_headers: true,
		redirect_https: true,
		..proto::AccessRules::default()
	});
	s
}

#[test]
fn a_tunnel_host_is_a_router_on_the_tunnel_entrypoint_with_no_tls_and_no_redirect() {
	let labels = traefik_labels(&tunnel_spec());
	let tunnel = |k: &str| label(&labels, &format!("traefik.http.routers.app-1-tunnel{k}"));
	assert_eq!(tunnel(".rule"), Some("Host(`tunnel.example.com`)"));
	assert_eq!(tunnel(".entrypoints"), Some("tunnel"));
	assert_eq!(tunnel(".service"), Some("app-1"));
	for tls in [".tls", ".tls.certresolver"] {
		assert_eq!(tunnel(tls), None, "Cloudflare serves https: {tls}");
	}
	assert_eq!(
		tunnel(".middlewares"),
		Some("app-1-headers"),
		"the access rules still apply"
	);
	let redirect = label(&labels, "traefik.http.routers.app-1-redirect-https.rule").unwrap();
	assert!(
		redirect.contains("shop.example.com") && !redirect.contains("tunnel.example.com"),
		"{redirect}"
	);
	assert_eq!(
		label(&labels, "traefik.http.routers.app-1-secure.rule"),
		Some("Host(`shop.example.com`)"),
		"no certificate is ordered for the tunnel host"
	);
}

#[test]
fn validate_refuses_tunnel_hosts_on_podgate_or_with_a_bad_name() {
	assert!(validate(&tunnel_spec()).is_ok());
	let mut s = tunnel_spec();
	s.ingress.proxy = proto::Proxy::Podgate;
	assert!(validate(&s).unwrap_err().contains("Traefik"));
	for host in ["a`b.example.com", "a b.example.com", "*.example.com", ""] {
		let mut s = tunnel_spec();
		s.routing.as_mut().unwrap().tunnel_hosts = vec![host.to_string()];
		assert!(
			validate(&s).unwrap_err().contains("invalid tunnel host"),
			"{host:?}"
		);
	}
}

fn nvidia_cdi() -> Cdi {
	Cdi {
		available: true,
		devices: vec!["nvidia.com/gpu".to_string()],
	}
}

#[test]
fn gpu_support_checks() {
	let nvidia = GpuRequest {
		vendor: GpuVendor::Nvidia,
		devices: proto::GpuDevices::All,
	};
	let amd = GpuRequest {
		vendor: GpuVendor::Amd,
		devices: proto::GpuDevices::All,
	};
	assert!(check_gpu_support(&nvidia, &nvidia_cdi(), false).is_ok());
	let err = check_gpu_support(&nvidia, &Cdi::default(), true).unwrap_err();
	assert!(err.contains("no CDI GPU spec on this server"), "{err}");
	assert!(err.contains("docs/spikes/gpu-cdi.md"));
	// An AMD CDI spec does not help NVIDIA.
	let amd_cdi = Cdi {
		available: true,
		devices: vec!["amd.com/gpu".to_string()],
	};
	assert!(check_gpu_support(&nvidia, &amd_cdi, true).is_err());
	assert!(check_gpu_support(&amd, &Cdi::default(), true).is_ok());
	assert!(check_gpu_support(&amd, &nvidia_cdi(), false).is_err());
}

#[test]
fn gpu_request_reaches_the_container_spec_and_is_validated() {
	let mut with_gpu = spec();
	with_gpu.gpus = Some(GpuRequest {
		vendor: GpuVendor::Nvidia,
		devices: proto::GpuDevices::Count(2),
	});
	assert!(validate(&with_gpu).is_ok());
	assert_eq!(
		container_spec(&with_gpu, "img", "c", &[]).gpus,
		with_gpu.gpus,
	);
	assert!(container_spec(&spec(), "img", "c", &[]).gpus.is_none());

	with_gpu.gpus = Some(GpuRequest {
		vendor: GpuVendor::Nvidia,
		devices: proto::GpuDevices::Count(0),
	});
	assert!(validate(&with_gpu).is_err());
}

#[test]
fn validate_rejects_bad_specs() {
	assert!(validate(&spec()).is_ok());

	let mut bad = spec();
	bad.service = "App_1".to_string();
	assert!(validate(&bad).is_err());

	let mut bad = spec();
	bad.container_port = None;
	assert!(validate(&bad).is_err());

	let mut bad = spec();
	bad.volumes = vec![proto::VolumeMount {
		name: "data".to_string(),
		path: "/data:ro".to_string(),
		read_only: false,
		source: proto::VolumeSource::default(),
	}];
	assert!(validate(&bad).is_err());
}

fn attach(name: &str, aliases: &[&str]) -> proto::NetworkAttach {
	proto::NetworkAttach {
		name: name.to_string(),
		aliases: aliases.iter().map(|a| (*a).to_string()).collect(),
		internal: false,
	}
}

#[test]
fn a_container_lives_on_its_environment_network_not_podkit() {
	let mut s = spec();
	s.attach = vec![
		attach("podkit-env-A", &["db"]),
		attach("podkit-net-3", &["pg"]),
	];
	let c = container_spec(&s, "alpine:3", "podkit-app-1-9", &[]);
	assert_eq!(c.network, "podkit-env-A");
	assert_eq!(c.aliases, ["db"]);
	assert_eq!(
		c.extra_networks,
		[("podkit-net-3".to_string(), vec!["pg".to_string()])]
	);
	let all: Vec<&str> = std::iter::once(c.network.as_str())
		.chain(c.extra_networks.iter().map(|(n, _)| n.as_str()))
		.collect();
	assert!(!all.contains(&"podkit"));
	assert!(!all.contains(&"podkit-env-B"));
}

#[test]
fn routed_containers_name_the_network_traefik_reaches_them_on() {
	let mut s = spec();
	s.attach = vec![attach("podkit-env-A", &[])];
	let c = container_spec(&s, "alpine:3", "n", &[]);
	assert!(c.labels.contains(&(
		"traefik.docker.network".to_string(),
		"podkit-env-A".to_string()
	)));
	// Without an environment network (older servers) it is the shared one.
	let legacy = container_spec(&spec(), "alpine:3", "n", &[]);
	assert!(
		legacy
			.labels
			.contains(&("traefik.docker.network".to_string(), "podkit".to_string()))
	);
	// No routing, no label.
	s.routing = None;
	assert!(
		container_spec(&s, "alpine:3", "n", &[])
			.labels
			.iter()
			.all(|(k, _)| k != "traefik.docker.network")
	);
}

#[test]
fn a_linked_stack_service_also_joins_the_environment_network() {
	let mut s = stack_spec();
	s.attach = vec![attach("podkit-env-A", &["stack-db"])];
	let c = container_spec(&s, "postgres:17", "n", &[]);
	assert_eq!(c.network, "podkit-stack-7");
	assert_eq!(
		c.extra_networks,
		[("podkit-env-A".to_string(), vec!["stack-db".to_string()])]
	);
}

#[test]
fn attached_networks_are_validated() {
	let bad = |network: &str| {
		let mut s = spec();
		s.attach = vec![attach(network, &[])];
		validate_options(&s).is_err()
	};
	for name in ["podkit", "host", "bridge", "a/b", ""] {
		assert!(bad(name), "{name}");
	}
	assert!(!bad("podkit-env-1"));
	assert!(!bad("imported_net"));
	let mut s = spec();
	s.attach = vec![attach("podkit-env-1", &["bad alias"])];
	assert!(validate_options(&s).is_err());
}

#[test]
fn an_mcp_bridge_replaces_the_entrypoint_and_mounts_the_agent() {
	let mut s = spec();
	s.options.mcp_bridge = Some(proto::McpBridge {
		port: 8080,
		path: "/mcp".to_string(),
		command: vec!["node".to_string(), "server.js".to_string()],
	});
	assert!(validate(&s).is_ok());
	let c = container_spec(&s, "img", "n", &[]);
	let entrypoint = c.entrypoint.unwrap();
	assert_eq!(
		entrypoint,
		[
			"/podkit-agent",
			"--mcp-bridge",
			"--listen=0.0.0.0:8080",
			"--path=/mcp",
			"--",
			"node",
			"server.js"
		]
	);
	assert!(c.command.is_none());
	assert!(c.binds.iter().any(|b| b.ends_with(":/podkit-agent:ro")));

	let mut bad = s.clone();
	bad.entrypoint = Some(vec!["x".to_string()]);
	assert!(validate(&bad).is_err(), "the bridge owns the entrypoint");
	for edit in [
		(|b: &mut proto::McpBridge| b.port = 0) as fn(&mut proto::McpBridge),
		|b| b.path = "mcp".to_string(),
		|b| b.path = "/a b".to_string(),
	] {
		let mut bad = s.clone();
		edit(bad.options.mcp_bridge.as_mut().unwrap());
		assert!(validate(&bad).is_err());
	}
}

#[test]
fn container_spec_carries_routing_and_volumes() {
	let mut s = spec();
	s.volumes = vec![proto::VolumeMount {
		name: "data".to_string(),
		path: "/var/lib/data".to_string(),
		read_only: false,
		source: proto::VolumeSource::default(),
	}];
	let c = container_spec(&s, "alpine:3", "podkit-app-1-9", &[]);
	assert_eq!(c.binds, ["data:/var/lib/data"]);
	assert_eq!(c.network, "podkit");
	assert!(
		c.labels
			.contains(&("podkit.service".to_string(), "app-1".to_string()))
	);
	assert!(
		c.labels
			.iter()
			.any(|(k, _)| k == "traefik.http.routers.app-1.rule")
	);
}

#[test]
fn container_spec_attaches_access_middlewares_and_validate_refuses_bad_rules() {
	let mut s = spec();
	s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
		allow: vec!["10.0.0.0/8".to_string()],
		basic_auth: vec!["ann:$2y$10$abcdefghij".to_string()],
		security_headers: true,
		..Default::default()
	});
	assert!(validate(&s).is_ok());
	let c = container_spec(&s, "alpine:3", "podkit-app-1-9", &[]);
	assert!(c.labels.contains(&(
		"traefik.http.routers.app-1.middlewares".to_string(),
		"app-1-allow,app-1-auth,app-1-headers".to_string()
	)));
	for edit in [
		(|a: &mut proto::AccessRules| a.allow = vec!["nope".to_string()]) as fn(&mut _),
		|a| a.basic_auth = vec!["ann:plain".to_string()],
		|a| a.basic_auth = vec!["a,b:$2y$x".to_string()],
		|a| a.rate_average = Some(0),
	] {
		let mut bad = s.clone();
		edit(bad.routing.as_mut().unwrap().access.as_mut().unwrap());
		assert!(validate(&bad).is_err());
	}
}

fn label<'a>(labels: &'a [(String, String)], key: &str) -> Option<&'a str> {
	labels
		.iter()
		.find(|(k, _)| k == key)
		.map(|(_, v)| v.as_str())
}

#[test]
fn redirects_turn_into_regex_scheme_and_www_middlewares_and_routers() {
	let mut s = spec();
	let routing = s.routing.as_mut().unwrap();
	routing.https_hosts = vec![
		"example.com".to_string(),
		"www.shop.example.com".to_string(),
	];
	routing.https_port = Some(8443);
	routing.www = vec![
		proto::WwwRedirect {
			from: "www.example.com".to_string(),
			to: "example.com".to_string(),
		},
		proto::WwwRedirect {
			from: "shop.example.com".to_string(),
			to: "www.shop.example.com".to_string(),
		},
	];
	routing.access = Some(proto::AccessRules {
		redirect_https: true,
		redirect_www: true,
		redirect_permanent: true,
		redirect_rules: vec![proto::RegexRedirect {
			regex: "^https://example.com/old/(.*)".to_string(),
			replacement: "https://example.com/new/${1}".to_string(),
		}],
		..Default::default()
	});
	assert!(validate(&s).is_ok());
	let labels = traefik_labels(&s);
	let key = |k: &str| label(&labels, &format!("traefik.http.{k}"));
	// A regex redirect runs first on every router that serves the application.
	assert_eq!(
		key("middlewares.app-1-redir0.redirectregex.regex"),
		Some("^https://example.com/old/(.*)")
	);
	assert_eq!(
		key("middlewares.app-1-redir0.redirectregex.permanent"),
		Some("true")
	);
	assert_eq!(key("routers.app-1.middlewares"), Some("app-1-redir0"));
	assert_eq!(
		key("routers.app-1-secure.middlewares"),
		Some("app-1-redir0")
	);
	// HTTP goes to HTTPS on the port the ingress listens on, for the hosts and their
	// counterparts.
	assert_eq!(key("routers.app-1-redirect-https.entrypoints"), Some("web"));
	assert_eq!(
		key("routers.app-1-redirect-https.rule"),
		Some(
			"Host(`example.com`) || Host(`www.shop.example.com`) || Host(`www.example.com`) || Host(`shop.example.com`)"
		)
	);
	assert_eq!(
		key("middlewares.app-1-https.redirectscheme.scheme"),
		Some("https")
	);
	assert_eq!(
		key("middlewares.app-1-https.redirectscheme.port"),
		Some("8443")
	);
	// The other spelling of each host is a router that sends to the host.
	assert_eq!(
		key("routers.app-1-secure-alt0.rule"),
		Some("Host(`www.example.com`)")
	);
	assert_eq!(
		key("routers.app-1-secure-alt0.tls.certresolver"),
		Some("le")
	);
	assert_eq!(
		key("middlewares.app-1-alt0.redirectregex.replacement"),
		Some("https://example.com:8443${1}")
	);
	assert_eq!(
		key("routers.app-1-secure-alt1.rule"),
		Some("Host(`shop.example.com`)")
	);
	assert_eq!(
		key("middlewares.app-1-alt1.redirectregex.replacement"),
		Some("https://www.shop.example.com:8443${1}")
	);
	// Without the switches there is none of it, and a temporary redirect says so.
	let routing = s.routing.as_mut().unwrap();
	let access = routing.access.as_mut().unwrap();
	access.redirect_https = false;
	access.redirect_www = false;
	access.redirect_permanent = false;
	let labels = traefik_labels(&s);
	assert!(
		!labels
			.iter()
			.any(|(k, _)| k.contains("-alt") || k.contains("redirect-https"))
	);
	assert_eq!(
		label(
			&labels,
			"traefik.http.middlewares.app-1-redir0.redirectregex.permanent"
		),
		Some("false")
	);
}

#[test]
fn validate_refuses_a_www_name_that_is_not_the_other_spelling_of_a_custom_domain() {
	let www = |from: &str, to: &str| {
		let mut s = spec();
		let routing = s.routing.as_mut().unwrap();
		routing.https_hosts = vec!["example.com".to_string(), "www.other.com".to_string()];
		routing.www = vec![proto::WwwRedirect {
			from: from.to_string(),
			to: to.to_string(),
		}];
		validate(&s)
	};
	assert!(www("www.example.com", "example.com").is_ok());
	assert!(www("other.com", "www.other.com").is_ok());
	// Somebody else's name, a name that is not its spelling, a destination that is not a
	// custom domain, a name the service already serves, and a wildcard.
	assert!(www("victim.example.org", "example.com").is_err());
	assert!(www("www.example.com", "other.org").is_err());
	assert!(www("www.example.com", "x.example.com").is_err());
	assert!(www("x.example.com", "x.example.com").is_err());
	assert!(www("*.example.com", "example.com").is_err());
}

#[test]
fn custom_headers_are_one_middleware_after_the_security_headers() {
	let mut s = spec();
	s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
		security_headers: true,
		request_headers: [("X-Forwarded-Team".to_string(), "blue".to_string())].into(),
		response_headers: [
			("X-Robots-Tag".to_string(), "noindex".to_string()),
			("Server".to_string(), String::new()),
		]
		.into(),
		..Default::default()
	});
	assert!(validate(&s).is_ok());
	let labels = traefik_labels(&s);
	let key = |k: &str| {
		label(
			&labels,
			&format!("traefik.http.middlewares.app-1-custom.headers.{k}"),
		)
	};
	assert_eq!(key("customrequestheaders.X-Forwarded-Team"), Some("blue"));
	assert_eq!(key("customresponseheaders.X-Robots-Tag"), Some("noindex"));
	assert_eq!(
		key("customresponseheaders.Server"),
		Some(""),
		"an empty value removes it"
	);
	assert_eq!(
		label(&labels, "traefik.http.routers.app-1.middlewares"),
		Some("app-1-headers,app-1-custom")
	);
}

#[test]
fn raw_labels_are_added_last_and_the_rules_that_break_out_are_refused() {
	let mut s = spec();
	s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
			security_headers: true,
			raw_labels: vec![
				"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist=https://a.example.com".to_string(),
				"traefik.http.routers.app-1.middlewares=app-1-raw-cors".to_string(),
			],
			..Default::default()
		});
	assert!(validate(&s).is_ok());
	let labels = traefik_labels(&s);
	assert_eq!(
		label(
			&labels,
			"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist"
		),
		Some("https://a.example.com")
	);
	assert_eq!(
		label(&labels, "traefik.http.routers.app-1.middlewares"),
		Some("app-1-headers,app-1-raw-cors"),
		"joins the chain, after the other middlewares"
	);
	// A router the deploy does not write, here the HTTPS one of a host the service lacks.
	let mut unwritten = s.clone();
	unwritten
		.routing
		.as_mut()
		.unwrap()
		.access
		.as_mut()
		.unwrap()
		.raw_labels
		.push("traefik.http.routers.app-1-secure.middlewares=app-1-raw-cors".to_string());
	assert!(
		validate(&unwritten).is_err(),
		"no https_hosts, so no app-1-secure router"
	);
	for bad in [
		"traefik.http.routers.app-2.middlewares=app-1-raw-cors",
		"traefik.http.routers.app-1.rule=Host(`other.example.com`)",
		"traefik.http.services.app-1.loadbalancer.server.url=http://10.0.0.1",
		"traefik.http.middlewares.app-2-raw-x.headers.frameDeny=true",
	] {
		let mut worse = s.clone();
		worse
			.routing
			.as_mut()
			.unwrap()
			.access
			.as_mut()
			.unwrap()
			.raw_labels
			.push(bad.to_string());
		assert!(validate(&worse).is_err(), "{bad}");
	}
}

#[test]
fn validate_refuses_bad_redirects_and_headers() {
	let base = {
		let mut s = spec();
		s.routing.as_mut().unwrap().access = Some(proto::AccessRules::default());
		s
	};
	let edits: [fn(&mut proto::AccessRules); 6] = [
		|a| {
			a.redirect_rules = vec![proto::RegexRedirect {
				regex: "(".into(),
				replacement: "x".into(),
			}];
		},
		|a| {
			a.redirect_rules = vec![proto::RegexRedirect {
				regex: "a".into(),
				replacement: String::new(),
			}];
		},
		|a| {
			a.redirect_rules = (0..11)
				.map(|i| proto::RegexRedirect {
					regex: format!("^{i}"),
					replacement: "x".into(),
				})
				.collect();
		},
		|a| {
			a.request_headers = [("Host".to_string(), "x".to_string())].into();
		},
		|a| {
			a.response_headers = [("X.A".to_string(), "x".to_string())].into();
		},
		|a| {
			a.response_headers = (0..21)
				.map(|i| (format!("X-{i}"), "v".to_string()))
				.collect();
		},
	];
	for edit in edits {
		let mut bad = base.clone();
		edit(bad.routing.as_mut().unwrap().access.as_mut().unwrap());
		assert!(validate(&bad).is_err());
	}
}

fn image(id: &str, tag: &str) -> ImageSummary {
	ImageSummary {
		id: id.to_string(),
		repo_tags: vec![tag.to_string()],
		..Default::default()
	}
}

#[test]
fn prune_keeps_newest_three_and_used() {
	let images: Vec<ImageSummary> = (1..=6)
		.map(|n| {
			image(
				&format!("sha256:{n}"),
				&format!("docker.io/library/podkit-app-1:{n}"),
			)
		})
		.collect();
	let used = HashSet::from(["5".to_string()]);
	assert_eq!(
		prune_candidates(&images, &used, "app-1"),
		[
			"docker.io/library/podkit-app-1:4",
			"docker.io/library/podkit-app-1:6"
		]
	);
}

/// An application that routes `/{prefix}` of `shop.example.com`, and the whole host when
/// `root`, with HTTP sent to HTTPS.
fn shared_host_spec(id: u8, prefix: &str, root: bool, proxy: proto::Proxy) -> DeploySpec {
	let mut s = spec();
	s.service = format!("app-{id}");
	s.ingress.proxy = proxy;
	s.ingress.acme_email = Some("a@example.com".to_string());
	let routing = s.routing.as_mut().unwrap();
	routing.http_hosts.clear();
	if root {
		routing.https_hosts = vec!["shop.example.com".to_string()];
	}
	routing.paths = vec![proto::PathRoute {
		host: "shop.example.com".to_string(),
		prefix: prefix.to_string(),
		strip: false,
		provider: None,
		upstream_host: None,
	}];
	routing.access = Some(proto::AccessRules {
		redirect_https: true,
		..proto::AccessRules::default()
	});
	s
}

#[test]
fn applications_sharing_a_host_by_path_have_no_redirect_router_in_common_on_either_proxy() {
	for proxy in [proto::Proxy::Traefik, proto::Proxy::Podgate] {
		let mut web_rules: Vec<String> = Vec::new();
		for s in [
			shared_host_spec(1, "/a", false, proxy),
			shared_host_spec(2, "/b", false, proxy),
			shared_host_spec(3, "/c", true, proxy),
		] {
			assert!(validate(&s).is_ok());
			for (k, v) in traefik_labels(&s) {
				if k.starts_with("traefik.http.routers.")
					&& k.rsplit('.').next() == Some("rule")
					&& k.contains("-redirect-")
				{
					web_rules.push(v);
				}
			}
		}
		assert_eq!(
			web_rules,
			[
				"Host(`shop.example.com`) && (Path(`/a`) || PathPrefix(`/a/`))",
				"Host(`shop.example.com`) && (Path(`/b`) || PathPrefix(`/b/`))",
				"Host(`shop.example.com`)",
				"Host(`shop.example.com`) && (Path(`/c`) || PathPrefix(`/c/`))",
			],
			"{proxy:?}: every path has its own redirect router and the root of the host one, once"
		);
	}
}

#[test]
fn a_path_route_runs_the_retry_and_access_middlewares_before_stripping_the_prefix() {
	let mut s = spec();
	s.replicas = Some(proto::Replicas {
		count: 2,
		max_surge: 1,
		max_unavailable: 0,
		sticky: false,
	});
	s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
		security_headers: true,
		..proto::AccessRules::default()
	});
	s.routing.as_mut().unwrap().paths = vec![proto::PathRoute {
		host: "shop.example.com".to_string(),
		prefix: "/api".to_string(),
		strip: true,
		provider: None,
		upstream_host: None,
	}];
	let labels = traefik_labels(&s);
	let chain: Vec<&str> = labels
		.iter()
		.filter(|(k, _)| k == "traefik.http.routers.app-1-secure-path0.middlewares")
		.map(|(_, v)| v.as_str())
		.collect();
	assert_eq!(
		chain,
		["app-1-retry,app-1-headers,app-1-secure-path0-strip"],
		"one label, strip last"
	);
}

#[test]
fn replicas_every_copy_carries_the_same_routing_labels() {
	let mut s = spec();
	s.replicas = Some(proto::Replicas {
		count: 3,
		max_surge: 1,
		max_unavailable: 0,
		sticky: false,
	});
	assert!(validate(&s).is_ok());
	let labels = |name: &str| container_spec(&s, "img", name, &[]).labels;
	// One Traefik service, so the containers are its servers and are balanced round
	// robin; their names differ.
	assert_eq!(labels("podkit-app-1-9"), labels("podkit-app-1-9-r2"));
	assert!(labels("c").contains(&(
		"traefik.http.services.app-1.loadbalancer.server.port".to_string(),
		"8080".to_string()
	)));
	assert!(
		!labels("c")
			.iter()
			.any(|(k, _)| k.contains("loadbalancer.sticky"))
	);
	// A request that reaches a dead replica is retried on another one.
	let get = |key: &str| {
		labels("c")
			.into_iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v)
	};
	assert_eq!(
		get("traefik.http.routers.app-1.middlewares").as_deref(),
		Some("app-1-retry")
	);
	assert!(get("traefik.http.middlewares.app-1-retry.retry.attempts").is_some());
	// A single container has no other replica to retry on, and keeps its labels as they were.
	s.replicas = None;
	assert!(
		!container_spec(&s, "img", "c", &[])
			.labels
			.iter()
			.any(|(k, _)| k.contains("retry"))
	);
}

#[test]
fn replicas_sticky_sessions_add_the_cookie_labels() {
	let mut s = spec();
	s.replicas = Some(proto::Replicas {
		count: 2,
		max_surge: 1,
		max_unavailable: 0,
		sticky: true,
	});
	let labels = container_spec(&s, "img", "c", &[]).labels;
	let get = |key: &str| {
		labels
			.iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	};
	let base = "traefik.http.services.app-1.loadbalancer.sticky.cookie";
	assert_eq!(get(&format!("{base}.name")), Some("podkit-app-1"));
	assert_eq!(get(&format!("{base}.httponly")), Some("true"));
	assert_eq!(get(&format!("{base}.samesite")), Some("lax"));
	// A service off the ingress has no cookie to set.
	s.routing = None;
	assert!(validate(&s).is_err());
}

#[test]
fn replicas_out_of_range_are_refused_before_anything_starts() {
	let mut s = spec();
	s.replicas = Some(proto::Replicas {
		count: 11,
		max_surge: 1,
		max_unavailable: 0,
		sticky: false,
	});
	assert!(validate(&s).is_err());
}

fn gate() -> proto::HealthGate {
	proto::HealthGate {
		check: proto::HealthCheck::Http {
			path: "/up".to_string(),
			status: 200,
			port: 8080,
		},
		interval_ms: 2000,
		timeout_ms: 1000,
		retries: 2,
		start_period_ms: 0,
		gate_timeout_s: 30,
		drain_s: 7,
	}
}

#[test]
fn health_gate_becomes_a_podman_healthcheck_on_the_container() {
	let mut gated = spec();
	gated.health = Some(gate());
	assert!(validate(&gated).is_ok());
	let container = container_spec(&gated, "img", "c", &[]);
	let check = container.options.healthcheck.expect("healthcheck");
	assert_eq!(check.test[1], crate::health::PROBE_PATH);
	assert_eq!(check.interval_ms, Some(2000));
	assert_eq!(check.retries, Some(2));
	// Without a gate the container has no check of its own.
	assert!(
		container_spec(&spec(), "img", "c", &[])
			.options
			.healthcheck
			.is_none()
	);
	// A gate that cannot run is refused before anything is started.
	gated.health.as_mut().unwrap().gate_timeout_s = 0;
	assert!(validate(&gated).is_err());
}

#[test]
fn health_gate_old_container_stays_until_the_new_one_took_over() {
	// Rolling: the old container is kept, so a failed gate leaves it serving.
	assert!(!retires_first(
		Strategy::Rolling,
		"podkit-app-1-8",
		"podkit-app-1-9"
	));
	// Recreate frees the volume first; a leftover with the same name always goes.
	assert!(retires_first(
		Strategy::Recreate,
		"podkit-app-1-8",
		"podkit-app-1-9"
	));
	assert!(retires_first(
		Strategy::Rolling,
		"podkit-app-1-9",
		"podkit-app-1-9"
	));
}

#[test]
fn auto_update_labels_the_container_for_podkit_and_not_for_podman() {
	let has = |s: &DeploySpec| {
		container_spec(s, "img", "n", &[])
			.labels
			.iter()
			.any(|(k, v)| k == AUTO_UPDATE_LABEL && v == "registry")
	};
	let mut s = spec();
	assert!(!has(&s));
	s.auto_update = true;
	assert!(has(&s));
	assert!(
		!container_spec(&s, "img", "n", &[])
			.labels
			.iter()
			.any(|(k, _)| k.starts_with("io.containers.autoupdate")),
		"podman's own auto-update must not act on podkit's containers"
	);
}

#[test]
fn health_gate_drain_comes_from_the_spec() {
	let mut gated = spec();
	assert_eq!(drain_delay(&gated), SWAP_DELAY);
	gated.health = Some(gate());
	assert_eq!(drain_delay(&gated), Duration::from_secs(7));
}

fn stack_spec() -> DeploySpec {
	let mut spec = spec();
	spec.service = "stack-7-db".to_string();
	spec.routing = None;
	spec.container_port = None;
	spec.network_aliases = Vec::new();
	spec.networks = vec!["podkit-stack-7".to_string()];
	spec.options.isolated = true;
	spec.options.net_aliases = vec!["db".to_string()];
	spec
}

#[test]
fn stack_isolated_container_lives_on_the_stack_network_only() {
	let c = container_spec(&stack_spec(), "postgres:17", "podkit-stack-7-db-1", &[]);
	assert_eq!(c.network, "podkit-stack-7");
	assert_eq!(c.aliases, ["db"]);
	assert!(c.extra_networks.is_empty());
}

#[test]
fn stack_routed_container_joins_podkit_first_and_then_the_stack_network() {
	let mut spec = stack_spec();
	spec.options.isolated = false;
	spec.network_aliases = vec!["podkit-stack-7-app".to_string()];
	spec.options.net_aliases = vec!["app".to_string()];
	let c = container_spec(&spec, "app:1", "podkit-stack-7-app-1", &[]);
	assert_eq!(c.network, "podkit");
	assert_eq!(
		c.aliases,
		["podkit-stack-7-app"],
		"unique on the shared network"
	);
	assert_eq!(
		c.extra_networks,
		[("podkit-stack-7".to_string(), vec!["app".to_string()])],
		"the compose name only resolves on the stack network"
	);
}

#[test]
fn stack_ports_keep_their_protocol_and_host_address() {
	let mut spec = stack_spec();
	spec.published_ports = vec![
		proto::PublishedPort::tcp(8080, 80),
		proto::PublishedPort {
			host: 5353,
			container: 53,
			protocol: proto::Protocol::Udp,
			host_ip: Some("127.0.0.1".to_string()),
		},
	];
	let c = container_spec(&spec, "x", "n", &[]);
	assert_eq!(c.published_ports, spec.published_ports);
}

#[test]
fn stack_file_mounts_are_bound_read_only_after_the_volumes() {
	let mut spec = stack_spec();
	spec.volumes = vec![proto::VolumeMount {
		name: "podkit-stack-7-data".to_string(),
		path: "/data".to_string(),
		read_only: false,
		source: proto::VolumeSource::default(),
	}];
	let files = vec!["/agent/stack-files/stack-7-db/ab-app.conf:/etc/app.conf:ro".to_string()];
	let c = container_spec(&spec, "x", "n", &files);
	assert_eq!(
		c.binds,
		[
			"podkit-stack-7-data:/data",
			"/agent/stack-files/stack-7-db/ab-app.conf:/etc/app.conf:ro"
		]
	);
}

#[test]
fn stack_options_are_validated() {
	assert!(validate(&stack_spec()).is_ok());
	let bad = |edit: fn(&mut DeploySpec)| {
		let mut spec = stack_spec();
		edit(&mut spec);
		validate(&spec).unwrap_err()
	};
	// Only stack networks may be joined: never `podkit` or the host's own.
	assert!(bad(|s| s.networks = vec!["podkit".into()]).contains("network"));
	assert!(bad(|s| s.networks = vec!["bridge".into()]).contains("network"));
	assert!(bad(|s| s.networks = vec!["podkit-stack-7/../x".into()]).contains("network"));
	assert!(bad(|s| s.networks.clear()).contains("isolated"));
	assert!(
		bad(|s| {
			s.routing = Some(proto::Routing {
				http_hosts: vec!["a.example.com".into()],
				https_hosts: vec![],
				dns_hosts: vec![],
				paths: vec![],
				www: vec![],
				https_port: None,
				access: None,
				edge_hosts: Vec::new(),
				tunnel_hosts: Vec::new(),
				request_log: false,
			});
			s.container_port = Some(80);
		})
		.contains("isolated")
	);
	assert!(bad(|s| s.options.net_aliases = vec!["bad alias".into()]).contains("alias"));
	for cap in ["SYS_ADMIN", "cap_sys_module", "ALL", "CAP_SYS_PTRACE"] {
		let mut spec = stack_spec();
		spec.options.cap_add = vec![cap.to_string()];
		assert!(
			validate(&spec).unwrap_err().contains("not allowed"),
			"{cap}"
		);
	}
	let mut spec = stack_spec();
	spec.options.cap_add = vec!["NET_BIND_SERVICE".to_string()];
	assert!(validate(&spec).is_ok());
	assert!(
		bad(|s| s.options.labels = vec![("traefik.enable".into(), "true".into())])
			.contains("reserved")
	);
	assert!(bad(|s| s.options.tmpfs = vec!["tmp".into()]).contains("tmpfs"));
	assert!(
		bad(|s| {
			s.options.files = vec![proto::FileMount {
				path: "etc/app.conf".into(),
				content: String::new(),
			}];
		})
		.contains("file mount")
	);
}

#[tokio::test]
async fn stack_files_are_written_under_the_data_dir_and_changes_get_a_new_name() {
	let dir = tempfile::tempdir().unwrap();
	let mut spec = stack_spec();
	spec.options.files = vec![proto::FileMount {
		path: "/etc/app/app.conf".to_string(),
		content: "listen 80;".to_string(),
	}];
	let first = write_files(dir.path(), &spec).await.unwrap();
	assert_eq!(first.len(), 1);
	let (host, rest) = first[0].split_once(':').unwrap();
	assert_eq!(rest, "/etc/app/app.conf:ro");
	assert!(
		host.starts_with(
			&dir.path()
				.join("stack-files/stack-7-db")
				.display()
				.to_string()
		)
	);
	assert_eq!(std::fs::read_to_string(host).unwrap(), "listen 80;");

	spec.options.files[0].content = "listen 8080;".to_string();
	let second = write_files(dir.path(), &spec).await.unwrap();
	assert_ne!(first, second, "a new bind for new content");
	assert_eq!(
		std::fs::read_to_string(second[0].split_once(':').unwrap().0).unwrap(),
		"listen 8080;"
	);
	assert!(
		write_files(dir.path(), &stack_spec())
			.await
			.unwrap()
			.is_empty()
	);
}
