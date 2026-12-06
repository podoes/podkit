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

use std::net::IpAddr;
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
/// How long a record may take to show on, or leave, the name server of an RFC 2136 update.
const SETTLE: Duration = Duration::from_secs(15);
/// Finding a zone's name servers through the host's resolvers.
const LOOKUP: Duration = Duration::from_secs(10);
/// The same after a webhook, whose provider publishes behind an API and may be slower.
const WEBHOOK_SETTLE: Duration = Duration::from_secs(30);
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
	rootless: bool,
) -> Result<DnsTestReport, Refused> {
	run_in(&Env::system(rootless), data_dir, http, id, req).await
}

/// [`run`] with the lookups of `env`.
///
/// # Errors
/// See [`run`].
pub async fn run_in(
	env: &Env,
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
			let mut steps: Vec<DnsTestStep> = reachability(server, env.rootless)
				.await
				.into_iter()
				.collect();
			steps.extend(Rfc2136 { server, key }.run(&record, &value).await);
			steps
		}
		DnsConfig::Webhook { url } => {
			Webhook {
				env,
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

/// Under rootless Podman a container cannot reach an address its host owns, so Traefik cannot
/// use a name server that is on the host by that address, while the agent can.
const SAME_HOST: &str = "The name server is on this host. Under rootless Podman, containers (Traefik included) cannot reach this host's own addresses. Give the name server a network alias of its public name on the podkit network; see docs/dns-challenge.md.";

/// Whether `ip` belongs to this host: a socket can be bound to it.
fn is_local(ip: IpAddr) -> bool {
	std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// The warning step when `server` is on this host and Podman is rootless.
async fn reachability(server: &str, rootless: bool) -> Option<DnsTestStep> {
	(rootless && on_this_host(server).await).then(|| {
		step(
			DnsTestStepKind::Reachable,
			DnsTestStatus::Warning,
			SAME_HOST,
		)
	})
}

/// Whether any address `server` resolves to is this host's own.
async fn on_this_host(server: &str) -> bool {
	let Ok(Ok(addrs)) = timeout(LOOKUP, tokio::net::lookup_host(address(server))).await else {
		return false;
	};
	addrs.into_iter().any(|a| is_local(a.ip()))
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
	// An RFC 2136 test must see the record gone. A webhook's is looked for only when its name
	// servers could be asked, and a step that was not run does not say it stayed.
	let gone = if matches!(loaded.config, DnsConfig::Rfc2136 { .. }) {
		did(DnsTestStepKind::Gone) == Some(DnsTestStatus::Ok)
	} else {
		did(DnsTestStepKind::Gone) != Some(DnsTestStatus::Failed)
	};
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
		exchange(self.server, message).await
	}

	async fn ask(&self, name: &str, qtype: u16) -> Result<Answer, String> {
		ask(self.server, name, qtype, false).await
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
		let server = Nameserver {
			name: self.server.to_owned(),
			address: self.server.to_owned(),
		};
		match wait_txt(&[server], record, value, present, SETTLE).await {
			Ok(_) => Ok(()),
			Err(Wait::Unreachable(why)) => Err(why),
			Err(Wait::Disagree(_)) if present => Err(format!(
				"{} still does not answer with the record after {} seconds. The update was accepted: check that this is the server the zone's resolvers ask, and that it is not behind a slower primary.",
				self.server,
				SETTLE.as_secs()
			)),
			Err(Wait::Disagree(_)) => Err(format!(
				"{} still answers with the record after {} seconds. Remove `{record}` by hand.",
				self.server,
				SETTLE.as_secs()
			)),
		}
	}
}

/// A name server a test asks directly.
#[derive(Clone)]
struct Nameserver {
	/// What a person calls it.
	name: String,
	/// `host:port`.
	address: String,
}

/// Why a poll of name servers ended without the state it waited for.
enum Wait {
	/// No server could be asked.
	Unreachable(String),
	/// Servers answered, and these (by name) did not have the state.
	Disagree(String),
}

/// One framed message to `server` over TCP, and its answer.
async fn exchange(server: &str, message: &[u8]) -> Result<Vec<u8>, String> {
	let call = async {
		let mut stream = TcpStream::connect(address(server))
			.await
			.map_err(|e| format!("cannot connect to {server} ({e})"))?;
		let length = u16::try_from(message.len()).map_err(|_| "the message is too long")?;
		let mut frame = length.to_be_bytes().to_vec();
		frame.extend_from_slice(message);
		stream
			.write_all(&frame)
			.await
			.map_err(|e| format!("cannot send to {server} ({e})"))?;
		let mut prefix = [0u8; 2];
		stream
			.read_exact(&mut prefix)
			.await
			.map_err(|e| format!("{server} closed the connection without an answer ({e})"))?;
		let size = usize::from(u16::from_be_bytes(prefix));
		if size > MAX_ANSWER {
			return Err("the answer is too long".to_owned());
		}
		let mut answer = vec![0u8; size];
		stream
			.read_exact(&mut answer)
			.await
			.map_err(|e| format!("{server} sent a short answer ({e})"))?;
		Ok(answer)
	};
	timeout(CALL, call)
		.await
		.map_err(|_| format!("{server} did not answer within {} seconds", CALL.as_secs()))?
}

/// A question to `server`. `recursion` asks a resolver, not an authoritative server.
async fn ask(server: &str, name: &str, qtype: u16, recursion: bool) -> Result<Answer, String> {
	let id = id();
	let answer = exchange(server, &wire::query(id, name, qtype, recursion)?).await?;
	let parsed = wire::parse(&answer)?;
	if parsed.id != id {
		return Err("the answer does not belong to the question".to_owned());
	}
	Ok(parsed)
}

/// Polls every server until each one that answers has `value` in its TXT answer for `record`
/// (`present`) or lacks it, for at most `settle`.
async fn wait_txt(
	servers: &[Nameserver],
	record: &str,
	value: &str,
	present: bool,
	settle: Duration,
) -> Result<Vec<String>, Wait> {
	// An unreachable server costs a call's time on every round: the whole poll has a cap.
	timeout(
		settle + CALL,
		poll_txt(servers, record, value, present, settle),
	)
	.await
	.unwrap_or_else(|_| {
		Err(Wait::Unreachable(
			"the name servers did not answer in time".to_owned(),
		))
	})
}

async fn poll_txt(
	servers: &[Nameserver],
	record: &str,
	value: &str,
	present: bool,
	settle: Duration,
) -> Result<Vec<String>, Wait> {
	let until = Instant::now() + settle;
	loop {
		let mut answered = Vec::new();
		let mut behind = Vec::new();
		let mut last_error = String::new();
		for server in servers {
			match ask(&server.address, record, wire::TYPE_TXT, false).await {
				Ok(answer) => {
					let has = answer
						.answers
						.iter()
						.filter_map(wire::Record::txt)
						.any(|t| t == value);
					if has == present {
						answered.push(server.name.clone());
					} else {
						behind.push(server.name.clone());
					}
				}
				Err(why) => last_error = why,
			}
		}
		if behind.is_empty() {
			return if answered.is_empty() {
				Err(Wait::Unreachable(last_error))
			} else {
				Ok(answered)
			};
		}
		if Instant::now() >= until {
			return Err(Wait::Disagree(behind.join(", ")));
		}
		tokio::time::sleep(Duration::from_millis(500)).await;
	}
}

/// Where a test looks things up, apart from the provider itself.
pub struct Env {
	/// The recursive resolvers to ask for a zone's name servers (`host:port`).
	pub resolvers: Vec<String>,
	/// The port the zone's name servers are asked on.
	pub ns_port: u16,
	/// How long a webhook's record may take to show on, or leave, the name servers.
	pub webhook_settle: Duration,
	/// Whether Podman on this host is rootless.
	pub rootless: bool,
}

impl Env {
	/// The resolvers of this host's `/etc/resolv.conf`, and port 53.
	#[must_use]
	pub fn system(rootless: bool) -> Self {
		let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
		Self {
			resolvers: text
				.lines()
				.filter_map(|l| l.trim().strip_prefix("nameserver"))
				.map(|a| a.trim().to_owned())
				.filter(|a| !a.is_empty())
				.take(3)
				.collect(),
			ns_port: 53,
			webhook_settle: WEBHOOK_SETTLE,
			rootless,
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
	env: &'a Env,
	http: &'a reqwest::Client,
	url: &'a str,
	secret: Option<&'a str>,
	proxy: Proxy,
}

impl Webhook<'_> {
	async fn run(&self, record: &str, value: &str) -> Vec<DnsTestStep> {
		use DnsTestStepKind::{Gone, Publish, Remove, Visible, Zone};
		let mut steps = Vec::new();
		let found = timeout(LOOKUP, self.nameservers(record))
			.await
			.unwrap_or_else(|_| Err("the resolvers did not answer in time".to_owned()));
		let servers = match found {
			Ok(servers) => {
				let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
				steps.push(ok(
					Zone,
					format!("the zone's name servers: {}", names.join(", ")),
				));
				Some(servers)
			}
			Err(why) => {
				steps.push(skipped(
					Zone,
					format!("{why}; the record will not be looked for on a name server"),
				));
				None
			}
		};
		match self.call("present", record, value).await {
			Ok(()) => steps.push(ok(Publish, "the webhook accepted /present")),
			Err(why) => {
				steps.push(failed(Publish, why));
				steps.extend(
					[Visible, Remove, Gone].map(|k| skipped(k, "the record was not published")),
				);
				return steps;
			}
		}
		steps.push(self.look(servers.as_deref(), record, value, true).await);
		let removed = self.call("cleanup", record, value).await;
		steps.push(match &removed {
			Ok(()) => ok(Remove, "the webhook accepted /cleanup"),
			Err(why) => failed(Remove, why.clone()),
		});
		steps.push(if removed.is_err() {
			skipped(Gone, "the removal failed")
		} else {
			self.look(servers.as_deref(), record, value, false).await
		});
		steps
	}

	/// The Visible (`present`) or Gone step: ask the zone's name servers, if they were found.
	async fn look(
		&self,
		servers: Option<&[Nameserver]>,
		record: &str,
		value: &str,
		present: bool,
	) -> DnsTestStep {
		let kind = if present {
			DnsTestStepKind::Visible
		} else {
			DnsTestStepKind::Gone
		};
		let Some(servers) = servers else {
			return skipped(
				kind,
				"the zone's name servers were not found, so it was not looked for",
			);
		};
		match wait_txt(servers, record, value, present, self.env.webhook_settle).await {
			Ok(names) if present => {
				ok(kind, format!("{} answer with the record", names.join(", ")))
			}
			Ok(_) => ok(kind, "the record is gone from the name servers"),
			Err(Wait::Unreachable(why)) => skipped(
				kind,
				format!("the name servers could not be asked ({why}), so it was not looked for"),
			),
			Err(Wait::Disagree(names)) if present => failed(
				kind,
				format!(
					"the webhook answered 2xx, but {names} still did not answer with the record after {} seconds. Nothing was published there, or the provider is slow to publish.",
					self.env.webhook_settle.as_secs()
				),
			),
			Err(Wait::Disagree(names)) => failed(
				kind,
				format!(
					"the webhook answered 2xx to /cleanup, but {names} still answers with the record after {} seconds. Remove `{record}` by hand.",
					self.env.webhook_settle.as_secs()
				),
			),
		}
	}

	/// The name servers of the zone `record` is in, as the host's resolvers see them: a webhook
	/// names none. Glue is used when the answer has it.
	async fn nameservers(&self, record: &str) -> Result<Vec<Nameserver>, String> {
		if self.env.resolvers.is_empty() {
			return Err("this server has no DNS resolver configured".to_owned());
		}
		let mut last = String::new();
		for resolver in &self.env.resolvers {
			match self.discover(resolver, record).await {
				Ok(found) => return Ok(found),
				Err(why) => last = why,
			}
		}
		Err(last)
	}

	async fn discover(&self, resolver: &str, record: &str) -> Result<Vec<Nameserver>, String> {
		let soa = ask(resolver, record, wire::TYPE_SOA, true).await?;
		let apex = soa
			.answers
			.iter()
			.chain(&soa.authority)
			.find(|r| r.rtype == wire::TYPE_SOA)
			.map(|r| r.owner.clone())
			.ok_or_else(|| format!("{resolver} did not say which zone {record} is in"))?;
		let ns = ask(resolver, &apex, wire::TYPE_NS, true).await?;
		let mut out = Vec::new();
		for target in ns
			.answers
			.iter()
			.filter(|r| r.rtype == wire::TYPE_NS)
			.filter_map(|r| r.target.as_deref())
		{
			let glue = ns
				.additional
				.iter()
				.filter(|r| r.owner == target)
				.find_map(wire::Record::address);
			let ip = match glue {
				Some(ip) => Some(ip),
				None => tokio::net::lookup_host((target.trim_end_matches('.'), self.env.ns_port))
					.await
					.ok()
					.and_then(|mut found| found.next())
					.map(|a| a.ip()),
			};
			if let Some(ip) = ip {
				out.push(Nameserver {
					name: target.trim_end_matches('.').to_owned(),
					address: std::net::SocketAddr::new(ip, self.env.ns_port).to_string(),
				});
			}
		}
		if out.is_empty() {
			return Err(format!(
				"{resolver} gave no name server address for the zone {}",
				apex.trim_end_matches('.')
			));
		}
		Ok(out)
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

	#[test]
	fn an_address_is_local_when_the_host_can_bind_it() {
		assert!(is_local("127.0.0.1".parse().unwrap()));
		assert!(!is_local("192.0.2.1".parse().unwrap()));
	}

	#[tokio::test]
	async fn a_name_server_on_this_host_is_a_warning_under_rootless_podman_only() {
		let warned = reachability("127.0.0.1:53", true).await.unwrap();
		assert_eq!(warned.step, DnsTestStepKind::Reachable);
		assert_eq!(warned.status, DnsTestStatus::Warning);
		assert!(
			warned
				.detail
				.starts_with("The name server is on this host.")
		);
		assert!(reachability("127.0.0.1", false).await.is_none());
		assert!(reachability("192.0.2.1:53", true).await.is_none());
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
			"a webhook whose name servers could not be asked has no read-back to wait for"
		);
		let stays = vec![
			ok(Publish, ""),
			ok(Visible, ""),
			ok(Remove, ""),
			failed(Gone, ""),
		];
		assert!(report(stays, false).left_behind);
	}

	#[test]
	fn the_test_value_is_random_and_a_txt_string() {
		let (a, b) = (random_value(), random_value());
		assert_ne!(a, b);
		assert_eq!(a.len(), 43);
	}
}
