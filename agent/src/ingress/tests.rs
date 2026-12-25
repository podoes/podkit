use super::*;

fn ingress(http_port: u16) -> Ingress {
	Ingress {
		http_port,
		https_port: 443,
		acme_email: None,
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	}
}

fn rules() -> AccessRules {
	AccessRules {
		allow: vec!["10.0.0.0/8".to_string()],
		rate_average: Some(5),
		rate_burst: Some(10),
		basic_auth: vec!["ann:$2y$10$abc".to_string(), "bob:$2y$10$def".to_string()],
		security_headers: true,
		max_body_bytes: Some(1_048_576),
		..AccessRules::default()
	}
}

fn get<'a>(labels: &'a [(String, String)], key: &str) -> Option<&'a str> {
	labels
		.iter()
		.find(|(k, _)| k == key)
		.map(|(_, v)| v.as_str())
}

#[test]
fn access_labels_write_every_middleware_and_chain_them_in_order() {
	let labels = access_labels("app-7", &rules(), true, &["app-7-secure".to_owned()]).unwrap();
	let m = |k: &str| get(&labels, &format!("traefik.http.middlewares.app-7-{k}"));
	assert_eq!(m("allow.ipallowlist.sourcerange"), Some("10.0.0.0/8"));
	assert_eq!(m("rate.ratelimit.average"), Some("5"));
	assert_eq!(m("rate.ratelimit.burst"), Some("10"));
	assert_eq!(
		m("auth.basicauth.users"),
		Some("ann:$2y$10$abc,bob:$2y$10$def")
	);
	assert_eq!(m("body.buffering.maxrequestbodybytes"), Some("1048576"));
	assert_eq!(m("headers.headers.stsseconds"), Some("31536000"));
	assert_eq!(m("headers.headers.framedeny"), Some("true"));
	assert_eq!(m("headers.headers.contenttypenosniff"), Some("true"));
	assert_eq!(
		m("headers.headers.referrerpolicy"),
		Some("strict-origin-when-cross-origin")
	);
	let chain = "app-7-allow,app-7-rate,app-7-auth,app-7-body,app-7-headers";
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7.middlewares"),
		Some(chain)
	);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7-secure.middlewares"),
		Some(chain)
	);
}

#[test]
fn access_labels_only_attach_to_routers_that_exist() {
	let labels = access_labels("app-7", &rules(), true, &[]).unwrap();
	assert!(get(&labels, "traefik.http.routers.app-7.middlewares").is_some());
	assert!(get(&labels, "traefik.http.routers.app-7-secure.middlewares").is_none());
	let none = access_labels(
		"app-7",
		&AccessRules::default(),
		true,
		&["app-7-secure".to_owned()],
	)
	.unwrap();
	assert!(none.is_empty());
}

#[test]
fn access_labels_each_option_alone() {
	let only = |r: AccessRules| access_labels("s", &r, true, &[]).unwrap();
	let rate = only(AccessRules {
		rate_average: Some(2),
		..AccessRules::default()
	});
	assert_eq!(
		get(&rate, "traefik.http.middlewares.s-rate.ratelimit.burst"),
		Some("1")
	);
	assert_eq!(
		get(&rate, "traefik.http.routers.s.middlewares"),
		Some("s-rate")
	);
	let body = only(AccessRules {
		max_body_bytes: Some(10),
		..AccessRules::default()
	});
	assert_eq!(
		get(&body, "traefik.http.routers.s.middlewares"),
		Some("s-body")
	);
	let auth = only(AccessRules {
		basic_auth: vec!["a:b".into()],
		..AccessRules::default()
	});
	assert_eq!(
		get(&auth, "traefik.http.routers.s.middlewares"),
		Some("s-auth")
	);
	let headers = only(AccessRules {
		security_headers: true,
		..AccessRules::default()
	});
	assert_eq!(
		get(&headers, "traefik.http.routers.s.middlewares"),
		Some("s-headers")
	);
}

#[test]
fn access_labels_turn_a_deny_list_into_the_ranges_that_remain() {
	let deny = AccessRules {
		deny: vec!["10.0.0.128/25".into()],
		allow: vec!["10.0.0.0/24".into()],
		..AccessRules::default()
	};
	let labels = access_labels("s", &deny, true, &[]).unwrap();
	assert_eq!(
		get(
			&labels,
			"traefik.http.middlewares.s-allow.ipallowlist.sourcerange"
		),
		Some("10.0.0.0/25")
	);
	// Everything denied: nobody gets in, rather than everybody.
	let all = AccessRules {
		deny: vec!["0.0.0.0/0".into(), "::/0".into()],
		..AccessRules::default()
	};
	let labels = access_labels("s", &all, true, &[]).unwrap();
	assert_eq!(
		get(
			&labels,
			"traefik.http.middlewares.s-allow.ipallowlist.sourcerange"
		),
		Some(NOBODY)
	);
	let bad = AccessRules {
		allow: vec!["nope".into()],
		..AccessRules::default()
	};
	assert!(access_labels("s", &bad, true, &[]).is_err());
}

#[test]
fn routing_labels_key_by_service() {
	let hosts = ["a.example.com".to_string(), "b.example.com".to_string()];
	let labels = routing_labels("app-7", &hosts, 3000);
	assert!(labels.contains(&("traefik.enable".to_string(), "true".to_string())));
	assert!(labels.contains(&(
		"traefik.http.routers.app-7.rule".to_string(),
		"Host(`a.example.com`) || Host(`b.example.com`)".to_string()
	)));
	assert!(labels.contains(&(
		"traefik.http.services.app-7.loadbalancer.server.port".to_string(),
		"3000".to_string()
	)));
}

