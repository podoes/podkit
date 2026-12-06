//! The parts of the Cloudflare API v4 a tunnel needs: verify a token, make, configure and delete
//! a tunnel, find the zone of a host, and keep one proxied `CNAME` per tunneled host.
//!
//! Every call goes through [`outbound::Outbound`], with the account's token as a bearer. A
//! Cloudflare failure comes back as [`ServerError::Cloudflare`] carrying Cloudflare's own message.

use axum::http::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::ServerError;

/// The longest answer read; every call here answers a few kilobytes.
const MAX_BODY: usize = 1 << 20;

pub struct Client<'a> {
	pub outbound: &'a outbound::Outbound,
	/// `https://api.cloudflare.com/client/v4`, without a trailing slash.
	pub base: &'a str,
	pub token: &'a str,
}

#[derive(Deserialize)]
struct Envelope {
	#[serde(default)]
	success: bool,
	#[serde(default)]
	errors: Vec<Problem>,
	#[serde(default)]
	result: Value,
}

#[derive(Deserialize)]
struct Problem {
	message: String,
}

/// A tunnel as Cloudflare returns it when it is made.
#[derive(Deserialize)]
struct Tunnel {
	id: String,
}

#[derive(Deserialize)]
struct Zone {
	id: String,
}

#[derive(Deserialize)]
struct Record {
	id: String,
}

fn cloudflare(message: impl Into<String>) -> ServerError {
	ServerError::Cloudflare(message.into())
}

fn active(status: &str) -> Result<(), ServerError> {
	if status == "active" {
		Ok(())
	} else {
		Err(cloudflare(format!("the token is {status}")))
	}
}

/// Every name `host` can be a record in the zone of, longest first: `a.b.example.com`,
/// `b.example.com`, `example.com`. The bare top-level domain is never a zone.
fn suffixes(host: &str) -> impl Iterator<Item = &str> {
	let labels = host.matches('.').count();
	(0..labels).scan(host, |rest, _| {
		let current = *rest;
		*rest = current.split_once('.').map_or("", |(_, tail)| tail);
		Some(current)
	})
}

