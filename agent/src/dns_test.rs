//! Tests a DNS provider the way an ACME order would use it: publish a TXT record
//! `_acme-challenge-podkit-test.<zone>` with a random value, see it on the name server, remove
//! it, and see that it is gone. Runs where the credentials are (`POST
//! /v1/dns-providers/{id}/test`), so the secret never leaves the server.
//!
//! A step that fails says why in words and ends the test; the record is removed whenever it was
//! published, and `left_behind` says when that could not be confirmed.
//!
//! - **RFC 2136** asks the provider's name server for the zone's SOA, sends a TSIG-signed
//!   UPDATE, and reads the record back from the same server with a plain query.
//! - **Webhook** calls `<url>/present` and `<url>/cleanup` as the proxy of the server would. A
//!   webhook names no name server, so what it published is not looked for.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use proto::{
	DnsConfig, DnsTestReport, DnsTestRequest, DnsTestStatus, DnsTestStep, DnsTestStepKind, Proxy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};

use crate::dns::{self, Loaded};
use crate::dns_wire::{self as wire, Algorithm, Answer, Key};

/// The label under the zone: it is never an order's, so a test cannot disturb one.
const LABEL: &str = "_acme-challenge-podkit-test";
/// One call to a name server or a webhook.
const CALL: Duration = Duration::from_secs(8);
/// How long a record may take to show on, or leave, the name server.
const SETTLE: Duration = Duration::from_secs(15);
const MAX_ANSWER: usize = 65_535;

/// What to say about a provider the test cannot start for.
#[derive(Debug)]
pub enum Refused {
	/// The server does not hold the provider.
	NotHeld,
	/// The request or the stored settings cannot be used.
	Invalid(String),
}

fn random_value() -> String {
	let mut bytes = [0u8; 32];
	// A failing system random source is a broken host; the value is only a label to find.
	let _ = getrandom::fill(&mut bytes);
	base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_secs())
}

fn step(kind: DnsTestStepKind, status: DnsTestStatus, detail: impl Into<String>) -> DnsTestStep {
	DnsTestStep {
		step: kind,
		status,
		detail: detail.into(),
	}
}

fn ok(kind: DnsTestStepKind, detail: impl Into<String>) -> DnsTestStep {
	step(kind, DnsTestStatus::Ok, detail)
}

fn failed(kind: DnsTestStepKind, detail: impl Into<String>) -> DnsTestStep {
	step(kind, DnsTestStatus::Failed, detail)
}

fn skipped(kind: DnsTestStepKind, detail: impl Into<String>) -> DnsTestStep {
	step(kind, DnsTestStatus::Skipped, detail)
}

/// Runs the test of provider `id`.
///
/// # Errors
/// [`Refused`] when the server does not hold the provider or the zone cannot be used.
pub async fn run(
	data_dir: &Path,
	http: &reqwest::Client,
	id: i64,
	req: &DnsTestRequest,
) -> Result<DnsTestReport, Refused> {
	let loaded = dns::load(data_dir, id).map_err(|_| Refused::NotHeld)?;
	let zone = req.zone.trim().trim_end_matches('.').to_ascii_lowercase();
	if zone.is_empty() || wire::encode_name(&zone).is_err() {
		return Err(Refused::Invalid(format!("{} is not a zone", req.zone)));
	}
	let record = format!("{LABEL}.{zone}");
	let value = random_value();
	let secret = if loaded.has_secret {
		std::fs::read_to_string(dns::secret_path(data_dir, id))
			.map(|s| s.trim().to_owned())
			.map_err(|e| Refused::Invalid(format!("the secret cannot be read ({e})")))?
	} else {
		String::new()
	};
	let steps = match &loaded.config {
		DnsConfig::Rfc2136 {
			server,
			key_name,
			algorithm,
		} => {
			let key = rfc2136_key(key_name, algorithm, &secret).map_err(Refused::Invalid)?;
			Rfc2136 { server, key }.run(&record, &value).await
		}
		DnsConfig::Webhook { url } => {
			Webhook {
				http,
				url,
				secret: loaded.has_secret.then_some(secret.as_str()),
				proxy: req.proxy,
			}
			.run(&record, &value)
			.await
		}
	};
	Ok(finish(&loaded, record, value, steps))
}

fn rfc2136_key(name: &str, algorithm: &str, secret: &str) -> Result<Key, String> {
	let secret = base64::engine::general_purpose::STANDARD
		.decode(secret.trim())
		.map_err(|_| "the TSIG secret is not base64".to_owned())?;
	Ok(Key {
		name: name.to_owned(),
		algorithm: Algorithm::parse(algorithm)?,
		secret,
	})
}