#[test]
fn traefik_joins_only_the_networks_of_routed_containers() {
	let want = wanted_networks(
		["podkit-env-2", "podkit", "podkit-env-1", "podkit-env-2"]
			.into_iter()
			.map(String::from),
	);
	assert_eq!(want, ["podkit-env-1", "podkit-env-2"]);
	assert!(wanted_networks(std::iter::empty()).is_empty());
}

#[test]
fn a_network_label_podman_would_refuse_or_that_is_not_a_member_network_is_ignored() {
	let want = wanted_networks(
		[
			"bad name",
			"host",
			"bridge",
			"",
			"podkit-env-3",
			"a/b",
			"imported-net",
		]
		.into_iter()
		.map(String::from),
	);
	assert_eq!(want, ["imported-net", "podkit-env-3"]);
}

/// A Podman API on a unix socket that keeps which containers are on which networks, answers
/// the container and network inspects from that, and records every connect and disconnect as
/// `"<verb> <network> <container>"`.
struct FakeNetworks {
	_dir: tempfile::TempDir,
	podman: Podman,
	calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

/// The answer of Podman's container list filtered by network: the `running` containers
/// of each network, and the `stopped` ones only when `all=true` is asked for.
fn containers_on(
	uri: &axum::http::Uri,
	running: &[(String, Vec<String>)],
	stopped: &[(String, String)],
) -> serde_json::Value {
	let url = reqwest::Url::parse(&format!("http://podman{uri}")).unwrap();
	let filters: serde_json::Value = url
		.query_pairs()
		.find(|(k, _)| k == "filters")
		.and_then(|(_, v)| serde_json::from_str(&v).ok())
		.unwrap_or_default();
	let net = filters["network"][0].as_str().unwrap_or_default();
	let running = running
		.iter()
		.filter(|(n, _)| n == net)
		.flat_map(|(_, c)| c);
	let all = url.query_pairs().any(|(k, v)| k == "all" && v == "true");
	let stopped = stopped
		.iter()
		.filter(|(n, _)| all && n == net)
		.map(|(_, c)| c);
	running
		.map(|c| (c, "running"))
		.chain(stopped.map(|c| (c, "exited")))
		.map(
			|(c, state)| serde_json::json!({ "Id": c, "Names": [format!("/{c}")], "State": state }),
		)
		.collect()
}

impl FakeNetworks {
	fn new(members: &[(&str, &[&str])]) -> Self {
		Self::with_stopped(members, &[])
	}

	/// `stopped` are `(network, container)` pairs: containers Podman's network inspect does
	/// not list, and its container list does.
	fn with_stopped(members: &[(&str, &[&str])], stopped: &[(&str, &str)]) -> Self {
		use std::sync::{Arc, Mutex};
		type State = (Vec<(String, Vec<String>)>, Vec<(String, String)>);
		let state: Arc<Mutex<State>> = Arc::new(Mutex::new((
			members
				.iter()
				.map(|(n, c)| ((*n).to_owned(), c.iter().map(|c| (*c).to_owned()).collect()))
				.collect(),
			stopped
				.iter()
				.map(|(n, c)| ((*n).to_owned(), (*c).to_owned()))
				.collect(),
		)));
		let calls = Arc::new(Mutex::new(Vec::new()));
		let (st, log) = (state, calls.clone());
		let app = axum::Router::new().fallback(
			move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
				let (st, log) = (st.clone(), log.clone());
				async move {
					let path = uri.path().to_owned();
					let parts: Vec<&str> = path.split('/').skip(2).collect();
					let mut st = st.lock().unwrap();
					let json = |v: serde_json::Value| (axum::http::StatusCode::OK, v.to_string());
					match (method.as_str(), parts.as_slice()) {
						("GET", ["containers", name, "json"]) => {
							let on: serde_json::Map<String, serde_json::Value> =
								st.0.iter()
									.filter(|(_, c)| c.iter().any(|c| c == name))
									.map(|(n, _)| (n.clone(), serde_json::json!({})))
									.collect();
							if on.is_empty() {
								return (axum::http::StatusCode::NOT_FOUND, "{}".to_owned());
							}
							json(serde_json::json!({
								"Id": name, "Name": format!("/{name}"),
								"NetworkSettings": { "Networks": on },
							}))
						}
						("GET", ["containers", "json"]) => json(containers_on(&uri, &st.0, &st.1)),
						("GET", ["networks", net]) => {
							let on: serde_json::Map<String, serde_json::Value> =
								st.0.iter()
									.find(|(n, _)| n == net)
									.map(|(_, c)| c.as_slice())
									.unwrap_or_default()
									.iter()
									.map(|c| (c.clone(), serde_json::json!({ "Name": c })))
									.collect();
							json(serde_json::json!({ "Name": net, "Containers": on }))
						}
						("POST", ["networks", "create"]) => {
							if String::from_utf8_lossy(&body).contains("bad name") {
								return (
									axum::http::StatusCode::INTERNAL_SERVER_ERROR,
									r#"{"message":"netavark: Invalid characters in network name"}"#
										.to_owned(),
								);
							}
							json(serde_json::json!({ "Id": "n", "Warning": "" }))
						}
						("POST", ["networks", net, verb]) => {
							let who = serde_json::from_slice::<serde_json::Value>(&body)
								.ok()
								.and_then(|b| b["Container"].as_str().map(str::to_owned))
								.unwrap_or_default();
							log.lock().unwrap().push(format!("{verb} {net} {who}"));
							let entry = st.0.iter_mut().find(|(n, _)| n == net);
							match (*verb, entry) {
								("disconnect", Some((_, c))) => c.retain(|c| *c != who),
								("connect", Some((_, c))) => c.push(who),
								_ => {}
							}
							json(serde_json::json!({}))
						}
						_ => (axum::http::StatusCode::NOT_FOUND, "{}".to_owned()),
					}
				}
			},
		);
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		Self {
			_dir: dir,
			podman,
			calls,
		}
	}

	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
}

