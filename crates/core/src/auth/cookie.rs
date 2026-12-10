//! The session cookie. Over HTTPS it is `__Host-session`: the browser accepts that name only
//! with `Secure`, `Path=/` and no `Domain`, so a tenant application on a sibling subdomain
//! cannot plant its own `session` cookie with `Domain=<parent>` at the administrator
//! (session fixation or sign-out). Plain HTTP (an SSH tunnel, a homelab) cannot carry a
//! `Secure` cookie, so there it stays a host-only `session`.
//!
//! The name follows the scheme of the request, and only that name is read: on HTTPS a plain
//! `session` cookie is never a credential, because nothing tells the one podkit set from one
//! a sibling planted. Sessions of the plain name end with the upgrade; people sign in again.

use axum::http::HeaderMap;
use tower_cookies::{Cookie, Cookies, cookie::SameSite};

use super::routes::reached_over_https;
use super::session;

const PLAIN: &str = "session";
const HOST_PREFIXED: &str = "__Host-session";

fn name(headers: &HeaderMap) -> &'static str {
	if reached_over_https(headers) {
		HOST_PREFIXED
	} else {
		PLAIN
	}
}

/// The cookie that carries a session started for this request.
fn issue(headers: &HeaderMap, token: &str) -> Cookie<'static> {
	let https = reached_over_https(headers);
	Cookie::build((name(headers), token.to_owned()))
		.http_only(true)
		.secure(https)
		.same_site(SameSite::Strict)
		.max_age(session::SESSION_TTL)
		.path("/")
		.build()
}

/// Sets the session cookie for a sign-in. On HTTPS it also drops a plain-named cookie the
/// browser may still hold from before the rename.
pub fn start(cookies: &Cookies, headers: &HeaderMap, token: &str) {
	if reached_over_https(headers) {
		cookies.remove(Cookie::build((PLAIN, "")).path("/").build());
	}
	cookies.add(issue(headers, token));
}

/// The token the browser's cookie holds for this request, if any.
pub fn read(cookies: &Cookies, headers: &HeaderMap) -> Option<String> {
	cookies.get(name(headers)).map(|c| c.value().to_owned())
}

/// Removes the session cookie under both names. A removal only matches a cookie with the
/// same name and `Path`, which is how [`issue`] sets it.
pub fn clear(cookies: &Cookies) {
	for name in [PLAIN, HOST_PREFIXED] {
		cookies.remove(Cookie::build((name, "")).path("/").build());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn headers(https: bool) -> HeaderMap {
		let mut h = HeaderMap::new();
		if https {
			h.insert("x-forwarded-proto", "https".parse().unwrap());
		}
		h
	}

	#[test]
	fn https_gets_a_host_prefixed_cookie_that_a_sibling_could_not_have_set() {
		let c = issue(&headers(true), "tok").to_string();
		assert_eq!(
			c,
			format!(
				"__Host-session=tok; HttpOnly; SameSite=Strict; Secure; Path=/; Max-Age={}",
				session::SESSION_TTL.whole_seconds()
			)
		);
		assert!(!c.contains("Domain"));
	}

	#[test]
	fn plain_http_keeps_a_host_only_cookie_without_secure() {
		let c = issue(&headers(false), "tok").to_string();
		assert!(
			c.starts_with("session=tok; HttpOnly; SameSite=Strict; Path=/"),
			"{c}"
		);
		assert!(!c.contains("Secure") && !c.contains("Domain"), "{c}");
	}
}
