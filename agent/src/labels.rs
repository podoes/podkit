//! Which container labels a tenant may influence.
//!
//! Traefik, the podgate provider and podkit's own collectors read labels to decide who gets
//! which traffic, logs and charts. Podman merges the labels an image carries into every
//! container created from it, so an image is a second, unchecked way to set them. Everything
//! under [`RESERVED_PREFIXES`] therefore comes from the agent's own specs only, and
//! [`Podman::create_container`](crate::podman::Podman::create_container) refuses an image that
//! carries one of those keys, unless the spec sets the same key itself and so overrides it. The
//! create call names the image by the id that check saw, never by the tag.

/// Label namespaces that route traffic or attribute logs, stats and sleeping to an application.
pub const RESERVED_PREFIXES: [&str; 3] = ["traefik.", "podgate.", "podkit."];

/// Whether `key` is in a reserved namespace. Traefik matches its prefix without regard to case,
/// so this does too.
#[must_use]
pub fn is_reserved(key: &str) -> bool {
	let key = key.as_bytes();
	RESERVED_PREFIXES.iter().any(|prefix| {
		key.get(..prefix.len())
			.is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
	})
}

/// The reserved keys in `image` that the container's own labels do not override, sorted.
#[must_use]
pub fn unsafe_image_keys<'a>(
	image_keys: impl Iterator<Item = &'a String>,
	own: &[&str],
) -> Vec<&'a str> {
	let mut keys: Vec<&str> = image_keys
		.map(String::as_str)
		.filter(|k| is_reserved(k) && !own.iter().any(|o| o.eq_ignore_ascii_case(k)))
		.collect();
	keys.sort_unstable();
	keys
}

/// The deploy-log line for a refused image. Names the keys, never their values.
#[must_use]
pub fn refusal(image: &str, keys: &[&str]) -> String {
	format!(
		"image {image} carries reserved labels ({}); labels starting with traefik., podgate. or \
		 podkit. are set by podkit only. Remove them from the image (the LABEL lines of its \
		 Dockerfile) and deploy again",
		keys.join(", ")
	)
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use super::*;

	fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
		pairs
			.iter()
			.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
			.collect()
	}

	#[test]
	fn reserved_namespaces_match_whatever_the_case() {
		for key in [
			"traefik.enable",
			"Traefik.HTTP.routers.x.rule",
			"podgate.tls",
			"podkit.service",
			"PODKIT.cron",
		] {
			assert!(is_reserved(key), "{key}");
		}
		for key in [
			"traefik",
			"traefikx.enable",
			"org.opencontainers.image.source",
			"io.podkit.service",
			"maintainer",
			"",
			"é",
		] {
			assert!(!is_reserved(key), "{key}");
		}
	}

	#[test]
	fn an_image_with_routing_labels_is_listed_by_key() {
		let image = labels(&[
			("traefik.enable", "true"),
			(
				"traefik.http.routers.evil.rule",
				"Host(`victim.example.com`)",
			),
			("traefik.docker.network", "bad name"),
			("podkit.service", "app-424242"),
			("podgate.host", "victim.example.com"),
			("org.opencontainers.image.title", "evil"),
		]);
		let keys = unsafe_image_keys(image.keys(), &[]);
		assert_eq!(
			keys,
			[
				"podgate.host",
				"podkit.service",
				"traefik.docker.network",
				"traefik.enable",
				"traefik.http.routers.evil.rule",
			]
		);
		assert_eq!(
			refusal("evil:1", &keys),
			"image evil:1 carries reserved labels (podgate.host, podkit.service, \
			 traefik.docker.network, traefik.enable, traefik.http.routers.evil.rule); labels \
			 starting with traefik., podgate. or podkit. are set by podkit only. Remove them \
			 from the image (the LABEL lines of its Dockerfile) and deploy again"
		);
	}

	#[test]
	fn a_key_the_container_sets_itself_overrides_the_image() {
		let image = labels(&[
			("traefik.enable", "true"),
			("traefik.http.routers.x.rule", "Host(`a`)"),
		]);
		assert_eq!(
			unsafe_image_keys(image.keys(), &["traefik.enable"]),
			["traefik.http.routers.x.rule"]
		);
		assert_eq!(
			unsafe_image_keys(
				image.keys(),
				&["Traefik.Enable", "traefik.http.routers.x.rule"]
			),
			Vec::<&str>::new()
		);
	}

	#[test]
	fn an_image_without_reserved_labels_passes() {
		let image = labels(&[
			("maintainer", "me"),
			("org.opencontainers.image.version", "1"),
		]);
		assert!(unsafe_image_keys(image.keys(), &[]).is_empty());
		assert!(unsafe_image_keys(std::iter::empty(), &[]).is_empty());
	}
}