const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1
   1: 0A000001:0050 0B000001:C350 01 00000000:00000000 00:00000000 00000000     0        0 2
   2: 0A000001:0050 0B000001:C351 01 00000000:00000000 00:00000000 00000000     0        0 3
   3: 0A000001:01BB 0B000001:C352 01 00000000:00000000 00:00000000 00000000     0        0 4
   4: 0A000001:0050 0B000001:C353 06 00000000:00000000 00:00000000 00000000     0        0 5
   5: 0A000001:1F90 0B000001:C354 01 00000000:00000000 00:00000000 00000000     0        0 6
   6: 0A000001:C355 0A000001:0050 01 00000000:00000000 00:00000000 00000000     0        0 7
";

const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1
   1: 0000000000000000FFFF00000A000001:01BB 0000000000000000FFFF00000B000001:C356 01 00000000:00000000 00:00000000 00000000     0        0 2
   2: 0000000000000000FFFF00000A000001:01BB 0000000000000000FFFF00000B000001:C357 06 00000000:00000000 00:00000000 00000000     0        0 3
";

#[test]
fn counts_only_established_sockets_on_the_published_ports() {
	assert_eq!(
		count_established(TCP, &[80, 443]),
		3,
		"two on 80 and one on 443; not the listener, the TIME_WAIT, port 8080, or a client of port 80"
	);
	assert_eq!(count_established(TCP, &[80, 443, 8080]), 4);
	assert_eq!(count_established(TCP6, &[80, 443]), 1);
	assert_eq!(count_established(TCP, &[]), 0);
	assert_eq!(count_established("", &[80]), 0);
}

#[test]
fn the_published_host_ports_are_read_from_the_inspect() {
	use bollard::models::{ContainerInspectResponse, NetworkSettings, PortBinding};
	let bind = |port: &str| {
		Some(vec![PortBinding {
			host_ip: Some("0.0.0.0".to_owned()),
			host_port: Some(port.to_owned()),
		}])
	};
	let info = ContainerInspectResponse {
		network_settings: Some(NetworkSettings {
			ports: Some(
				[
					("80/tcp".to_owned(), bind("8080")),
					("443/tcp".to_owned(), bind("8443")),
					("8081/tcp".to_owned(), None),
				]
				.into(),
			),
			..Default::default()
		}),
		..Default::default()
	};
	assert_eq!(published_host_ports(&info), [8080, 8443]);
	assert!(published_host_ports(&ContainerInspectResponse::default()).is_empty());
}

#[tokio::test]
async fn no_proxy_means_unknown_connections() {
	let fake = FakeNetworks::new(&[("podkit-env-1", &["podkit-app-1-2"])]);
	assert_eq!(open_connections(&fake.podman).await, None);
}

