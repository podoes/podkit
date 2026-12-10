//! The session cookie. Over HTTPS it is `__Host-session`: the browser accepts that name only
//! with `Secure`, `Path=/` and no `Domain`, so a tenant application on a sibling subdomain
//! cannot plant its own `session` cookie with `Domain=<parent>` at the administrator
//! (session fixation or sign-out). Plain HTTP (an SSH tunnel, a homelab) cannot carry a
//! `Secure` cookie, so there it stays a host-only `session`.
//!
//! The name follows the scheme of the request, and only that name is read: on HTTPS a plain
//! `session` cookie is never a credential, because nothing tells the one podkit set from one
//! a sibling planted. Sessions of the plain name end with the upgrade; people sign in again.
//!
//! Cookies are matched by their exact name, on the raw `Cookie` headers. `tower-cookies`
//! percent-decodes names, so `%5F%5FHost-session` reads as `__Host-session` there, yet to a
//! browser it is another name that a sibling subdomain may set with `Domain=`: the prefix
//! protects nothing if that is read. The session is therefore never read through `tower-cookies`;
//! [`exact_names`] makes the cookies that are (the sign-in steps' `pk_*`) safe the same way.
//! A name that occurs twice is no cookie at all: a planted duplicate must not win, or even
//! shadow the real one.

use std::collections::HashSet;

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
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

/// Every `name=value` pair of every `Cookie` header, as bytes and unparsed: whitespace around
/// the pair is dropped, nothing is decoded. A pair without `=` or with an empty name is no cookie.
fn pairs(headers: &HeaderMap) -> impl Iterator<Item = (&[u8], &[u8])> {
	headers
		.get_all(header::COOKIE)
		.iter()
		.flat_map(|v| v.as_bytes().split(|b| *b == b';'))
		.filter_map(|pair| {
			let pair = pair.trim_ascii();
			let at = pair.iter().position(|b| *b == b'=')?;
			(at > 0).then(|| (&pair[..at], &pair[at + 1..]))
		})
}

/// The value of the cookie called exactly `name`, verbatim. `None` when there is none, when it
/// is empty, or when the name occurs more than once.
pub fn exact<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
	let mut found = None;
	for (n, v) in pairs(headers) {
		if n == name.as_bytes() {
			if found.is_some() {
				return None;
			}
			found = Some(v);
		}
	}
	found
		.filter(|v| !v.is_empty())
		.and_then(|v| std::str::from_utf8(v).ok())
}

/// The token the browser's cookie holds for this request, if any.
pub fn read(headers: &HeaderMap) -> Option<String> {
	exact(headers, name(headers)).map(str::to_owned)
}

/// Removes the session cookie under both names. A removal only matches a cookie with the
/// same name and `Path`, which is how [`issue`] sets it; a browser also refuses to touch a
/// `__Host-` cookie by a `Set-Cookie` that lacks `Secure`, deletions included.
pub fn clear(cookies: &Cookies) {
	cookies.remove(Cookie::build((PLAIN, "")).path("/").build());
	cookies.remove(
		Cookie::build((HOST_PREFIXED, ""))
			.path("/")
			.secure(true)
			.build(),
	);
}

/// The `Cookie` header as `tower-cookies` may read it: without the pairs whose name contains a
/// `%` (a name podkit never sets, which that crate would decode into one it does) and without
/// every pair whose name occurs more than once. `None` when there is nothing to change; an
/// empty header when nothing is left.
fn sanitized(headers: &HeaderMap) -> Option<Vec<u8>> {
	let mut seen = HashSet::new();
	let mut twice = HashSet::new();
	let mut dirty = false;
	for (n, _) in pairs(headers) {
		if n.contains(&b'%') {
			dirty = true;
		} else if !seen.insert(n) {
			twice.insert(n);
		}
	}
	if !dirty && twice.is_empty() {
		return None;
	}
	let mut out = Vec::new();
	for (n, v) in pairs(headers).filter(|(n, _)| !n.contains(&b'%') && !twice.contains(n)) {
		if !out.is_empty() {
			out.extend_from_slice(b"; ");
		}
		out.extend_from_slice(n);
		out.push(b'=');
		out.extend_from_slice(v);
	}
	Some(out)
}

