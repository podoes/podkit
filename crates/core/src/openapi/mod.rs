//! The OpenAPI description of the JSON API, `GET /api/v1/openapi.json`.
//!
//! The document is `crates/core/openapi.json`, committed; `build.rs` compresses it into the
//! binary. It is derived from the router and the handlers' own types, by code that only the
//! `openapi` feature builds (`describe` and, in tests, `spec`), so a release binary carries
//! the file and nothing that made it. After an API change:
//! `PODKIT_BLESS=1 cargo test -p podkit-core --features openapi --lib openapi`.

use std::fmt::Write as _;
use std::io::Read as _;
use std::sync::LazyLock;

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use sha2::{Digest, Sha256};

use crate::state::AppState;

#[cfg(feature = "openapi")]
pub mod describe;

#[cfg(all(test, feature = "openapi"))]
mod client;
#[cfg(all(test, feature = "openapi"))]
mod spec;
#[cfg(all(test, feature = "openapi"))]
mod tests;

/// Marks a handler for the description: `get(api!(list))`. What the handler's signature does
/// not say follows `=>`, as calls on [`describe::Documented`]:
/// `post(api!(create => .status(201))`. `api!(opaque h => …)` is for a handler whose answer
/// type says nothing (`impl IntoResponse`, `Response`). Without the `openapi` feature it is
/// the handler itself.
#[cfg(feature = "openapi")]
macro_rules! api {
	(opaque $h:expr => $($chain:tt)*) => {
		$crate::openapi::describe::opaque($h)$($chain)*
	};
	($h:expr => $($chain:tt)*) => {
		$crate::openapi::describe::of($h)$($chain)*
	};
	($h:expr) => {
		$crate::openapi::describe::of($h)
	};
}

#[cfg(not(feature = "openapi"))]
macro_rules! api {
	(opaque $h:expr => $($chain:tt)*) => {
		$h
	};
	($h:expr => $($chain:tt)*) => {
		$h
	};
	($h:expr) => {
		$h
	};
}

pub(crate) use api;

const GZIPPED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/openapi.json.gz"));

/// Public, as the source is: a client is generated before anybody has a token.
pub fn router() -> Router<AppState> {
	Router::new().route(
		"/api/v1/openapi.json",
		get(api!(opaque serve => .json::<serde_json::Value>())),
	)
}

/// Weak: the plain and the gzipped answer carry the same one.
static ETAG: LazyLock<String> = LazyLock::new(|| {
	let digest = Sha256::digest(GZIPPED);
	let mut tag = String::from("W/\"");
	for byte in &digest[..16] {
		let _ = write!(tag, "{byte:02x}");
	}
	tag + "\""
});

/// Whether `Accept-Encoding` takes gzip: named (or `*`) and not with `q=0`.
fn accepts_gzip(headers: &HeaderMap) -> bool {
	let mut any = None;
	for value in headers.get_all(header::ACCEPT_ENCODING) {
		for part in value.to_str().unwrap_or_default().split(',') {
			let mut params = part.split(';').map(str::trim);
			let coding = params.next().unwrap_or_default();
			let refused = params.any(|p| {
				p.strip_prefix("q=")
					.and_then(|q| q.parse::<f32>().ok())
					.is_some_and(|q| q <= 0.0)
			});
			if coding.eq_ignore_ascii_case("gzip") {
				return !refused;
			}
			if coding == "*" {
				any = Some(!refused);
			}
		}
	}
	any.unwrap_or(false)
}

async fn serve(headers: HeaderMap) -> Response {
	let cached = headers
		.get(header::IF_NONE_MATCH)
		.and_then(|v| v.to_str().ok())
		.is_some_and(|v| {
			v.split(',')
				.map(str::trim)
				.any(|tag| tag == "*" || tag == *ETAG || ETAG.strip_prefix("W/") == Some(tag))
		});
	let common = [
		(header::ETAG, ETAG.as_str()),
		(header::VARY, "accept-encoding"),
		(header::CACHE_CONTROL, "no-cache"),
	];
	if cached {
		return (StatusCode::NOT_MODIFIED, common).into_response();
	}
	let json = (header::CONTENT_TYPE, "application/json");
	if accepts_gzip(&headers) {
		let gzip = (header::CONTENT_ENCODING, "gzip");
		return (common, [json, gzip], GZIPPED).into_response();
	}
	let mut plain = Vec::new();
	match flate2::read::GzDecoder::new(GZIPPED).read_to_end(&mut plain) {
		Ok(_) => (common, [json], plain).into_response(),
		Err(e) => crate::error::ServerError::from(e).into_response(),
	}
}