#[tokio::test]
async fn the_proxy_never_leaves_a_network_it_is_on() {
	let fake = FakeNetworks::new(&[
		("podkit", &["podkit-traefik"]),
		("podkit-env-1", &["podkit-traefik"]),
		("podkit-env-2", &["podkit-traefik", "podkit-app-2-9"]),
	]);
	// No routed container is left on podkit-env-1, and the wanted list is empty.
	join_networks(&fake.podman, "podkit-traefik", &[])
		.await
		.unwrap();
	join_networks(&fake.podman, "podkit-traefik", &["podkit-env-2".to_owned()])
		.await
		.unwrap();
	assert_eq!(fake.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn a_network_the_proxy_cannot_join_does_not_stop_the_others() {
	let fake = FakeNetworks::new(&[
		("podkit", &["podkit-traefik"]),
		("podkit-env-3", &["podkit-app-3-1"]),
	]);
	join_networks(
		&fake.podman,
		"podkit-traefik",
		&["bad name".to_owned(), "podkit-env-3".to_owned()],
	)
	.await
	.unwrap();
	assert_eq!(fake.calls(), ["connect podkit-env-3 podkit-traefik"]);
}

#[tokio::test]
async fn the_proxy_joins_a_wanted_network_it_is_not_on() {
	let fake = FakeNetworks::new(&[
		("podkit", &["podkit-traefik"]),
		("podkit-env-3", &["podkit-app-3-1"]),
	]);
	join_networks(&fake.podman, "podkit-traefik", &["podkit-env-3".to_owned()])
		.await
		.unwrap();
	assert_eq!(
		fake.calls(),
		["connect podkit-env-3 podkit-traefik"],
		"joined once, and no network was left"
	);
}

#[tokio::test]
async fn a_network_with_an_app_on_it_keeps_the_proxies() {
	let fake = FakeNetworks::new(&[(
		"podkit-env-4",
		&["podkit-traefik", "podkit-podgate", "podkit-app-4-1"],
	)]);
	release_network(&fake.podman, "podkit-env-4").await.unwrap();
	assert_eq!(fake.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn the_proxies_alone_on_a_network_leave_it_once() {
	let fake = FakeNetworks::new(&[("podkit-env-5", &["podkit-traefik", "podkit-podgate"])]);
	release_network(&fake.podman, "podkit-env-5").await.unwrap();
	let mut calls = fake.calls();
	calls.sort();
	assert_eq!(
		calls,
		[
			"disconnect podkit-env-5 podkit-podgate",
			"disconnect podkit-env-5 podkit-traefik"
		]
	);
	release_network(&fake.podman, "podkit-env-5").await.unwrap();
	assert_eq!(fake.calls().len(), 2, "the second call has nothing to do");
	release_network(&fake.podman, "podkit-env-missing")
		.await
		.unwrap();
	assert_eq!(fake.calls().len(), 2, "a missing network is not an error");
}

#[tokio::test]
async fn a_stopped_leftover_keeps_the_proxy_on_the_network() {
	let fake = FakeNetworks::with_stopped(
		&[("podkit-env-6", &["podkit-traefik"])],
		&[("podkit-env-6", "podkit-app-6-1")],
	);
	release_network(&fake.podman, "podkit-env-6").await.unwrap();
	assert_eq!(
		fake.calls(),
		Vec::<String>::new(),
		"the proxy stays: the network cannot be removed with the leftover on it"
	);
	assert_eq!(
		fake.podman.network_members("podkit-env-6").await.unwrap(),
		["podkit-app-6-1", "podkit-traefik"]
	);
}

#[test]
fn a_network_is_released_only_when_the_proxies_alone_are_on_it() {
	let on = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
	assert_eq!(
		releasable_proxies(&on(&["podkit-traefik"])),
		["podkit-traefik"]
	);
	assert_eq!(
		releasable_proxies(&on(&["podkit-podgate", "podkit-traefik"])),
		["podkit-podgate", "podkit-traefik"]
	);
	assert!(releasable_proxies(&on(&["podkit-traefik", "podkit-app-1-2"])).is_empty());
	assert!(releasable_proxies(&on(&[])).is_empty());
}

#[test]
fn an_unlabelled_routed_container_is_reached_on_every_network_it_is_on() {
	let label = "podkit-env-3".to_string();
	assert_eq!(
		routed_networks_of(Some(&label), &["podkit-env-9", "podkit-net-1"]),
		["podkit-env-3"]
	);
	assert_eq!(
		routed_networks_of(None, &["podkit", "podkit-env-9", "podkit-net-1"]),
		["podkit", "podkit-env-9", "podkit-net-1"]
	);
}

#[test]
fn traefik_metrics_are_not_exposed_publicly() {
	for acme in [None, Some("ops@example.com".to_string())] {
		let ingress = Ingress {
			acme_email: acme,
			..ingress(80)
		};
		let command = traefik_command(&ingress, false, None);
		// Prometheus is on, on its own entrypoint, bound to the container's loopback.
		assert!(command.contains(&"--metrics.prometheus=true".to_string()));
		assert!(command.contains(&"--metrics.prometheus.entrypoint=metrics".to_string()));
		assert!(command.contains(&format!(
			"--entrypoints.metrics.address={METRICS_ADDRESS}:{METRICS_PORT}"
		)));
		assert_eq!(METRICS_ADDRESS, "127.0.0.1");
		// Nothing publishes it: only the web and websecure ports leave the container.
		let ports = published_ports(&ingress);
		assert!(
			ports
				.iter()
				.all(|p| matches!(p.container, 80 | 443) && p.container != METRICS_PORT),
			"{ports:?}"
		);
		// The metrics entrypoint is not one of the public ones. The API and dashboard are
		// served on the entrypoint named `traefik` alone, which is bound to the loopback.
		assert!(
			command
				.iter()
				.filter(|a| a.starts_with("--api"))
				.eq(["--api.insecure=true"])
		);
		assert!(command.contains(&format!(
			"--entrypoints.traefik.address={METRICS_ADDRESS}:{API_PORT}"
		)));
		assert!(
			command
				.iter()
				.filter(|a| a.contains(&format!(":{METRICS_PORT}")))
				.all(|a| a.contains(&format!("{METRICS_ADDRESS}:{METRICS_PORT}")))
		);
	}
}

fn dns_host(host: &str, provider: i64) -> DnsHost {
	DnsHost {
		host: host.to_string(),
		provider,
		cert: None,
	}
}

fn resolver(id: i64, kind: DnsKind) -> DnsResolver {
	DnsResolver {
		id,
		kind,
		zones: vec!["example.com".to_string()],
		version: 1,
	}
}

#[test]
fn a_wildcard_router_matches_one_label_and_names_the_certificate() {
	let labels = secure_routing_labels(
		"app-7",
		&["plain.example.com".to_string()],
		&[
			dns_host("*.apps.example.com", 5),
			dns_host("internal.example.com", 5),
			dns_host("other.example.org", 9),
		],
	);
	let get = |k: &str| get(&labels, k);
	assert_eq!(
		get("traefik.http.routers.app-7-secure.tls.certresolver"),
		Some("le")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5.rule"),
		Some("Host(`internal.example.com`)")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5.tls.certresolver"),
		Some("le-dns-5")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-wild.rule"),
		Some(r"HostRegexp(`^[^.]+\.apps\.example\.com$`)")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-wild.tls.certresolver"),
		Some("le-dns-5")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-wild.tls.domains[0].main"),
		Some("*.apps.example.com")
	);
	// A wildcard must lose to any exact host, whose rule is shorter: only wildcards are
	// ranked, and the lowest.
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-wild.priority"),
		Some("1")
	);
	for exact in ["app-7-secure", "app-7-secure-dns5", "app-7-secure-dns9"] {
		assert_eq!(
			get(&format!("traefik.http.routers.{exact}.priority")),
			None,
			"{exact}"
		);
	}
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns9.rule"),
		Some("Host(`other.example.org`)")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns9.tls.domains[0].main"),
		None
	);
	assert_eq!(
		secure_routers(
			"app-7",
			&["plain.example.com".to_string()],
			&[
				dns_host("a.example.org", 9),
				dns_host("*.b.example.com", 5),
				dns_host("c.example.com", 5)
			]
		),
		[
			"app-7-secure",
			"app-7-secure-dns5",
			"app-7-secure-dns5-wild",
			"app-7-secure-dns9"
		]
	);
}

fn redirect_routing(
	https_hosts: &[&str],
	paths: &[(&str, &str)],
	redirect_https: bool,
) -> proto::Routing {
	proto::Routing {
		https_hosts: https_hosts.iter().map(ToString::to_string).collect(),
		paths: paths
			.iter()
			.map(|(host, prefix)| PathRoute {
				host: (*host).to_string(),
				prefix: (*prefix).to_string(),
				strip: false,
				provider: None,
				upstream_host: None,
			})
			.collect(),
		access: Some(AccessRules {
			redirect_https,
			..AccessRules::default()
		}),
		http_hosts: Vec::new(),
		dns_hosts: Vec::new(),
		www: Vec::new(),
		https_port: None,
		edge_hosts: Vec::new(),
		tunnel_hosts: Vec::new(),
		request_log: false,
	}
}

fn router_labels(labels: &[(String, String)]) -> Vec<(&str, &str)> {
	labels
		.iter()
		.filter(|(k, _)| k.starts_with("traefik.http.routers."))
		.map(|(k, v)| (k.as_str(), v.as_str()))
		.collect()
}

#[test]
fn a_host_shared_by_path_gets_a_redirect_router_per_path_and_none_that_repeat() {
	// App 1 owns `/a`; app 2 owns the rest of the host and `/b`.
	let first = redirect_labels(
		"app-1",
		&redirect_routing(&[], &[("shop.example.com", "/a")], true),
	);
	let second = redirect_labels(
		"app-2",
		&redirect_routing(&["shop.example.com"], &[("shop.example.com", "/b")], true),
	);
	let path_rule =
		|p: &str| format!("Host(`shop.example.com`) && (Path(`{p}`) || PathPrefix(`{p}/`))");
	assert_eq!(
		router_labels(&first),
		[
			(
				"traefik.http.routers.app-1-redirect-path0.rule",
				path_rule("/a").as_str()
			),
			(
				"traefik.http.routers.app-1-redirect-path0.entrypoints",
				"web"
			),
			("traefik.http.routers.app-1-redirect-path0.service", "app-1"),
			(
				"traefik.http.routers.app-1-redirect-path0.middlewares",
				"app-1-https"
			),
			(
				"traefik.http.routers.app-1-redirect-path0.priority",
				"10061"
			),
		]
	);
	assert_eq!(
		router_labels(&second),
		[
			(
				"traefik.http.routers.app-2-redirect-https.rule",
				"Host(`shop.example.com`)"
			),
			(
				"traefik.http.routers.app-2-redirect-https.entrypoints",
				"web"
			),
			("traefik.http.routers.app-2-redirect-https.service", "app-2"),
			(
				"traefik.http.routers.app-2-redirect-https.middlewares",
				"app-2-https"
			),
			(
				"traefik.http.routers.app-2-redirect-path0.rule",
				path_rule("/b").as_str()
			),
			(
				"traefik.http.routers.app-2-redirect-path0.entrypoints",
				"web"
			),
			("traefik.http.routers.app-2-redirect-path0.service", "app-2"),
			(
				"traefik.http.routers.app-2-redirect-path0.middlewares",
				"app-2-https"
			),
			(
				"traefik.http.routers.app-2-redirect-path0.priority",
				"10061"
			),
		]
	);
	// No rule is declared twice across the applications.
	let mut rules: Vec<&str> = [&first, &second]
		.into_iter()
		.flat_map(|l| l.iter())
		.filter(|(k, _)| k.rsplit('.').next() == Some("rule"))
		.map(|(_, v)| v.as_str())
		.collect();
	rules.sort_unstable();
	rules.dedup();
	assert_eq!(rules.len(), 3);
}

#[test]
fn a_host_in_two_places_is_matched_once_and_without_redirect_nothing_is_written() {
	let labels = redirect_labels(
		"app-1",
		&redirect_routing(
			&["shop.example.com", "shop.example.com"],
			&[("shop.example.com", "/a")],
			true,
		),
	);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-1-redirect-https.rule"),
		Some("Host(`shop.example.com`)")
	);
	assert!(
		redirect_labels(
			"app-1",
			&redirect_routing(&["shop.example.com"], &[("shop.example.com", "/a")], false)
		)
		.is_empty()
	);
}

#[test]
fn a_path_route_is_its_own_router_above_the_hosts_own_routers() {
	let route = |prefix: &str, strip: bool, provider: Option<i64>| PathRoute {
		host: "shop.example.com".to_string(),
		prefix: prefix.to_string(),
		strip,
		provider,
		upstream_host: None,
	};
	let paths = [route("/api", true, None), route("/api/v1", false, Some(3))];
	let labels = path_labels("app-1", &paths);
	assert_eq!(
		path_routers("app-1", &paths),
		["app-1-secure-path0", "app-1-secure-path1"]
	);
	let router = |n: u8, key: &str| {
		get(
			&labels,
			&format!("traefik.http.routers.app-1-secure-path{n}.{key}"),
		)
	};
	// `/apix` is not under `/api`.
	assert_eq!(
		router(0, "rule"),
		Some("Host(`shop.example.com`) && (Path(`/api`) || PathPrefix(`/api/`))")
	);
	assert_eq!(router(0, "tls.certresolver"), Some("le"));
	assert_eq!(router(1, "tls.certresolver"), Some("le-dns-3"));
	assert_eq!(router(0, "entrypoints"), Some("websecure"));
	assert_eq!(router(0, "service"), Some("app-1"));
	// A deeper prefix outranks a shallower one, and both outrank any host-only rule.
	let priority = |n: u8| router(n, "priority").unwrap().parse::<usize>().unwrap();
	assert!(priority(1) > priority(0) && priority(0) > PATH_PRIORITY);
	// Only the stripped route has the middleware.
	assert_eq!(
		get(
			&labels,
			"traefik.http.middlewares.app-1-secure-path0-strip.stripprefix.prefixes"
		),
		Some("/api")
	);
	assert_eq!(router(0, "middlewares"), Some("app-1-secure-path0-strip"));
	assert_eq!(router(1, "middlewares"), None);
	assert!(path_labels("app-1", &[]).is_empty());
}

#[test]
fn previews_under_a_wildcard_share_its_certificate() {
	let under = |host: &str| DnsHost {
		host: host.to_string(),
		provider: 5,
		cert: Some("*.preview.example.com".to_string()),
	};
	let hosts = [
		under("pr-1-web.preview.example.com"),
		under("pr-1-api.preview.example.com"),
		dns_host("exact.example.com", 5),
	];
	let labels = secure_routing_labels("app-7", &[], &hosts);
	let get = |k: &str| get(&labels, k);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-cert.rule"),
		Some("Host(`pr-1-web.preview.example.com`) || Host(`pr-1-api.preview.example.com`)")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-cert.tls.certresolver"),
		Some("le-dns-5")
	);
	// The certificate it names is the wildcard, once for both hosts, so no order is made
	// for either host.
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-cert.tls.domains[0].main"),
		Some("*.preview.example.com")
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-cert.tls.domains[1].main"),
		None
	);
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5-cert.priority"),
		None
	);
	// An exact host with no wildcard still names its own certificate.
	assert_eq!(
		get("traefik.http.routers.app-7-secure-dns5.tls.domains[0].main"),
		None
	);
	assert_eq!(
		secure_routers("app-7", &[], &hosts),
		["app-7-secure-dns5", "app-7-secure-dns5-cert"]
	);
}

