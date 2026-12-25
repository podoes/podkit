use super::*;

#[test]
fn proxy_parses_either_name_and_refuses_the_rest() {
	assert_eq!("podgate".parse::<Proxy>(), Ok(Proxy::Podgate));
	assert_eq!(" Traefik ".parse::<Proxy>(), Ok(Proxy::Traefik));
	assert_eq!(
		"nginx".parse::<Proxy>(),
		Err(r#"invalid ingress proxy "nginx"; use traefik or podgate"#.to_string())
	);
}

#[test]
fn ingress_names_its_proxy_only_when_it_is_not_traefik() {
	let mut ingress = Ingress {
		http_port: 80,
		https_port: 443,
		acme_email: None,
		proxy: Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	let json = serde_json::to_value(&ingress).unwrap();
	assert_eq!(
		json,
		serde_json::json!({"http_port": 80, "https_port": 443, "acme_email": null})
	);
	ingress.proxy = Proxy::Podgate;
	assert_eq!(serde_json::to_value(&ingress).unwrap()["proxy"], "podgate");
	let old: Ingress = serde_json::from_str(
		r#"{"http_port":80,"https_port":443,"acme_email":null,"proxy":"podgate"}"#,
	)
	.unwrap();
	assert_eq!(old.proxy, Proxy::Podgate);
	let older: Ingress =
		serde_json::from_str(r#"{"http_port":80,"https_port":443,"acme_email":null}"#).unwrap();
	assert_eq!(older.proxy, Proxy::Traefik);
}

#[test]
fn table_count_reads_the_last_line() {
	assert_eq!(parse_table_count("12\n"), Ok(12));
	assert_eq!(parse_table_count("  0 \r\n\n"), Ok(0));
	// mongosh and mysql can print a notice before the answer.
	assert_eq!(parse_table_count("Warning: something\n7\n"), Ok(7));
}

#[test]
fn table_count_refuses_anything_else() {
	assert!(parse_table_count("").unwrap_err().contains("nothing"));
	assert!(parse_table_count("\n  \n").is_err());
	let err = parse_table_count("ERROR: relation does not exist").unwrap_err();
	assert!(err.contains("not a number"), "{err}");
	assert!(parse_table_count("-1").is_err());
	let long = "x".repeat(500);
	assert!(parse_table_count(&long).unwrap_err().len() < 200);
}

#[test]
fn every_engine_with_backups_can_be_drilled() {
	for engine in [Engine::Postgres, Engine::Mysql, Engine::Mongodb] {
		assert!(engine.dump_cmd().is_some());
		assert!(engine.count_cmd().is_some(), "{engine:?}");
		assert!(engine.ready_cmd().is_some(), "{engine:?}");
	}
	assert_eq!(Engine::Redis.count_cmd(), None);
	assert_eq!(Engine::Redis.ready_cmd(), None);
}

#[test]
fn the_source_count_only_reads() {
	let postgres = Engine::Postgres.count_cmd().unwrap();
	assert!(postgres.contains("default_transaction_read_only=on"));
	for engine in [Engine::Postgres, Engine::Mysql, Engine::Mongodb] {
		let cmd = engine.count_cmd().unwrap().to_ascii_lowercase();
		for write in ["insert", "update ", "delete", "drop", "create"] {
			assert!(!cmd.contains(write), "{engine:?} count mentions {write}");
		}
	}
}

#[test]
fn tables_counted_is_terminal_and_tagged() {
	let event = Event::TablesCounted { tables: 3 };
	assert!(event.is_terminal());
	assert_eq!(
		serde_json::to_string(&event).unwrap(),
		r#"{"type":"tables_counted","tables":3}"#
	);
}

const OLD_DEPLOY: &str = r#"{
		"service": "app-1", "instance_id": 3,
		"source": {"type": "image", "reference": "alpine:3", "pull": true},
		"env": [], "command": null, "container_port": null, "routing": null,
		"network_aliases": [], "volumes": [], "published_ports": [],
		"memory_bytes": null, "cpu_cores": null, "strategy": "rolling",
		"ingress": {"http_port": 80, "https_port": 443, "acme_email": null}
	}"#;

#[test]
fn health_from_an_older_agent_has_no_rootless() {
	let old: Health =
		serde_json::from_str(r#"{"version": "0.1.0", "podman_version": "5.4.0"}"#).unwrap();
	assert_eq!(old.rootless, None);
	assert!(old.runtimes.is_empty() && old.default_runtime.is_none());
	assert!(!serde_json::to_string(&old).unwrap().contains("rootless"));
	let new: Health = serde_json::from_str(
		r#"{"version": "0.2.0", "podman_version": "5.4.0", "rootless": true}"#,
	)
	.unwrap();
	assert_eq!(new.rootless, Some(true));
}

#[test]
fn image_source_without_auth_round_trips() {
	let spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
	let Source::Image { auth, .. } = &spec.source else {
		panic!("expected an image source");
	};
	assert_eq!(*auth, None);
	// `None` is not written, so older agents accept new payloads.
	assert!(!serde_json::to_string(&spec).unwrap().contains("auth"));
}

#[test]
fn image_source_with_auth_round_trips_and_redacts_debug() {
	let json = OLD_DEPLOY.replace(
		r#""pull": true}"#,
		r#""pull": true, "auth": {"username": "u", "password": "hunter2", "server": "ghcr.io"}}"#,
	);
	let spec: DeploySpec = serde_json::from_str(&json).unwrap();
	let want = RegistryAuth {
		username: "u".to_string(),
		password: "hunter2".to_string(),
		server: Some("ghcr.io".to_string()),
	};
	assert!(matches!(&spec.source, Source::Image { auth: Some(a), .. } if *a == want));
	let again: DeploySpec = serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
	assert!(matches!(again.source, Source::Image { auth: Some(a), .. } if a == want));
	assert!(!format!("{spec:?}").contains("hunter2"));
}

#[test]
fn deploy_spec_without_stack_fields_still_deserializes() {
	let spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
	assert!(spec.networks.is_empty());
	assert_eq!(spec.options, ContainerOptions::default());
	// Defaults are not written, so older agents accept apps' payloads.
	let json = serde_json::to_string(&spec).unwrap();
	assert!(
		!json.contains("networks") && !json.contains("options"),
		"{json}"
	);
}

#[test]
fn attach_is_absent_unless_set() {
	let mut spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
	assert!(spec.attach.is_empty());
	assert!(!serde_json::to_string(&spec).unwrap().contains("attach"));
	spec.attach = vec![NetworkAttach {
		name: "podkit-env-1".into(),
		aliases: vec!["db".into()],
		internal: false,
	}];
	let back: DeploySpec = serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
	assert_eq!(back.attach, spec.attach);
}

#[test]
fn health_gate_is_absent_unless_set_and_round_trips() {
	let mut spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
	assert!(spec.health.is_none());
	assert!(!serde_json::to_string(&spec).unwrap().contains("health"));
	spec.health = Some(HealthGate {
		check: HealthCheck::Http {
			path: "/up".into(),
			status: 200,
			port: 8080,
		},
		interval_ms: 5000,
		timeout_ms: 3000,
		retries: 3,
		start_period_ms: 10_000,
		gate_timeout_s: 90,
		drain_s: 5,
	});
	let json = serde_json::to_string(&spec).unwrap();
	assert!(json.contains(r#""check":{"type":"http","path":"/up","status":200,"port":8080}"#));
	let back: DeploySpec = serde_json::from_str(&json).unwrap();
	assert_eq!(back.health, spec.health);
	let command = HealthCheck::Command {
		command: "true".into(),
	};
	assert_eq!(
		serde_json::from_str::<HealthCheck>(&serde_json::to_string(&command).unwrap()).unwrap(),
		command
	);
}

#[test]
fn stack_options_round_trip() {
	let mut spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
	spec.networks = vec!["podkit-stack-1".into()];
	spec.options.isolated = true;
	spec.options.restart = Restart::Never;
	spec.options.healthcheck = Some(Healthcheck {
		test: vec!["CMD-SHELL".into(), "true".into()],
		interval_ms: Some(2000),
		timeout_ms: None,
		retries: Some(3),
		start_period_ms: None,
	});
	let back: DeploySpec = serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
	assert_eq!(back.networks, spec.networks);
	assert_eq!(back.options, spec.options);
}

#[test]
fn published_port_protocol_defaults_to_tcp() {
	let port: PublishedPort = serde_json::from_str(r#"{"host": 80, "container": 8080}"#).unwrap();
	assert_eq!(port.protocol, Protocol::Tcp);
	let udp = PublishedPort {
		protocol: Protocol::Udp,
		..port.clone()
	};
	assert!(serde_json::to_string(&udp).unwrap().contains("udp"));
	assert!(!serde_json::to_string(&port).unwrap().contains("protocol"));
}

#[test]
fn deploy_spec_without_gpus_still_deserializes() {
	let spec: DeploySpec = serde_json::from_str(OLD_DEPLOY).unwrap();
	assert_eq!(spec.gpus, None);
	// `None` is not written, so older agents accept new payloads without gpus.
	assert!(!serde_json::to_string(&spec).unwrap().contains("gpus"));
}

#[test]
fn gpu_request_wire_format() {
	let with = |gpus: &str| {
		let json = OLD_DEPLOY.replacen('{', &format!("{{\"gpus\": {gpus},"), 1);
		serde_json::from_str::<DeploySpec>(&json).unwrap().gpus
	};
	let want = |vendor, devices| Some(GpuRequest { vendor, devices });
	assert_eq!(
		with(r#"{"vendor": "nvidia", "devices": "all"}"#),
		want(GpuVendor::Nvidia, GpuDevices::All)
	);
	assert_eq!(
		with(r#"{"vendor": "nvidia", "devices": {"count": 2}}"#),
		want(GpuVendor::Nvidia, GpuDevices::Count(2))
	);
	assert_eq!(
		with(r#"{"vendor": "amd", "devices": {"ids": ["renderD128"]}}"#),
		want(GpuVendor::Amd, GpuDevices::Ids(vec!["renderD128".into()]))
	);
	assert_eq!(with("null"), None);
}

#[test]
fn a_build_request_from_an_older_control_plane_allows_private_git() {
	let old: BuildOptions = serde_json::from_str(r#"{"cache":true}"#).unwrap();
	assert_eq!(old.allow_private_git, None);
	assert!(old.private_git_allowed());
	for allowed in [true, false] {
		let sent = BuildOptions {
			allow_private_git: Some(allowed),
			..BuildOptions::default()
		};
		let back: BuildOptions =
			serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
		assert_eq!(back.private_git_allowed(), allowed);
	}
	let json = serde_json::to_string(&BuildOptions::default()).unwrap();
	assert!(!json.contains("allow_private_git"), "{json}");
}

#[test]
fn a_dns_test_report_from_a_newer_agent_is_read_and_never_passes() {
	let report: DnsTestReport = serde_json::from_str(
		r#"{"record":"_acme-challenge-podkit-test.example.com","value":"v","left_behind":false,
			"steps":[
				{"step":"publish","status":"ok","detail":"added"},
				{"step":"propagated","status":"ok","detail":"a step of a later agent"},
				{"step":"gone","status":"degraded","detail":"a status of a later agent"}]}"#,
	)
	.unwrap();
	let seen: Vec<_> = report.steps.iter().map(|s| (s.step, s.status)).collect();
	assert_eq!(
		seen,
		[
			(DnsTestStepKind::Publish, DnsTestStatus::Ok),
			(DnsTestStepKind::Unknown, DnsTestStatus::Ok),
			(DnsTestStepKind::Gone, DnsTestStatus::Unknown),
		]
	);
	assert!(!report.ok());
	let only_a_new_step: DnsTestReport = serde_json::from_str(
		r#"{"record":"r","value":"v","left_behind":false,
			"steps":[{"step":"propagated","status":"ok","detail":"d"}]}"#,
	)
	.unwrap();
	assert!(
		only_a_new_step.ok(),
		"a known status of an unknown step is still read as it says"
	);
}

#[test]
fn events_use_snake_case_type_tags() {
	let line = serde_json::to_string(&Event::Log {
		stream: Stream::Stderr,
		line: "x".into(),
	})
	.unwrap();
	assert_eq!(line, r#"{"type":"log","stream":"stderr","line":"x"}"#);
	let parsed: Event = serde_json::from_str(r#"{"type":"phase","phase":"health_check"}"#).unwrap();
	assert_eq!(
		parsed,
		Event::Phase {
			phase: Phase::HealthCheck
		}
	);
}

#[test]
fn the_agent_reports_these_features() {
	assert_eq!(
		FEATURES,
		[
			"commit-pin",
			"dump-age",
			"dns-providers",
			"dns-test",
			"build-modes",
			"lease",
			"tunnel",
			"podgate-events",
			"canary",
			"egress",
			"detached-proxy-switch",
			"volume-sources",
			"database-pooler",
			"database-data-view",
			"predeploy",
			"sandboxes",
			"sandbox-allowlist",
			"database-upgrade",
			"request-log",
			"log-teams",
			"project-bundle",
			"upload-build",
			"host-containers",
			"terminal-exec",
			"buckets",
		]
	);
}
