//! The routes of a router, read from the router itself, so a list of them cannot go stale.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use tower::ServiceExt;

/// Every path of the router, as it was registered (`/api/v1/teams/{team_id}/…`). The `Debug`
/// output of axum's router lists them all; its users assert on known paths, so a change of
/// that output fails them.
#[must_use]
pub fn paths(router: &Router) -> Vec<String> {
	let debug = format!("{router:?}");
	let mut found: Vec<String> = debug
		.split('"')
		.skip(1)
		.step_by(2)
		.filter(|s| s.starts_with('/'))
		.map(str::to_owned)
		.collect();
	found.sort();
	found.dedup();
	found
}

/// The methods `uri` answers to: what axum names in the `Allow` header of its refusal of a
/// method no route has. `HEAD` comes with `GET` and is left out.
pub async fn methods(router: &Router, uri: &str) -> Vec<String> {
	let request = Request::builder()
		.method("TRACE")
		.uri(uri)
		.body(Body::empty())
		.unwrap();
	let response = router.clone().oneshot(request).await.unwrap();
	response
		.headers()
		.get(header::ALLOW)
		.and_then(|v| v.to_str().ok())
		.unwrap_or_default()
		.split(',')
		.filter(|m| !m.is_empty() && *m != "HEAD")
		.map(str::to_owned)
		.collect()
}

/// `path` with every `{name}` replaced by `value(name)`.
#[must_use]
pub fn fill(path: &str, value: impl Fn(&str) -> String) -> String {
	let mut out = String::new();
	let mut rest = path;
	while let Some((before, after)) = rest.split_once('{') {
		let (name, after) = after.split_once('}').expect("a closed path parameter");
		out.push_str(before);
		out.push_str(&value(name));
		rest = after;
	}
	out.push_str(rest);
	out
}