#[test]
fn middlewares_attach_to_every_secure_router() {
	let secure = secure_routers("app-7", &[], &[dns_host("a.example.org", 9)]);
	let labels = retry_labels("app-7", &secure);
	assert_eq!(
		get(
			&labels,
			"traefik.http.routers.app-7-secure-dns9.middlewares"
		),
		Some("app-7-retry")
	);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7-secure.middlewares"),
		None
	);
}

#[test]
fn each_provider_is_a_resolver_with_its_own_storage_and_the_test_ca() {
	let mut ingress = ingress(80);
	ingress.acme_email = Some("ops@example.com".to_string());
	ingress.dns = vec![resolver(5, DnsKind::Webhook), resolver(6, DnsKind::Rfc2136)];
	let command = traefik_command(&ingress, false, None);
	let has = |flag: &str| command.iter().any(|c| c == flag);
	assert!(has(
		"--certificatesresolvers.le-dns-5.acme.dnschallenge.provider=httpreq"
	));
	assert!(has(
		"--certificatesresolvers.le-dns-6.acme.dnschallenge.provider=rfc2136"
	));
	assert!(has(
		"--certificatesresolvers.le-dns-5.acme.storage=/letsencrypt/acme-dns-5.json"
	));
	assert!(has(
		"--certificatesresolvers.le-dns-6.acme.storage=/letsencrypt/acme-dns-6.json"
	));
	assert!(!command.iter().any(|c| c.contains("caserver")));
	// A public staging directory keeps lego's propagation check.
	ingress.acme_directory =
		Some("https://acme-staging-v02.api.letsencrypt.org/directory".to_string());
	let staging = traefik_command(&ingress, false, None);
	assert!(staging.iter().any(|c| {
		c.starts_with("--certificatesresolvers.le-dns-5.acme.caserver=https://acme-staging")
	}));
	assert!(!staging.iter().any(|c| c.contains("disablechecks")));
	// A private root means a private CA and DNS, where the check cannot work.
	ingress.acme_directory = Some("https://pebble:14000/dir".to_string());
	ingress.acme_ca_file = Some("/ca.pem".to_string());
	let command = traefik_command(&ingress, false, None);
	for id in [5, 6] {
		assert!(command.contains(&format!(
			"--certificatesresolvers.le-dns-{id}.acme.dnschallenge.propagation.disablechecks=true"
		)));
	}
	assert!(!command.iter().any(|c| c.contains("le.acme.dnschallenge")));
	for name in ["le", "le-dns-5", "le-dns-6"] {
		assert!(
			command.contains(&format!(
				"--certificatesresolvers.{name}.acme.caserver=https://pebble:14000/dir"
			)),
			"{name}"
		);
	}
	// No email, no HTTPS: nothing to resolve.
	ingress.acme_email = None;
	assert!(
		!traefik_command(&ingress, false, None)
			.iter()
			.any(|c| c.contains("certificatesresolvers"))
	);
}