fn finish(
	loaded: &Loaded,
	record: String,
	value: String,
	steps: Vec<DnsTestStep>,
) -> DnsTestReport {
	let did = |kind| steps.iter().find(|s| s.step == kind).map(|s| s.status);
	let published = did(DnsTestStepKind::Publish) == Some(DnsTestStatus::Ok);
	let removed = did(DnsTestStepKind::Remove) == Some(DnsTestStatus::Ok);
	let gone = !matches!(loaded.config, DnsConfig::Rfc2136 { .. })
		|| did(DnsTestStepKind::Gone) == Some(DnsTestStatus::Ok);
	DnsTestReport {
		record,
		value,
		steps,
		left_behind: published && !(removed && gone),
	}
}

struct Rfc2136<'a> {
	server: &'a str,
	key: Key,
}

impl Rfc2136<'_> {
	async fn run(&self, record: &str, value: &str) -> Vec<DnsTestStep> {
		use DnsTestStepKind::{Gone, Publish, Remove, Visible, Zone};
		let mut steps = Vec::new();
		let zone = match self.zone_of(record).await {
			Ok(zone) => {
				steps.push(ok(Zone, format!("{} serves the zone {zone}", self.server)));
				zone
			}
			Err(why) => {
				steps.push(failed(Zone, why));
				steps.extend(rest_skipped("the zone was not found"));
				return steps;
			}
		};
		match self.update(&zone, record, value, true).await {
			Ok(()) => steps.push(ok(Publish, "the name server accepted the update")),
			Err(why) => {
				steps.push(failed(Publish, why));
				steps.extend(rest_skipped("the record was not published"));
				return steps;
			}
		}
		steps.push(match self.wait_for(record, value, true).await {
			Ok(()) => ok(Visible, format!("{} answers with the record", self.server)),
			Err(why) => failed(Visible, why),
		});
		let removed = self.update(&zone, record, value, false).await;
		steps.push(match &removed {
			Ok(()) => ok(Remove, "the name server accepted the removal"),
			Err(why) => failed(Remove, why.clone()),
		});
		steps.push(if removed.is_err() {
			skipped(Gone, "the removal failed")
		} else {
			match self.wait_for(record, value, false).await {
				Ok(()) => ok(Gone, "the record is gone"),
				Err(why) => failed(Gone, why),
			}
		});
		steps
	}

	async fn exchange(&self, message: &[u8]) -> Result<Vec<u8>, String> {
		let call = async {
			let mut stream = TcpStream::connect(address(self.server))
				.await
				.map_err(|e| format!("cannot connect to {} ({e})", self.server))?;
			let length = u16::try_from(message.len()).map_err(|_| "the message is too long")?;
			let mut frame = length.to_be_bytes().to_vec();
			frame.extend_from_slice(message);
			stream
				.write_all(&frame)
				.await
				.map_err(|e| format!("cannot send to {} ({e})", self.server))?;
			let mut prefix = [0u8; 2];
			stream.read_exact(&mut prefix).await.map_err(|e| {
				format!(
					"{} closed the connection without an answer ({e})",
					self.server
				)
			})?;
			let size = usize::from(u16::from_be_bytes(prefix));
			if size > MAX_ANSWER {
				return Err("the answer is too long".to_owned());
			}
			let mut answer = vec![0u8; size];
			stream
				.read_exact(&mut answer)
				.await
				.map_err(|e| format!("{} sent a short answer ({e})", self.server))?;
			Ok(answer)
		};
		timeout(CALL, call).await.map_err(|_| {
			format!(
				"{} did not answer within {} seconds",
				self.server,
				CALL.as_secs()
			)
		})?
	}

	async fn ask(&self, name: &str, qtype: u16) -> Result<Answer, String> {
		let id = id();
		let answer = self.exchange(&wire::query(id, name, qtype)?).await?;
		let parsed = wire::parse(&answer)?;
		if parsed.id != id {
			return Err("the answer does not belong to the question".to_owned());
		}
		Ok(parsed)
	}

	/// The zone the name server holds `record` in: the owner of the SOA in its answer.
	async fn zone_of(&self, record: &str) -> Result<String, String> {
		let answer = self.ask(record, wire::TYPE_SOA).await?;
		match answer.rcode {
			wire::RCODE_NOERROR | wire::RCODE_NXDOMAIN => {}
			wire::RCODE_REFUSED | wire::RCODE_NOTAUTH => {
				return Err(format!(
					"{} does not serve this zone (it refused the question). Check the zone and the server's address.",
					self.server
				));
			}
			other => return Err(format!("{} answered with code {other}", self.server)),
		}
		answer
			.answers
			.iter()
			.chain(&answer.authority)
			.find(|r| r.rtype == wire::TYPE_SOA)
			.map(|r| r.owner.trim_end_matches('.').to_owned())
			.ok_or_else(|| {
				format!(
					"{} answered but holds no zone for {record}. Check the zone and the server's address.",
					self.server
				)
			})
	}

	async fn update(&self, zone: &str, record: &str, value: &str, add: bool) -> Result<(), String> {
		let id = id();
		let (message, mac) = wire::update(id, zone, record, value, add, &self.key, now())?;
		let bytes = self.exchange(&message).await?;
		let answer = wire::parse(&bytes)?;
		if answer.id != id {
			return Err("the answer does not belong to the update".to_owned());
		}
		if answer.rcode != wire::RCODE_NOERROR {
			return Err(self.refusal(&answer));
		}
		wire::verify(&bytes, &answer, &mac, &self.key, now()).map_err(|why| {
			format!("the update was accepted, but {why}. Check the TSIG key's secret.")
		})
	}

	fn refusal(&self, answer: &Answer) -> String {
		let key = self.key.name.trim_end_matches('.');
		let server = self.server;
		match (answer.rcode, answer.tsig.as_ref().map(|t| t.error)) {
			(_, Some(wire::TSIG_BADKEY)) => {
				format!("{server} does not know a key named {key}. Check the key name.")
			}
			(_, Some(wire::TSIG_BADSIG)) => format!(
				"{server} rejected the signature: the secret is not the one of the key {key}, or the algorithm differs."
			),
			(_, Some(wire::TSIG_BADTIME)) => {
				format!(
					"{server} rejected the signature: its clock and this server's differ by more than 5 minutes."
				)
			}
			(wire::RCODE_REFUSED, _) => format!(
				"{server} refused the update: the key {key} may not update this zone. Check the zone's update rule."
			),
			(wire::RCODE_NOTAUTH, _) => format!(
				"{server} did not accept the key {key}: it may not know a key of that name, or it is not the primary for this zone."
			),
			(wire::RCODE_NOTZONE, _) => {
				format!("{server} does not hold the zone the update named.")
			}
			(wire::RCODE_SERVFAIL, _) => format!("{server} failed to apply the update (SERVFAIL)."),
			(wire::RCODE_FORMERR, _) => format!("{server} could not read the update (FORMERR)."),
			(wire::RCODE_NOTIMP, _) => format!("{server} does not support dynamic updates."),
			(other, _) => format!("{server} answered the update with code {other}."),
		}
	}

	/// Polls until the name server's TXT answer contains (`present`) or lacks `value`.
	async fn wait_for(&self, record: &str, value: &str, present: bool) -> Result<(), String> {
		let until = Instant::now() + SETTLE;
		loop {
			let answer = self.ask(record, wire::TYPE_TXT).await?;
			let has = answer
				.answers
				.iter()
				.filter_map(wire::Record::txt)
				.any(|t| t == value);
			if has == present {
				return Ok(());
			}
			if Instant::now() >= until {
				return Err(if present {
					format!(
						"{} still does not answer with the record after {} seconds. The update was accepted: check that this is the server the zone's resolvers ask, and that it is not behind a slower primary.",
						self.server,
						SETTLE.as_secs()
					)
				} else {
					format!(
						"{} still answers with the record after {} seconds. Remove `{record}` by hand.",
						self.server,
						SETTLE.as_secs()
					)
				});
			}
			tokio::time::sleep(Duration::from_millis(500)).await;
		}
	}
}