impl Client<'_> {
	async fn call(
		&self,
		method: Method,
		path: &str,
		query: &[(&str, &str)],
		body: Option<Value>,
	) -> Result<Value, ServerError> {
		let mut url = url::Url::parse(&format!("{}{path}", self.base))
			.map_err(|_| cloudflare("the Cloudflare API address is not valid"))?;
		url.query_pairs_mut().extend_pairs(query);
		let mut request = self
			.outbound
			.request_url(method, url)
			.await
			.map_err(|_| cloudflare("Cloudflare could not be reached from this server."))?
			.bearer_auth(self.token);
		if let Some(body) = body {
			request = request.json(&body);
		}
		let response = request.send().await.map_err(|e| {
			tracing::warn!("Cloudflare request failed: {}", e.without_url());
			cloudflare("Cloudflare could not be reached.")
		})?;
		let status = response.status();
		let bytes = outbound::read_capped(response, MAX_BODY)
			.await
			.map_err(|_| cloudflare("Cloudflare's answer could not be read."))?;
		let envelope: Envelope = serde_json::from_slice(&bytes)
			.map_err(|_| cloudflare(format!("Cloudflare answered {status}.")))?;
		if status.is_success() && envelope.success {
			return Ok(envelope.result);
		}
		let message = envelope
			.errors
			.iter()
			.map(|p| p.message.as_str())
			.collect::<Vec<_>>()
			.join("; ");
		Err(cloudflare(if message.is_empty() {
			format!("Cloudflare answered {status}.")
		} else {
			message
		}))
	}

	async fn typed<T: serde::de::DeserializeOwned>(
		&self,
		method: Method,
		path: &str,
		query: &[(&str, &str)],
		body: Option<Value>,
	) -> Result<T, ServerError> {
		serde_json::from_value(self.call(method, path, query, body).await?)
			.map_err(|_| cloudflare("Cloudflare's answer was not what was expected."))
	}

	/// Whether the token is an active API token. An account-owned token verifies at the account's
	/// endpoint and a user-owned one at `/user/tokens/verify`; each is refused by the other's.
	pub async fn verify(&self, account: &str) -> Result<(), ServerError> {
		let first = match self
			.token_status(&format!("/accounts/{account}/tokens/verify"))
			.await
		{
			Ok(status) => return active(&status),
			Err(ServerError::Cloudflare(message)) => message,
			Err(e) => return Err(e),
		};
		match self.token_status("/user/tokens/verify").await {
			Ok(status) => active(&status),
			Err(ServerError::Cloudflare(second)) if second == first => Err(cloudflare(second)),
			Err(ServerError::Cloudflare(second)) => Err(cloudflare(format!("{first}; {second}"))),
			Err(e) => Err(e),
		}
	}

	async fn token_status(&self, path: &str) -> Result<String, ServerError> {
		#[derive(Deserialize)]
		struct Verified {
			status: String,
		}
		let verified: Verified = self.typed(Method::GET, path, &[], None).await?;
		Ok(verified.status)
	}

	/// Makes a tunnel whose routes Cloudflare keeps (`config_src: cloudflare`), returns its id.
	pub async fn create_tunnel(&self, account: &str, name: &str) -> Result<String, ServerError> {
		let tunnel: Tunnel = self
			.typed(
				Method::POST,
				&format!("/accounts/{account}/cfd_tunnel"),
				&[],
				Some(json!({ "name": name, "config_src": "cloudflare" })),
			)
			.await?;
		Ok(tunnel.id)
	}

	/// The token `cloudflared` runs the tunnel with.
	pub async fn tunnel_token(&self, account: &str, tunnel: &str) -> Result<String, ServerError> {
		self.typed(
			Method::GET,
			&format!("/accounts/{account}/cfd_tunnel/{tunnel}/token"),
			&[],
			None,
		)
		.await
	}

	/// Replaces the tunnel's routes: each of `hosts` to `service`, and everything else 404.
	pub async fn configure(
		&self,
		account: &str,
		tunnel: &str,
		hosts: &[String],
		service: &str,
	) -> Result<(), ServerError> {
		let mut ingress: Vec<Value> = hosts
			.iter()
			.map(|host| json!({ "hostname": host, "service": service }))
			.collect();
		ingress.push(json!({ "service": "http_status:404" }));
		self.call(
			Method::PUT,
			&format!("/accounts/{account}/cfd_tunnel/{tunnel}/configurations"),
			&[],
			Some(json!({ "config": { "ingress": ingress } })),
		)
		.await
		.map(drop)
	}

	/// Deletes the tunnel; it must have no connection left.
	pub async fn delete_tunnel(&self, account: &str, tunnel: &str) -> Result<(), ServerError> {
		self.call(
			Method::DELETE,
			&format!("/accounts/{account}/cfd_tunnel/{tunnel}"),
			&[],
			None,
		)
		.await
		.map(drop)
	}

	/// The id of the zone `host` is in: the longest suffix of it that the account has a zone for.
	pub async fn zone(&self, host: &str) -> Result<String, ServerError> {
		for name in suffixes(host) {
			let zones: Vec<Zone> = self
				.typed(Method::GET, "/zones", &[("name", name)], None)
				.await?;
			if let Some(zone) = zones.into_iter().next() {
				return Ok(zone.id);
			}
		}
		Err(ServerError::Validation(format!(
			"No zone for {host} in this Cloudflare account."
		)))
	}

	/// Makes `host` a proxied `CNAME` to the tunnel, or repoints the record it already has.
	pub async fn point(&self, zone: &str, host: &str, tunnel: &str) -> Result<(), ServerError> {
		let target = format!("{tunnel}.cfargotunnel.com");
		let body =
			json!({ "type": "CNAME", "name": host, "content": target, "proxied": true, "ttl": 1 });
		let path = format!("/zones/{zone}/dns_records");
		match self.record(zone, host).await? {
			Some(id) => self
				.call(Method::PUT, &format!("{path}/{id}"), &[], Some(body))
				.await
				.map(drop),
			None => self
				.call(Method::POST, &path, &[], Some(body))
				.await
				.map(drop),
		}
	}

	/// Removes the record of `host`; one that is not there is fine.
	pub async fn unpoint(&self, zone: &str, host: &str) -> Result<(), ServerError> {
		if let Some(id) = self.record(zone, host).await? {
			self.call(
				Method::DELETE,
				&format!("/zones/{zone}/dns_records/{id}"),
				&[],
				None,
			)
			.await?;
		}
		Ok(())
	}

	async fn record(&self, zone: &str, host: &str) -> Result<Option<String>, ServerError> {
		let records: Vec<Record> = self
			.typed(
				Method::GET,
				&format!("/zones/{zone}/dns_records"),
				&[("type", "CNAME"), ("name", host)],
				None,
			)
			.await?;
		Ok(records.into_iter().next().map(|r| r.id))
	}
}

#[cfg(test)]
mod tests {
	use super::suffixes;

	#[test]
	fn a_host_is_looked_up_under_its_longest_suffix_first_and_never_a_bare_tld() {
		assert_eq!(
			suffixes("a.b.example.com").collect::<Vec<_>>(),
			["a.b.example.com", "b.example.com", "example.com"]
		);
		assert_eq!(suffixes("example.com").collect::<Vec<_>>(), ["example.com"]);
		assert_eq!(suffixes("localhost").count(), 0);
	}
}
