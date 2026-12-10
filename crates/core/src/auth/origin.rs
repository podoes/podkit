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

/// Whether a request comes from podkit's own pages: its `Origin` is this site, scheme
/// included, so an `http://` origin does not pass for an HTTPS deployment (the scheme is
/// `X-Forwarded-Proto`, plain `http` without it, so a proxy in front must send it). The
/// expected host is `X-Forwarded-Host` when a proxy sets it, else `Host`, so it works over plain HTTP.
/// A request with no `Origin` (curl, not a browser form) passes unless the browser says it
/// came from another site. The web UI's origin guard and the terminal's WebSocket use it.
pub fn same_origin(headers: &HeaderMap) -> bool {
	let Some(origin) = headers.get(header::ORIGIN) else {
		return !headers
			.get("sec-fetch-site")
			.and_then(|v| v.to_str().ok())
			.is_some_and(|site| site == "cross-site" || site == "same-site");
	};
	let Some((scheme, authority)) = origin.to_str().ok().and_then(|o| o.split_once("://")) else {
		return false;
	};
	let ours = if super::routes::reached_over_https(headers) {
		"https"
	} else {
		"http"
	};
	if !scheme.eq_ignore_ascii_case(ours) {
		return false;
	}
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

	const HOST: &str = "dash.podkit.chiko.dev";

	fn post(extra: &[(&str, &str)], origin: &str) -> bool {
		let mut pairs = vec![("host", HOST), ("origin", origin)];
		pairs.extend_from_slice(extra);
		may_change(&Method::POST, &headers(&pairs))
	}

	/// Behind the HTTPS proxy: `X-Forwarded-Proto: https`.
	fn on_https(origin: &str) -> bool {
		post(&[("x-forwarded-proto", "https")], origin)
	}

	#[test]
	fn only_the_requested_site_may_change_things() {
		assert!(on_https("https://dash.podkit.chiko.dev"));
		assert!(on_https("https://DASH.podkit.chiko.dev"));
		assert!(!on_https("https://evil.podkit.chiko.dev"));
		assert!(!on_https("https://podkit.chiko.dev"));
		assert!(!on_https("https://dash.podkit.chiko.dev.evil.com"));
		assert!(!on_https("https://evil.com/dash.podkit.chiko.dev"));
		assert!(!on_https("null"));
		assert!(!on_https(""));
		// Behind a proxy the forwarded host is the site.
		assert!(may_change(
			&Method::POST,
			&headers(&[
				("host", "podkit:8080"),
				("x-forwarded-host", HOST),
				("x-forwarded-proto", "https"),
				("origin", "https://dash.podkit.chiko.dev")
			])
		));
		// No Origin: a command line, unless the browser says where it came from.
		assert!(may_change(&Method::POST, &headers(&[("host", HOST)])));
		for site in ["cross-site", "same-site"] {
			assert!(
				!may_change(
					&Method::POST,
					&headers(&[("host", HOST), ("sec-fetch-site", site)])
				),
				"{site}"
			);
		}
		assert!(may_change(
			&Method::POST,
			&headers(&[("host", HOST), ("sec-fetch-site", "same-origin")])
		));
		// Reads are not changes.
		for m in [Method::GET, Method::HEAD, Method::OPTIONS] {
			assert!(may_change(
				&m,
				&headers(&[("host", HOST), ("origin", "https://evil.com")])
			));
		}
	}

	#[test]
	fn the_scheme_of_the_origin_must_be_the_one_the_site_is_reached_with() {
		// An HTTPS deployment refuses a plain-HTTP origin of its own host, which only a
		// network attacker can produce.
		assert!(!on_https("http://dash.podkit.chiko.dev"));
		assert!(!on_https("http://DASH.podkit.chiko.dev"));
		assert!(!on_https("ftp://dash.podkit.chiko.dev"));
		// And the reverse: no proxy header means plain HTTP, so an https Origin is not ours.
		assert!(!post(&[], "https://dash.podkit.chiko.dev"));
		assert!(!post(
			&[("x-forwarded-proto", "http")],
			"https://dash.podkit.chiko.dev"
		));
		// Several proxies: the first hop's proto counts, as for the cookie.
		assert!(post(
			&[("x-forwarded-proto", "https, http")],
			"https://dash.podkit.chiko.dev"
		));
		// Plain HTTP, as through an SSH tunnel, with its port.
		let tunnel = |origin: &str| {
			may_change(
				&Method::POST,
				&headers(&[("host", "127.0.0.1:18080"), ("origin", origin)]),
			)
		};
		assert!(tunnel("http://127.0.0.1:18080"));
		assert!(!tunnel("http://127.0.0.1:18081"));
		assert!(!tunnel("https://127.0.0.1:18080"));
		assert!(!tunnel("http://localhost:18080"));
	}
}