fn rest_skipped(why: &str) -> Vec<DnsTestStep> {
	use DnsTestStepKind::{Gone, Remove, Visible};
	[Visible, Remove, Gone]
		.into_iter()
		.map(|kind| skipped(kind, why))
		.collect()
}

/// `host` or `host:port`, with port 53 by default.
fn address(server: &str) -> String {
	let has_port = server
		.rsplit_once(':')
		.is_some_and(|(host, port)| !host.ends_with(':') && port.parse::<u16>().is_ok());
	if has_port || server.starts_with('[') && server.contains("]:") {
		server.to_owned()
	} else if server.contains(':') && !server.starts_with('[') {
		format!("[{server}]:53")
	} else {
		format!("{server}:53")
	}
}

fn id() -> u16 {
	let mut bytes = [0u8; 2];
	let _ = getrandom::fill(&mut bytes);
	u16::from_be_bytes(bytes)
}

struct Webhook<'a> {
	http: &'a reqwest::Client,
	url: &'a str,
	secret: Option<&'a str>,
	proxy: Proxy,
}

impl Webhook<'_> {
	async fn run(&self, record: &str, value: &str) -> Vec<DnsTestStep> {
		use DnsTestStepKind::{Publish, Remove, Visible};
		let mut steps = Vec::new();
		match self.call("present", record, value).await {
			Ok(()) => steps.push(ok(Publish, "the webhook accepted /present")),
			Err(why) => {
				steps.push(failed(Publish, why));
				steps.push(skipped(Remove, "the record was not published"));
				return steps;
			}
		}
		steps.push(skipped(
			Visible,
			"a webhook names no name server to ask, so the record was not looked for",
		));
		steps.push(match self.call("cleanup", record, value).await {
			Ok(()) => ok(Remove, "the webhook accepted /cleanup"),
			Err(why) => failed(Remove, why),
		});
		steps
	}

	async fn call(&self, action: &str, record: &str, value: &str) -> Result<(), String> {
		let url = format!("{}/{action}", self.url.trim_end_matches('/'));
		let mut request = self
			.http
			.post(&url)
			.timeout(CALL)
			.json(&serde_json::json!({ "fqdn": format!("{record}."), "value": value }));
		let scheme = match (self.secret, self.proxy) {
			(Some(secret), Proxy::Traefik) => {
				request = request.basic_auth("podkit", Some(secret));
				"as basic authentication, user podkit"
			}
			(Some(secret), Proxy::Podgate) => {
				request = request.bearer_auth(secret);
				"as a bearer token"
			}
			(None, _) => "without credentials",
		};
		let response = request.send().await.map_err(|e| {
			if e.is_timeout() {
				format!(
					"the webhook did not answer /{action} within {} seconds",
					CALL.as_secs()
				)
			} else {
				format!("cannot reach the webhook for /{action} ({})", short(&e))
			}
		})?;
		let status = response.status();
		if status.is_success() {
			return Ok(());
		}
		Err(match status.as_u16() {
			401 | 403 => format!(
				"the webhook refused /{action} ({status}). The secret was sent {scheme}; check that it is the one the webhook expects."
			),
			404 => format!("the webhook has no /{action} under {} ({status})", self.url),
			500..=599 => format!("the webhook failed on /{action} ({status})"),
			_ => format!("the webhook answered /{action} with {status}"),
		})
	}
}

