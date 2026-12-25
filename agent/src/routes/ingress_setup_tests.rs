use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode, Uri};
use tokio::sync::Notify;

use crate::podman::Podman;
use crate::supervisor::Supervisor;
use crate::{Ctx, routes};

/// Tells when the proxy setup reached Podman after its first container removal: the removal
/// of the podgate provider waits for `release`, and `dropped` fires if the request that
/// asked for it is given up while it waits.
struct Gate {
	removing: Notify,
	release: Notify,
	dropped: Notify,
	created: Notify,
}

struct Dropped(Arc<Gate>);

impl Drop for Dropped {
	fn drop(&mut self) {
		self.0.dropped.notify_one();
	}
}

/// The agent's router, served on a TCP port, over a Podman socket that `podman` answers.
async fn agent_over(podman: axum::Router) -> (std::net::SocketAddr, tempfile::TempDir) {
	let dir = tempfile::tempdir().unwrap();
	let socket = dir.path().join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, podman).await.unwrap() });
	let podman = Podman::connect(&socket.display().to_string()).unwrap();
	let supervisor = Supervisor::start(podman.clone(), dir.path()).await;
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: dir.path().to_path_buf(),
		podman_socket: String::new(),
		supervisor,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
	(addr, dir)
}

#[tokio::test]
async fn two_proxy_setups_at_once_run_one_after_the_other() {
	outbound::install_ring_provider();
	let now = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let (seen_now, seen_most) = (now.clone(), most.clone());
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
		let (now, most) = (seen_now.clone(), seen_most.clone());
		async move {
			let path = uri.path();
			if path.ends_with("/containers/json") {
				return (StatusCode::OK, "[]".to_owned());
			}
			if method == Method::DELETE && path.ends_with("/podkit-podgate-provider") {
				let at_once = now.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
				most.fetch_max(at_once, std::sync::atomic::Ordering::SeqCst);
				tokio::time::sleep(Duration::from_millis(150)).await;
				now.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
				return (StatusCode::NO_CONTENT, String::new());
			}
			if method == Method::POST && path.ends_with("/networks/create") {
				return (StatusCode::OK, r#"{"Id":"n","Warning":""}"#.to_owned());
			}
			if path.contains("/images/") && path.ends_with("/json") {
				return (StatusCode::OK, r#"{"Id":"sha256:0"}"#.to_owned());
			}
			(StatusCode::NOT_FOUND, "{}".to_owned())
		}
	});
	let (addr, _dir) = agent_over(app).await;
	let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
	let post = || {
		let ingress = ingress.clone();
		async move {
			reqwest::Client::new()
				.post(format!("http://{addr}/v1/ingress/ensure"))
				.json(&ingress)
				.send()
				.await
		}
	};
	let _ = tokio::join!(post(), post());
	assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_proxy_image_that_cannot_be_pulled_leaves_the_running_proxy_alone() {
	outbound::install_ring_provider();
	let removed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
	let seen = removed.clone();
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
		let seen = seen.clone();
		async move {
			let path = uri.path().to_owned();
			if method == Method::DELETE {
				seen.lock().unwrap().push(path);
				return (StatusCode::NO_CONTENT, String::new());
			}
			if path.contains("/images/create") {
				return (
					StatusCode::INTERNAL_SERVER_ERROR,
					"registry down".to_owned(),
				);
			}
			(StatusCode::NOT_FOUND, "{}".to_owned())
		}
	});
	let (addr, _dir) = agent_over(app).await;
	let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
	let status = reqwest::Client::new()
		.post(format!("http://{addr}/v1/ingress/ensure"))
		.json(&ingress)
		.send()
		.await
		.unwrap()
		.status();
	assert_eq!(status, 500);
	assert_eq!(*removed.lock().unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_proxy_setup_the_caller_gave_up_on_still_reaches_the_new_proxy() {
	outbound::install_ring_provider();
	let gate = Arc::new(Gate {
		removing: Notify::new(),
		release: Notify::new(),
		dropped: Notify::new(),
		created: Notify::new(),
	});
	let seen = gate.clone();
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
		let gate = seen.clone();
		async move {
			let path = uri.path();
			if method == Method::DELETE && path.ends_with("/podkit-podgate-provider") {
				let _guard = Dropped(gate.clone());
				gate.removing.notify_one();
				gate.release.notified().await;
				return (StatusCode::NO_CONTENT, String::new());
			}
			if path.ends_with("/containers/create") {
				gate.created.notify_one();
			}
			if method == Method::POST && path.ends_with("/networks/create") {
				return (StatusCode::OK, r#"{"Id":"n","Warning":""}"#.to_owned());
			}
			if path.ends_with("/containers/json") {
				return (StatusCode::OK, "[]".to_owned());
			}
			if path.contains("/images/") && path.ends_with("/json") {
				return (StatusCode::OK, r#"{"Id":"sha256:0"}"#.to_owned());
			}
			(StatusCode::NOT_FOUND, "{}".to_owned())
		}
	});
	let (addr, _dir) = agent_over(app).await;
	let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
	let request = tokio::spawn(async move {
		reqwest::Client::new()
			.post(format!("http://{addr}/v1/ingress/ensure"))
			.json(&ingress)
			.send()
			.await
	});
	gate.removing.notified().await;
	request.abort();
	let _ = request.await;
	// A handler that is going to be dropped is dropped within this time.
	let given_up = tokio::time::timeout(Duration::from_millis(300), gate.dropped.notified())
		.await
		.is_ok();
	gate.release.notify_one();
	assert!(!given_up, "the setup stopped when the caller went away");
	tokio::time::timeout(Duration::from_secs(10), gate.created.notified())
		.await
		.expect("the setup went on to create the new proxy after the removal");
}

#[tokio::test]
async fn the_status_sync_does_not_queue_behind_a_setup_that_is_running() {
	outbound::install_ring_provider();
	let gate = Arc::new(Gate {
		removing: Notify::new(),
		release: Notify::new(),
		dropped: Notify::new(),
		created: Notify::new(),
	});
	let seen = gate.clone();
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
		let gate = seen.clone();
		async move {
			let path = uri.path();
			if path.ends_with("/containers/json") {
				return (StatusCode::OK, "[]".to_owned());
			}
			if method == Method::DELETE && path.ends_with("/podkit-podgate-provider") {
				gate.removing.notify_one();
				gate.release.notified().await;
				return (StatusCode::NO_CONTENT, String::new());
			}
			if method == Method::POST && path.ends_with("/networks/create") {
				return (StatusCode::OK, r#"{"Id":"n","Warning":""}"#.to_owned());
			}
			if path.contains("/images/") && path.ends_with("/json") {
				return (StatusCode::OK, r#"{"Id":"sha256:0"}"#.to_owned());
			}
			(StatusCode::NOT_FOUND, "{}".to_owned())
		}
	});
	let (addr, _dir) = agent_over(app).await;
	let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
	let first = {
		let ingress = ingress.clone();
		tokio::spawn(async move {
			reqwest::Client::new()
				.post(format!("http://{addr}/v1/ingress/ensure"))
				.json(&ingress)
				.send()
				.await
		})
	};
	gate.removing.notified().await;
	let sweep = reqwest::Client::new()
		.post(format!("http://{addr}/v1/ingress/ensure?if_idle=true"))
		.timeout(Duration::from_secs(5))
		.json(&ingress)
		.send()
		.await;
	// Whatever the sweep got, let the setups go (a sweep that queued would be a second one):
	// the lock is process wide, and a setup left holding it stops the other tests.
	gate.release.notify_one();
	let _ = first.await;
	gate.release.notify_one();
	let sweep = sweep.expect("the sweep was answered at once, not queued behind the setup");
	assert_eq!(sweep.status(), 409);
	assert_eq!(
		sweep.json::<proto::ErrorBody>().await.unwrap().error,
		proto::INGRESS_SETUP_BUSY
	);
}
