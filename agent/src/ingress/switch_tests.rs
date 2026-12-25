//! A proxy switch checks everything that can fail before it removes the running proxy, and a pull
//! that never ends gives up. The fake Podman records what it was asked; a removal of the old proxy
//! (`DELETE`, or a stop) is the point of no return.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, Uri};
use proto::{DnsConfig, DnsCredentials, DnsSecret, Ingress, PrivateEntry, Proxy};

use super::{PullLimits, ensure_within, plan_traefik, pull_missing_within};
use crate::podman::{Podman, PodmanError};
use crate::supervisor::Supervisor;

#[derive(Clone)]
struct Behavior {
	image_present: Arc<AtomicBool>,
	/// `POST /images/create` never answers.
	pull_hangs: bool,
	/// `POST /images/create` reports progress for ever.
	pull_goes_on: bool,
	network_create: StatusCode,
	/// The subnet of the `podkit` network; `None` is a network without one.
	subnet: Option<&'static str>,
}

impl Default for Behavior {
	fn default() -> Self {
		Self {
			image_present: Arc::new(AtomicBool::new(true)),
			pull_hangs: false,
			pull_goes_on: false,
			network_create: StatusCode::OK,
			subnet: Some("10.89.0.0/24"),
		}
	}
}

struct Fake {
	_dir: tempfile::TempDir,
	podman: Podman,
	supervisor: Supervisor,
	calls: Arc<Mutex<Vec<String>>>,
	/// The agent's data directory.
	data: tempfile::TempDir,
}