#[test]
fn the_test_ca_changes_the_hash_only_when_set() {
	let base = config_hash(&ingress(80), "/run/podman.sock", false, None);
	let mut with = ingress(80);
	with.acme_directory = Some("https://pebble:14000/dir".to_string());
	assert_ne!(base, config_hash(&with, "/run/podman.sock", false, None));
	with.acme_ca_file = Some("/ca.pem".to_string());
	assert_ne!(
		config_hash(
			&Ingress {
				acme_ca_file: None,
				..with.clone()
			},
			"/run/podman.sock",
			false,
			None,
		),
		config_hash(&with, "/run/podman.sock", false, None)
	);
}

#[test]
fn no_hosts_no_router() {
	assert_eq!(
		secure_routing_labels("app-7", &[], &[]),
		Vec::<(String, String)>::new()
	);
	let labels = routing_labels("app-7", &[], 3000);
	assert!(labels.iter().all(|(k, _)| !k.contains(".routers.")));
}

#[test]
fn config_hash_tracks_every_input() {
	let base = config_hash(&ingress(80), "/run/podman.sock", false, None);
	assert_eq!(base.len(), 64);
	assert_eq!(
		base,
		config_hash(&ingress(80), "/run/podman.sock", false, None)
	);
	assert_ne!(
		base,
		config_hash(&ingress(8080), "/run/podman.sock", false, None)
	);
	assert_ne!(base, config_hash(&ingress(80), "/other.sock", false, None));
	let with_acme = Ingress {
		acme_email: Some("ops@example.com".to_string()),
		..ingress(80)
	};
	assert_ne!(
		base,
		config_hash(&with_acme, "/run/podman.sock", false, None)
	);

	let provider = |version| proto::DnsResolver {
		id: 3,
		kind: proto::DnsKind::Webhook,
		zones: vec!["example.com".to_owned()],
		version,
	};
	let with_dns = |version| Ingress {
		dns: vec![provider(version)],
		..ingress(80)
	};
	let socket = "/run/podman.sock";
	assert_ne!(base, config_hash(&with_dns(1), socket, false, None));
	assert_eq!(
		config_hash(&with_dns(1), socket, false, None),
		config_hash(&with_dns(1), socket, false, None)
	);
	assert_ne!(
		config_hash(&with_dns(1), socket, false, None),
		config_hash(&with_dns(2), socket, false, None),
		"a rotated credential replaces the proxy"
	);

	let other = proto::DnsResolver {
		id: 9,
		kind: proto::DnsKind::Rfc2136,
		zones: vec!["example.org".to_owned()],
		version: 1,
	};
	let both = |first: &proto::DnsResolver, second: &proto::DnsResolver| Ingress {
		dns: vec![first.clone(), second.clone()],
		..ingress(80)
	};
	assert_eq!(
		config_hash(&both(&provider(1), &other), socket, false, None),
		config_hash(&both(&other, &provider(1)), socket, false, None),
		"the order the providers arrive in does not change the hash"
	);
}