/// Middleware, outside `CookieManagerLayer`: what `tower-cookies` goes on to read is the
/// request's cookies by exact, unique name (see the module docs).
pub async fn exact_names(mut req: Request, next: Next) -> Response {
	if let Some(clean) = sanitized(req.headers()) {
		req.headers_mut().remove(header::COOKIE);
		if let Ok(clean) = HeaderValue::from_bytes(&clean)
			&& !clean.is_empty()
		{
			req.headers_mut().insert(header::COOKIE, clean);
		}
	}
	next.run(req).await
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

	fn with_cookies(values: &[&[u8]]) -> HeaderMap {
		let mut h = HeaderMap::new();
		for v in values {
			h.append(header::COOKIE, HeaderValue::from_bytes(v).unwrap());
		}
		h
	}

	#[test]
	fn a_cookie_is_found_by_its_exact_name_and_its_value_is_not_decoded() {
		let got =
			|values: &[&[u8]]| exact(&with_cookies(values), "__Host-session").map(str::to_owned);
		let some = |v: &str| Some(v.to_owned());
		assert_eq!(got(&[b"__Host-session=abc"]), some("abc"));
		assert_eq!(got(&[b"a=1; __Host-session=abc; b=2"]), some("abc"));
		assert_eq!(got(&[b"a=1", b"__Host-session=abc"]), some("abc"));
		assert_eq!(got(&[b"  __Host-session=abc  "]), some("abc"));
		// The value is taken as it is: no percent-decoding, no unquoting, `=` kept.
		assert_eq!(got(&[b"__Host-session=%41bc"]), some("%41bc"));
		assert_eq!(got(&[b"__Host-session=\"abc\""]), some("\"abc\""));
		assert_eq!(got(&[b"__Host-session=a=b=="]), some("a=b=="));
		// Another name is another cookie: encoded, cased, spaced, prefixed or suffixed.
		for name in [
			"%5F%5FHost-session",
			"%5f%5fhost-session",
			"__Host-sess%69on",
			"%255F%255FHost-session",
			"__host-session",
			"__Host-Session",
			"__Host-session ",
			"x__Host-session",
			"__Host-session2",
			"session",
		] {
			let header = format!("{name}=attacker");
			assert_eq!(got(&[header.as_bytes()]), None, "{name}");
			let header = format!("__Host-session=real; {name}=attacker");
			assert_eq!(got(&[header.as_bytes()]), some("real"), "{name}");
			let header = format!("{name}=attacker; __Host-session=real");
			assert_eq!(got(&[header.as_bytes()]), some("real"), "{name}");
		}
		// Nothing usable: empty value, no `=`, an empty name, no header at all.
		for bad in [&b"__Host-session="[..], b"__Host-session", b"=abc", b""] {
			assert_eq!(got(&[bad]), None, "{bad:?}");
		}
		assert_eq!(got(&[]), None);
		// A value that is not text is no token.
		assert_eq!(got(&[b"__Host-session=\xff\xfe"]), None);
		// And one cookie of that kind does not spoil the others of its header.
		assert_eq!(got(&[b"x=\xff; __Host-session=abc"]), some("abc"));
	}

	#[test]
	fn a_name_that_occurs_twice_is_no_cookie_at_all() {
		let got =
			|values: &[&[u8]]| exact(&with_cookies(values), "__Host-session").map(str::to_owned);
		for values in [
			&[&b"__Host-session=real; __Host-session=planted"[..]][..],
			&[b"__Host-session=planted; __Host-session=real"],
			&[b"__Host-session=real", b"__Host-session=planted"],
			&[b"__Host-session=real; a=1", b"b=2; __Host-session=real"],
			&[b"__Host-session=a; __Host-session=a; __Host-session=a"],
		] {
			assert_eq!(got(values), None, "{values:?}");
		}
	}

	#[test]
	fn the_scheme_picks_the_one_name_that_is_read() {
		let mut https = with_cookies(&[b"session=plain; __Host-session=host"]);
		assert_eq!(
			read(&https),
			Some("plain".to_owned()),
			"no proto header: plain HTTP"
		);
		https.insert("x-forwarded-proto", HeaderValue::from_static("https"));
		assert_eq!(read(&https), Some("host".to_owned()));
		let mut only_plain = with_cookies(&[b"session=plain"]);
		only_plain.insert("x-forwarded-proto", HeaderValue::from_static("https"));
		assert_eq!(read(&only_plain), None);
	}

	fn cleaned(values: &[&[u8]]) -> Option<String> {
		let h = with_cookies(values);
		match sanitized(&h) {
			None => Some(
				h.get_all(header::COOKIE)
					.iter()
					.map(|v| v.to_str().unwrap())
					.collect::<Vec<_>>()
					.join(" | "),
			),
			Some(v) => Some(String::from_utf8(v).unwrap()).filter(|v| !v.is_empty()),
		}
	}

	#[test]
	fn what_tower_cookies_reads_has_no_encoded_name_and_no_repeated_name() {
		// Untouched.
		assert_eq!(cleaned(&[b"a=1; b=2"]).as_deref(), Some("a=1; b=2"));
		// Encoded names and repeated names are dropped, wherever they are.
		assert_eq!(
			cleaned(&[b"pk_2fa=%41; %70k_2fa=planted; a=1"]).as_deref(),
			Some("pk_2fa=%41; a=1")
		);
		assert_eq!(
			cleaned(&[b"pk_2fa=x; a=1", b"pk_2fa=y; b=2"]).as_deref(),
			Some("a=1; b=2"),
			"both copies go, the other cookies and headers merge"
		);
		assert_eq!(cleaned(&[b"%5F%5FHost-session=x"]), None);
		assert_eq!(cleaned(&[b"a=1; a=1"]), None);
	}
}