impl Fake {
	async fn new(behavior: Behavior) -> Self {
		outbound::install_ring_provider();
		let calls = Arc::new(Mutex::new(Vec::<String>::new()));
		let seen = calls.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
			let (seen, b) = (seen.clone(), behavior.clone());
			async move {
				let path = uri.path().to_owned();
				seen.lock().unwrap().push(format!("{method} {path}"));
				if method == Method::POST && path.ends_with("/images/create") {
					if b.pull_hangs {
						std::future::pending::<()>().await;
					}
					if b.pull_goes_on {
						let ticks = futures_util::stream::unfold((), |()| async {
							tokio::time::sleep(Duration::from_millis(50)).await;
							Some((
								Ok::<_, std::convert::Infallible>(Bytes::from_static(
									b"{\"status\":\"Pulling\"}\n",
								)),
								(),
							))
						});
						return (StatusCode::OK, Body::from_stream(ticks));
					}
					return (StatusCode::OK, Body::empty());
				}
				if method == Method::POST && path.ends_with("/networks/create") {
					let body = if b.network_create.is_success() {
						r#"{"Id":"n","Warning":""}"#
					} else {
						r#"{"message":"network create failed"}"#
					};
					return (b.network_create, Body::from(body));
				}
				if method == Method::GET && path.ends_with("/networks/podkit") {
					let ipam = b.subnet.map_or_else(
						|| r#"{"Config":[]}"#.to_owned(),
						|s| format!(r#"{{"Config":[{{"Subnet":"{s}"}}]}}"#),
					);
					return (
						StatusCode::OK,
						Body::from(format!(r#"{{"Name":"podkit","IPAM":{ipam}}}"#)),
					);
				}
				if path.contains("/images/") && path.ends_with("/json") {
					return if b.image_present.load(Ordering::SeqCst) {
						(StatusCode::OK, Body::from(r#"{"Id":"sha256:0"}"#))
					} else {
						(StatusCode::NOT_FOUND, Body::from(r#"{"message":"no"}"#))
					};
				}
				if path.ends_with("/containers/json") {
					return (StatusCode::OK, Body::from("[]"));
				}
				if method == Method::DELETE {
					return (StatusCode::NO_CONTENT, Body::empty());
				}
				(StatusCode::NOT_FOUND, Body::from("{}"))
			}
		});
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		let data = tempfile::tempdir().unwrap();
		let supervisor = Supervisor::start(podman.clone(), data.path()).await;
		Self {
			_dir: dir,
			podman,
			supervisor,
			calls,
			data,
		}
	}

	async fn ensure(&self, ingress: &Ingress) -> Result<bool, PodmanError> {
		self.ensure_within(ingress, PullLimits::default()).await
	}

	async fn ensure_within(
		&self,
		ingress: &Ingress,
		pull: PullLimits,
	) -> Result<bool, PodmanError> {
		ensure_within(
			&self.podman,
			&self.supervisor,
			ingress,
			"/run/podman.sock",
			self.data.path(),
			pull,
		)
		.await
	}

	/// What reached the running proxy: a removal, or a stop.
	fn touched_the_proxy(&self) -> Vec<String> {
		self.calls
			.lock()
			.unwrap()
			.iter()
			.filter(|c| c.starts_with("DELETE ") || c.ends_with("/stop"))
			.cloned()
			.collect()
	}
}

fn ingress(proxy: Proxy) -> Ingress {
	Ingress {
		http_port: 80,
		https_port: 443,
		acme_email: None,
		proxy,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	}
}

fn with_email(proxy: Proxy) -> Ingress {
	Ingress {
		acme_email: Some("ops@example.com".to_owned()),
		..ingress(proxy)
	}
}

fn rfc2136(id: i64, zone: &str) -> DnsCredentials {
	DnsCredentials {
		id,
		version: 1,
		zones: vec![zone.to_owned()],
		config: DnsConfig::Rfc2136 {
			server: "ns.example.com:53".to_owned(),
			key_name: "acme.".to_owned(),
			algorithm: "hmac-sha256".to_owned(),
		},
		secret: Some(DnsSecret::new("c2VjcmV0".to_owned())),
	}
}

fn webhook(id: i64, zone: &str, secret: Option<&str>) -> DnsCredentials {
	DnsCredentials {
		id,
		version: 1,
		zones: vec![zone.to_owned()],
		config: DnsConfig::Webhook {
			url: "https://dns.example.net/hook".to_owned(),
		},
		secret: secret.map(|s| DnsSecret::new(s.to_owned())),
	}
}

/// Stores `creds` on the fake host and names them in `base`.
fn holding(fake: &Fake, mut base: Ingress, creds: &[DnsCredentials]) -> Ingress {
	for c in creds {
		crate::dns::put(fake.data.path(), c).unwrap();
		base.dns.push(proto::DnsResolver {
			id: c.id,
			kind: c.config.kind(),
			zones: c.zones.clone(),
			version: c.version,
		});
	}
	base
}

/// Runs the setup that must fail, and checks it failed for `why` before anything was removed.
async fn refused(fake: &Fake, wanted: &Ingress, why: &str) {
	let err = fake
		.ensure(wanted)
		.await
		.expect_err("the setup refuses this configuration")
		.to_string();
	assert!(err.contains(why), "refused for another reason: {err}");
	assert_eq!(
		fake.touched_the_proxy(),
		Vec::<String>::new(),
		"the running proxy was removed or stopped before the refusal"
	);
}

#[tokio::test]
async fn a_private_entrypoint_that_cannot_work_leaves_the_running_proxy_alone() {
	for proxy in [Proxy::Traefik, Proxy::Podgate] {
		let fake = Fake::new(Behavior::default()).await;
		let wanted = Ingress {
			private: Some(PrivateEntry {
				host_ip: "10.0.0.5".to_owned(),
				port: 443,
			}),
			..ingress(proxy)
		};
		refused(&fake, &wanted, "invalid private port 443").await;
	}
}

#[tokio::test]
async fn a_dns_provider_the_host_does_not_hold_leaves_the_running_proxy_alone() {
	for proxy in [Proxy::Traefik, Proxy::Podgate] {
		let fake = Fake::new(Behavior::default()).await;
		let mut wanted = with_email(proxy);
		wanted.dns.push(proto::DnsResolver {
			id: 9,
			kind: proto::DnsKind::Rfc2136,
			zones: vec!["example.com".to_owned()],
			version: 1,
		});
		refused(&fake, &wanted, "DNS provider 9 has no credentials").await;
	}
}

#[tokio::test]
async fn two_providers_of_one_kind_leave_a_running_proxy_alone_when_traefik_is_wanted() {
	let fake = Fake::new(Behavior::default()).await;
	let wanted = holding(
		&fake,
		with_email(Proxy::Traefik),
		&[rfc2136(6, "example.com"), rfc2136(7, "example.org")],
	);
	refused(&fake, &wanted, "DNS providers 6 and 7 are both rfc2136").await;
}

#[tokio::test]
async fn two_providers_for_one_zone_leave_a_running_proxy_alone_when_podgate_is_wanted() {
	let fake = Fake::new(Behavior::default()).await;
	let wanted = holding(
		&fake,
		with_email(Proxy::Podgate),
		&[
			rfc2136(6, "example.com"),
			webhook(7, "example.com", Some("t")),
		],
	);
	refused(
		&fake,
		&wanted,
		"the zone example.com is answered by two DNS providers",
	)
	.await;
}

#[tokio::test]
async fn a_webhook_without_a_password_leaves_a_running_proxy_alone_when_podgate_is_wanted() {
	let fake = Fake::new(Behavior::default()).await;
	let wanted = holding(
		&fake,
		with_email(Proxy::Podgate),
		&[webhook(5, "example.net", None)],
	);
	refused(&fake, &wanted, "webhook without a password").await;
}

/// `dns::check` reads the same files first and refuses a missing provider there, so the solver
/// can only fail here when a file vanishes between the two reads. The plan reports it; that it
/// runs before the removal is the order the other Traefik tests pin (same function).
#[tokio::test]
async fn the_traefik_plan_reports_a_provider_whose_files_vanished() {
	let fake = Fake::new(Behavior::default()).await;
	let mut gone = with_email(Proxy::Traefik);
	gone.dns.push(proto::DnsResolver {
		id: 4,
		kind: proto::DnsKind::Rfc2136,
		zones: vec!["example.com".to_owned()],
		version: 1,
	});
	let err = plan_traefik(&fake.podman, &gone, fake.data.path())
		.await
		.err()
		.expect("a provider without files cannot be planned")
		.to_string();
	assert_eq!(err, "DNS provider 4 has no credentials on this server");
	assert_eq!(fake.touched_the_proxy(), Vec::<String>::new());
}

#[tokio::test]
async fn a_network_that_cannot_be_created_leaves_the_running_proxy_alone() {
	for proxy in [Proxy::Traefik, Proxy::Podgate] {
		let fake = Fake::new(Behavior {
			network_create: StatusCode::INTERNAL_SERVER_ERROR,
			..Behavior::default()
		})
		.await;
		refused(&fake, &ingress(proxy), "network create failed").await;
	}
}

#[tokio::test]
async fn a_tunnel_without_a_subnet_to_put_it_on_leaves_the_running_proxy_alone() {
	let fake = Fake::new(Behavior {
		subnet: None,
		..Behavior::default()
	})
	.await;
	let tunnel = crate::tunnel::dir(fake.data.path());
	std::fs::create_dir_all(&tunnel).unwrap();
	std::fs::write(tunnel.join("token"), "t").unwrap();
	refused(
		&fake,
		&ingress(Proxy::Traefik),
		"the podkit network has no IPv4 subnet",
	)
	.await;
}

#[tokio::test]
async fn an_unreadable_remote_routes_directory_leaves_the_running_proxy_alone() {
	let fake = Fake::new(Behavior::default()).await;
	// A file where the directory should be: looking inside it fails, not "absent".
	std::fs::write(crate::remote_routes::dir(fake.data.path()), "").unwrap();
	refused(&fake, &ingress(Proxy::Traefik), "Not a directory").await;
}

#[tokio::test]
async fn an_acme_directory_that_cannot_be_made_leaves_the_running_proxy_alone() {
	let fake = Fake::new(Behavior::default()).await;
	std::fs::write(fake.data.path().join("traefik-acme"), "").unwrap();
	let refusal = fake.ensure(&with_email(Proxy::Traefik)).await;
	assert!(refusal.is_err());
	assert_eq!(fake.touched_the_proxy(), Vec::<String>::new());
}

#[tokio::test]
async fn a_state_directory_that_cannot_be_made_leaves_the_running_proxy_alone() {
	let fake = Fake::new(Behavior::default()).await;
	std::fs::write(fake.data.path().join("podgate"), "").unwrap();
	let refusal = fake.ensure(&ingress(Proxy::Podgate)).await;
	assert!(refusal.is_err());
	assert_eq!(fake.touched_the_proxy(), Vec::<String>::new());
}

#[tokio::test]
async fn a_pull_that_goes_quiet_gives_up_with_the_proxy_untouched() {
	let fake = Fake::new(Behavior {
		image_present: Arc::new(AtomicBool::new(false)),
		pull_hangs: true,
		..Behavior::default()
	})
	.await;
	let limits = PullLimits {
		stall: Duration::from_millis(200),
		total: Duration::from_secs(30),
	};
	let started = Instant::now();
	let err = fake
		.ensure_within(&ingress(Proxy::Podgate), limits)
		.await
		.expect_err("a pull that never answers is given up on")
		.to_string();
	assert!(
		started.elapsed() < Duration::from_secs(5),
		"{:?}",
		started.elapsed()
	);
	assert!(
		err.contains("made no progress for 200ms") && err.contains("running proxy was left alone"),
		"{err}"
	);
	assert_eq!(fake.touched_the_proxy(), Vec::<String>::new());
}

#[tokio::test]
async fn a_pull_that_keeps_reporting_still_ends_at_the_total() {
	let fake = Fake::new(Behavior {
		image_present: Arc::new(AtomicBool::new(false)),
		pull_goes_on: true,
		..Behavior::default()
	})
	.await;
	let limits = PullLimits {
		stall: Duration::from_millis(300),
		total: Duration::from_millis(500),
	};
	let started = Instant::now();
	let err = tokio::time::timeout(
		Duration::from_secs(5),
		pull_missing_within(&fake.podman, "example.test/proxy:1", limits),
	)
	.await
	.expect("a pull that keeps reporting is still ended at the total")
	.expect_err("a pull that never finishes is given up on")
	.to_string();
	assert!(
		started.elapsed() < Duration::from_secs(5),
		"{:?}",
		started.elapsed()
	);
	assert!(err.contains("took longer than 500ms"), "{err}");
}

#[tokio::test]
async fn a_setup_after_a_hung_pull_is_not_blocked_by_it() {
	let present = Arc::new(AtomicBool::new(false));
	let fake = Fake::new(Behavior {
		image_present: present.clone(),
		pull_hangs: true,
		..Behavior::default()
	})
	.await;
	let limits = PullLimits {
		stall: Duration::from_millis(200),
		total: Duration::from_secs(30),
	};
	assert!(
		fake.ensure_within(&ingress(Proxy::Podgate), limits)
			.await
			.is_err()
	);
	// The registry is back (here: the image arrived), and the next setup gets the lock.
	present.store(true, Ordering::SeqCst);
	let _ = tokio::time::timeout(
		Duration::from_secs(10),
		fake.ensure(&ingress(Proxy::Podgate)),
	)
	.await
	.expect("the setup lock was released by the pull that gave up");
	assert!(
		fake.touched_the_proxy()
			.iter()
			.any(|c| c.ends_with("/podkit-traefik")),
		"the second setup went on to replace the proxy: {:?}",
		fake.calls.lock().unwrap()
	);
}