fn with_private(ip: &str, port: u16) -> Ingress {
	Ingress {
		private: Some(proto::PrivateEntry {
			host_ip: ip.to_string(),
			port,
		}),
		..ingress(80)
	}
}

#[test]
fn the_private_entrypoint_is_one_more_entrypoint_published_on_its_address_only() {
	let plain = traefik_command(&ingress(80), false, None);
	assert!(!plain.iter().any(|c| c.contains("private")));
	assert_eq!(published_ports(&ingress(80)).len(), 1);

	let with = with_private("10.0.0.7", 9100);
	assert!(
		traefik_command(&with, false, None)
			.contains(&"--entrypoints.private.address=:9100".to_string())
	);
	let ports = published_ports(&with);
	assert_eq!(
		ports.last().unwrap(),
		&PublishedPort {
			host: 9100,
			container: 9100,
			protocol: proto::Protocol::Tcp,
			host_ip: Some("10.0.0.7".to_string()),
		}
	);
	assert!(
		ports[..ports.len() - 1].iter().all(|p| p.host_ip.is_none()),
		"nothing else is bound to a chosen address"
	);
}

#[test]
fn the_file_provider_is_a_flag_pair_that_only_a_routes_file_adds() {
	let off = traefik_command(&ingress(80), false, None);
	let on = traefik_command(&ingress(80), true, None);
	assert!(!off.iter().any(|c| c.contains("providers.file")));
	assert!(on.contains(&"--providers.file.directory=/dynamic".to_string()));
	assert!(on.contains(&"--providers.file.watch=true".to_string()));
	assert_eq!(on.len(), off.len() + 2);
}

#[test]
fn the_tunnel_entrypoint_trusts_cloudflared_alone_and_is_not_published() {
	let cloudflared: std::net::Ipv4Addr = "10.89.0.254".parse().unwrap();
	let off = traefik_command(&ingress(80), false, None);
	let on = traefik_command(&ingress(80), false, Some(cloudflared));
	assert!(!off.iter().any(|c| c.contains("entrypoints.tunnel")));
	assert_eq!(
		on.iter().filter(|c| !off.contains(c)).collect::<Vec<_>>(),
		[
			"--entrypoints.tunnel.address=:8081",
			"--entrypoints.tunnel.forwardedheaders.trustedips=10.89.0.254/32",
			"--entrypoints.tunnel.observability.accesslogs=false",
		]
	);
	assert!(
		published_ports(&ingress(80))
			.iter()
			.all(|p| p.container != proto::TUNNEL_PORT)
	);
	let socket = "/run/podman.sock";
	let base = config_hash(&ingress(80), socket, false, None);
	let with = config_hash(&ingress(80), socket, false, Some(cloudflared));
	assert_ne!(base, with, "the entrypoint replaces Traefik once");
	assert_ne!(
		with,
		config_hash(
			&ingress(80),
			socket,
			false,
			Some("10.90.0.254".parse().unwrap())
		)
	);
}

#[test]
fn the_private_entrypoint_and_the_routes_file_each_replace_traefik_once() {
	let socket = "/run/podman.sock";
	let base = config_hash(&ingress(80), socket, false, None);
	let private = config_hash(&with_private("10.0.0.7", 8480), socket, false, None);
	let file = config_hash(&ingress(80), socket, true, None);
	let both = config_hash(&with_private("10.0.0.7", 8480), socket, true, None);
	let all = [&base, &private, &file, &both];
	for (i, a) in all.iter().enumerate() {
		for b in &all[i + 1..] {
			assert_ne!(a, b);
		}
	}
	assert_eq!(
		private,
		config_hash(&with_private("10.0.0.7", 8480), socket, false, None)
	);
	assert_ne!(
		private,
		config_hash(&with_private("10.0.0.8", 8480), socket, false, None)
	);
	assert_ne!(
		private,
		config_hash(&with_private("10.0.0.7", 8481), socket, false, None)
	);
}