/// The error without the URL, which can carry what the operator typed.
fn short(e: &reqwest::Error) -> String {
	let mut text = String::new();
	let mut source: Option<&dyn std::error::Error> = std::error::Error::source(e);
	while let Some(s) = source {
		text = s.to_string();
		source = s.source();
	}
	if text.is_empty() {
		"connection failed".to_owned()
	} else {
		text
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_server_gets_port_53_unless_it_names_one() {
		assert_eq!(address("ns1.example.com"), "ns1.example.com:53");
		assert_eq!(address("ns1.example.com:5353"), "ns1.example.com:5353");
		assert_eq!(address("10.0.0.2"), "10.0.0.2:53");
		assert_eq!(address("[2001:db8::1]:53"), "[2001:db8::1]:53");
		assert_eq!(address("2001:db8::1"), "[2001:db8::1]:53");
	}

	fn report(steps: Vec<DnsTestStep>, rfc2136: bool) -> DnsTestReport {
		let loaded = Loaded {
			config: if rfc2136 {
				DnsConfig::Rfc2136 {
					server: "ns".to_owned(),
					key_name: "k".to_owned(),
					algorithm: "hmac-sha256".to_owned(),
				}
			} else {
				DnsConfig::Webhook {
					url: "http://h".to_owned(),
				}
			},
			has_secret: true,
		};
		finish(&loaded, "r".to_owned(), "v".to_owned(), steps)
	}

	#[test]
	fn a_record_is_left_behind_only_when_it_was_published_and_not_confirmed_gone() {
		use DnsTestStepKind::{Gone, Publish, Remove, Visible};
		let worked = vec![
			ok(Publish, ""),
			ok(Visible, ""),
			ok(Remove, ""),
			ok(Gone, ""),
		];
		assert!(report(worked.clone(), true).ok());

		let mut not_gone = worked.clone();
		not_gone[3] = failed(Gone, "");
		let r = report(not_gone, true);
		assert!(r.left_behind && !r.ok());

		let mut not_removed = worked;
		not_removed[2] = failed(Remove, "");
		not_removed[3] = skipped(Gone, "");
		assert!(report(not_removed, true).left_behind);

		let never = vec![failed(Publish, ""), skipped(Remove, "")];
		let r = report(never, true);
		assert!(!r.left_behind && !r.ok());

		let hook = vec![ok(Publish, ""), skipped(Visible, ""), ok(Remove, "")];
		let r = report(hook, false);
		assert!(
			!r.left_behind && r.ok(),
			"a webhook has no read-back to wait for"
		);
	}

	#[test]
	fn the_test_value_is_random_and_a_txt_string() {
		let (a, b) = (random_value(), random_value());
		assert_ne!(a, b);
		assert_eq!(a.len(), 43);
	}
}
