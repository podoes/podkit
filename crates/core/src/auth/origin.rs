//! The address people reach podkit at, as the browser sees it. Redirect addresses for
//! identity providers and the `WebAuthn` origin are built from it.

use axum::http::{HeaderMap, Method, header};

use crate::state::Config;

/// `https://podkit.example.com`, without a trailing slash: `PUBLIC_URL` when it is set,
/// else the scheme and host of this request (behind a proxy the scheme is
/// `X-Forwarded-Proto`). A forged `Host` only changes where a sign-in sends the forger.
pub fn external_base(config: &Config, headers: &HeaderMap) -> String {
	if let Some(url) = &config.public_url {
		return url.trim_end_matches('/').to_owned();
	}
	let scheme = if super::routes::reached_over_https(headers) {
		"https"
	} else {
		"http"
	};
	let host = headers
		.get(header::HOST)
		.and_then(|h| h.to_str().ok())
		.filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_graphic()))
		.unwrap_or("localhost");
	format!("{scheme}://{host}")
}

/// Whether a request comes from podkit's own pages: its `Origin` is this site. The expected
/// site is `X-Forwarded-Host` when a proxy sets it, else `Host`, so it works over plain HTTP.
/// A request with no `Origin` (curl, not a browser form) passes unless the browser says it
/// came from another site. The web UI's origin guard and the terminal's WebSocket use it.
pub fn same_origin(headers: &HeaderMap) -> bool {
	let Some(origin) = headers.get(header::ORIGIN) else {
		return !headers
			.get("sec-fetch-site")
			.and_then(|v| v.to_str().ok())
			.is_some_and(|site| site == "cross-site" || site == "same-site");
	};
	let Some(authority) = origin
		.to_str()
		.ok()
		.and_then(|o| o.split_once("://"))
		.map(|(_, authority)| authority)
	else {
		return false;
	};
	let host = headers
		.get("x-forwarded-host")
		.or_else(|| headers.get(header::HOST))
		.and_then(|h| h.to_str().ok())
		.and_then(|h| h.split(',').next())
		.map(str::trim);
	host.is_some_and(|host| host.eq_ignore_ascii_case(authority))
}

/// Whether a request may change something when a browser's cookie authenticated it: it is a
/// read (`GET`, `HEAD`, `OPTIONS`) or it comes from podkit's own pages ([`same_origin`]).
/// `SameSite=Strict` stops other sites but not a sibling subdomain, where other people's
/// applications run, so every cookie-authenticated route (the dashboard's, the JSON API's) asks
/// this, and a request that carries a bearer token instead is not a browser's and does not.
pub fn may_change(method: &Method, headers: &HeaderMap) -> bool {
	matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) || same_origin(headers)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
		let mut h = HeaderMap::new();
		for (k, v) in pairs {
			h.insert(
				axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
				v.parse().unwrap(),
			);
		}
		h
	}

	#[test]
	fn only_the_requested_site_may_change_things() {
		let host = "dash.podkit.chiko.dev";
		let post = |origin: &str| {
			may_change(
				&Method::POST,
				&headers(&[("host", host), ("origin", origin)]),
			)
		};
		assert!(post("https://dash.podkit.chiko.dev"));
		assert!(post("http://DASH.podkit.chiko.dev"));
		assert!(!post("https://evil.podkit.chiko.dev"));
		assert!(!post("https://podkit.chiko.dev"));
		assert!(!post("https://dash.podkit.chiko.dev.evil.com"));
		assert!(!post("https://evil.com/dash.podkit.chiko.dev"));
		assert!(!post("null"));
		assert!(!post(""));
		// Behind a proxy the forwarded host is the site.
		assert!(may_change(
			&Method::POST,
			&headers(&[
				("host", "podkit:8080"),
				("x-forwarded-host", host),
				("origin", "https://dash.podkit.chiko.dev")
			])
		));
		// No Origin: a command line, unless the browser says where it came from.
		assert!(may_change(&Method::POST, &headers(&[("host", host)])));
		for site in ["cross-site", "same-site"] {
			assert!(
				!may_change(
					&Method::POST,
					&headers(&[("host", host), ("sec-fetch-site", site)])
				),
				"{site}"
			);
		}
		assert!(may_change(
			&Method::POST,
			&headers(&[("host", host), ("sec-fetch-site", "same-origin")])
		));
		// Reads are not changes.
		for m in [Method::GET, Method::HEAD, Method::OPTIONS] {
			assert!(may_change(
				&m,
				&headers(&[("host", host), ("origin", "https://evil.com")])
			));
		}
	}
}