#[test]
fn the_private_entry_needs_an_address_and_a_port_no_other_listener_has() {
	assert!(validate_private(&ingress(80)).is_ok());
	assert!(validate_private(&with_private("10.0.0.7", 8480)).is_ok());
	assert!(validate_private(&with_private("fd00::7", 8480)).is_ok());
	for (ip, port) in [
		("not-an-ip", 8480),
		("", 8480),
		("10.0.0.7:80", 8480),
		("10.0.0.7", 0),
		("10.0.0.7", 80),
		("10.0.0.7", 443),
		("10.0.0.7", METRICS_PORT),
	] {
		assert!(
			validate_private(&with_private(ip, port)).is_err(),
			"{ip} {port}"
		);
	}
}

#[test]
fn traefik_serves_its_api_on_loopback_only_and_no_port_is_published_for_it() {
	let command = traefik_command(&ingress(80), false, None);
	assert!(command.contains(&"--api.insecure=true".to_string()));
	assert!(command.contains(&format!(
		"--entrypoints.traefik.address=127.0.0.1:{API_PORT}"
	)));
	assert!(
		published_ports(&with_private("10.0.0.7", 8480))
			.iter()
			.all(|p| p.container != API_PORT)
	);
	assert!(validate_private(&with_private("10.0.0.7", API_PORT)).is_err());
}

#[test]
fn a_container_is_routed_when_a_server_has_its_address_and_not_a_longer_one() {
	let servers = [
		"http://10.89.0.5:80".to_string(),
		"http://[fd00::7]:3000".to_string(),
	];
	assert!(routes_to(&servers, "10.89.0.5"));
	assert!(routes_to(&servers, "fd00::7"));
	assert!(!routes_to(&servers, "10.89.0.50"));
	assert!(!routes_to(&servers, "10.89.0.6"));
	assert!(!routes_to(&servers, ""));
	assert!(!routes_to(&[], "10.89.0.5"));
	// A replica with an address on two networks is gone only when both are.
	let both = ["10.89.0.5".to_owned(), "10.90.0.5".to_owned()];
	assert!(any_routed(&servers, &both));
	assert!(!any_routed(&servers, &["10.89.0.50".to_owned()]));
	assert!(!any_routed(&servers, &[]));
}

#[test]
fn the_private_entrypoint_trusts_forwarded_headers_and_only_that_entrypoint() {
	let flags = [
		"--entrypoints.private.forwardedheaders.insecure=true",
		"--entrypoints.private.forwardedheaders.notappendxforwardedfor=true",
	];
	let with = traefik_command(&with_private("10.0.0.7", 8480), false, None);
	for flag in flags {
		assert!(with.contains(&flag.to_string()), "{flag}");
	}
	let without = traefik_command(&ingress(80), false, None);
	assert!(
		!without.iter().any(|c| c.contains("forwardedheaders")),
		"no private entrypoint, no forwarded headers settings: {without:?}"
	);
}

#[test]
fn edge_labels_name_hosts_on_the_private_entrypoint_and_nothing_about_tls() {
	let hosts = ["a.example.com".to_string(), "b.example.com".to_string()];
	assert_eq!(
		edge_labels("app-7", &hosts),
		[
			(
				"traefik.http.routers.app-7-edge.rule".to_string(),
				"Host(`a.example.com`) || Host(`b.example.com`)".to_string()
			),
			(
				"traefik.http.routers.app-7-edge.entrypoints".to_string(),
				"private".to_string()
			),
			(
				"traefik.http.routers.app-7-edge.service".to_string(),
				"app-7".to_string()
			),
		]
	);
	assert!(edge_labels("app-7", &[]).is_empty());
	assert!(edge_routers("app-7", &[]).is_empty());
}

#[test]
fn a_wildcard_edge_host_is_its_own_low_priority_router() {
	let hosts = ["*.example.com".to_string(), "www.example.com".to_string()];
	let labels = edge_labels("app-7", &hosts);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7-edge.rule"),
		Some("Host(`www.example.com`)")
	);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7-edge-wild.rule"),
		Some("HostRegexp(`^[^.]+\\.example\\.com$`)")
	);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7-edge-wild.priority"),
		Some("1")
	);
	assert_eq!(
		get(&labels, "traefik.http.routers.app-7-edge.priority"),
		None
	);
	assert_eq!(
		edge_routers("app-7", &hosts),
		["app-7-edge", "app-7-edge-wild"]
	);
	assert_eq!(edge_routers("app-7", &hosts[..1]), ["app-7-edge-wild"]);
}

#[test]
fn host_names_a_rule_can_hold() {
	for ok in ["a.example.com", "a-b.c1.example.org", "localhost"] {
		assert!(valid_host(ok, false), "{ok}");
	}
	for bad in [
		"",
		"a b",
		"a`b",
		"a..b",
		"-a.com",
		"a-.com",
		"*.a.com",
		"a.com.",
		&"a".repeat(64),
	] {
		assert!(!valid_host(bad, false), "{bad}");
	}
	assert!(valid_host("*.example.com", true));
	assert!(!valid_host("*", true));
	assert!(!valid_host("*.*.example.com", true));
}

#[test]
fn the_services_of_a_container_are_named_once_each_by_its_labels() {
	let labels = [
		("traefik.enable", "true"),
		("traefik.http.routers.web.rule", "Host(`a.test`)"),
		("traefik.http.services.web.loadbalancer.server.port", "80"),
		("traefik.http.services.web.loadbalancer.sticky", "true"),
		("traefik.http.services.api.loadbalancer.server.port", "81"),
	]
	.into_iter()
	.map(|(k, v)| (k.to_owned(), v.to_owned()))
	.collect();
	assert_eq!(traefik_services(&labels), ["api", "web"]);
}