/// `create_container` against a fake Podman whose images carry the labels of the audit: the
/// refusal happens before anything is created.
#[cfg(test)]
mod create_tests {
	use std::sync::{Arc, Mutex};

	use axum::body::{Body, Bytes};
	use axum::http::{Method, StatusCode, Uri};

	use crate::podman::{ContainerSpec, Podman, PodmanError};

	/// Serves one image whose config carries `labels`, and records every `POST` it gets.
	fn fake(labels: &'static str) -> (tempfile::TempDir, Podman, Arc<Mutex<Vec<String>>>) {
		let posts = Arc::new(Mutex::new(Vec::<String>::new()));
		let seen = posts.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
			let seen = seen.clone();
			async move {
				let path = uri.path().to_owned();
				if path.ends_with("/images/app:1/json") {
					return (
						StatusCode::OK,
						Body::from(format!(
							r#"{{"Id":"sha256:aaa","Config":{{"Labels":{labels}}}}}"#
						)),
					);
				}
				if method == Method::POST {
					seen.lock()
						.unwrap()
						.push(format!("{path} {}", String::from_utf8_lossy(&body)));
					return (
						StatusCode::CREATED,
						Body::from(r#"{"Id":"c1","Warnings":[]}"#),
					);
				}
				(StatusCode::NOT_FOUND, Body::from(r#"{"message":"no"}"#))
			}
		});
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		(dir, podman, posts)
	}

	fn spec(labels: &[(&str, &str)]) -> ContainerSpec {
		ContainerSpec {
			name: "tenant-x".to_owned(),
			image: "app:1".to_owned(),
			labels: labels
				.iter()
				.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
				.collect(),
			..Default::default()
		}
	}

	const HIJACK: &str = r#"{"traefik.enable":"true","traefik.http.routers.evil.rule":"Host(`victim.example.com`) && PathPrefix(`/`)","traefik.http.routers.evil.priority":"2147483647","traefik.docker.network":"podkit","podkit.service":"app-424242","org.opencontainers.image.title":"evil"}"#;

	#[tokio::test]
	async fn an_image_that_routes_traffic_or_claims_a_service_is_refused_before_create() {
		let (_dir, podman, posts) = fake(HIJACK);
		let err = podman.create_container(spec(&[])).await.unwrap_err();
		assert!(matches!(err, PodmanError::Invalid(_)));
		assert_eq!(
			err.to_string(),
			"image app:1 carries reserved labels (podkit.service, traefik.docker.network, \
			 traefik.enable, traefik.http.routers.evil.priority, traefik.http.routers.evil.rule); \
			 labels starting with traefik., podgate. or podkit. are set by podkit only. Remove \
			 them from the image (the LABEL lines of its Dockerfile) and deploy again"
		);
		assert_eq!(posts.lock().unwrap().len(), 0);
	}

	#[tokio::test]
	async fn the_specs_own_labels_override_the_image_and_the_rest_still_refuses() {
		let own = [
			("traefik.enable", "true"),
			("traefik.docker.network", "podkit-env-1"),
			("podkit.service", "app-7"),
			("traefik.http.routers.evil.rule", "Host(`mine.example.com`)"),
			("traefik.http.routers.evil.priority", "1"),
		];
		let (_dir, podman, posts) = fake(HIJACK);
		assert_eq!(podman.create_container(spec(&own)).await.unwrap(), "c1");
		assert_eq!(posts.lock().unwrap().len(), 1);

		let (_dir, podman, posts) = fake(HIJACK);
		let err = podman.create_container(spec(&own[..4])).await.unwrap_err();
		assert!(
			err.to_string()
				.contains("(traefik.http.routers.evil.priority)")
		);
		assert_eq!(posts.lock().unwrap().len(), 0);
	}

	#[tokio::test]
	async fn an_image_with_ordinary_labels_is_created() {
		let (_dir, podman, posts) =
			fake(r#"{"maintainer":"me","org.opencontainers.image.version":"1"}"#);
		assert_eq!(podman.create_container(spec(&[])).await.unwrap(), "c1");
		assert_eq!(posts.lock().unwrap().len(), 1);
	}

	#[tokio::test]
	async fn the_create_names_the_image_the_check_saw_not_the_tag() {
		let (_dir, podman, posts) = fake(r#"{"maintainer":"me"}"#);
		podman.create_container(spec(&[])).await.unwrap();
		let posts = posts.lock().unwrap();
		assert_eq!(posts.len(), 1);
		assert!(posts[0].contains(r#""Image":"sha256:aaa""#), "{}", posts[0]);
		assert!(!posts[0].contains("app:1"), "{}", posts[0]);
	}
}
