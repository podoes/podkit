//! The check form: the fields of a new check and of an edit, the signals they bind and the
//! conversion to the service's input. Both pages use the same signal names; a page has one form.

use chadcn::{Attributes, Label};
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input, InputKind, SelectField};
use maud::{Markup, html};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use podkit_core::uptime::Check;
use podkit_core::uptime::service::CheckInput;

/// A number a field may send as a number or as the text typed into it.
fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
	Ok(match Value::deserialize(d)? {
		Value::Number(n) => n.as_i64().and_then(|n| i32::try_from(n).ok()).unwrap_or(0),
		Value::String(s) => s.trim().parse().unwrap_or(0),
		_ => 0,
	})
}

/// What the form posts.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct Signals {
	name: String,
	kind: String,
	url: String,
	method: String,
	#[serde(deserialize_with = "lenient")]
	expected_status: i32,
	keyword: String,
	host: String,
	#[serde(deserialize_with = "lenient")]
	port: i32,
	#[serde(deserialize_with = "lenient")]
	timeout_secs: i32,
	#[serde(deserialize_with = "lenient")]
	interval_secs: i32,
	#[serde(deserialize_with = "lenient")]
	tls_warn_days: i32,
	tls_skip_verify: bool,
	enabled: bool,
	status_visible: bool,
	status_name: String,
}

impl Signals {
	pub fn input(self) -> CheckInput {
		CheckInput {
			name: self.name,
			kind: self.kind,
			url: self.url,
			method: self.method,
			expected_status: self.expected_status,
			keyword: self.keyword,
			host: self.host,
			port: self.port,
			timeout_secs: self.timeout_secs,
			interval_secs: self.interval_secs,
			tls_warn_days: Some(self.tls_warn_days).filter(|d| *d > 0),
			tls_skip_verify: self.tls_skip_verify,
			enabled: self.enabled,
			status_visible: self.status_visible,
			status_name: self.status_name,
		}
	}
}

/// The starting signals: a blank form, or the check being edited.
pub fn initial(check: Option<&Check>) -> Value {
	match check {
		None => json!({
			"name": "", "kind": "http", "url": "https://", "method": "GET", "expected_status": 200,
			"keyword": "", "host": "", "port": 443, "timeout_secs": 10, "interval_secs": 60,
			"tls_warn_days": 14, "tls_skip_verify": false, "enabled": true, "status_visible": false,
			"status_name": "",
		}),
		Some(c) => json!({
			"name": c.name, "kind": c.kind, "url": c.url.clone().unwrap_or_default(),
			"method": c.method, "expected_status": c.expected_status,
			"keyword": c.keyword.clone().unwrap_or_default(),
			"host": c.host.clone().unwrap_or_default(), "port": c.port.unwrap_or(443),
			"timeout_secs": c.timeout_secs, "interval_secs": c.interval_secs,
			"tls_warn_days": c.tls_warn_days.unwrap_or(0), "tls_skip_verify": c.tls_skip_verify,
			"enabled": c.enabled,
			"status_visible": c.status_visible, "status_name": c.status_name.clone().unwrap_or_default(),
		}),
	}
}

/// The fields. `http` is whether the form starts on the HTTP kind (the other kind's fields start
/// hidden, so a page without script still shows the right ones).
pub fn fields(http: bool) -> Markup {
	let hide = |shown: bool| if shown { "" } else { "display: none" };
	let checkbox = |label: &'static str, id: &'static str, signal: &'static str| {
		Checkbox::new(Label(label), signal)
			.id(id)
			.attr("data-bind", signal)
	};
	let kind = if http { "http" } else { "tcp" };
	html! {
		div class="ui-pair" {
			(input("Name", "name")
				.required()
				.autocomplete("off")
				.attr("maxlength", 60))
			(SelectField::new(Label("Type"), "kind")
				.id("check-kind")
				.option("http", "HTTP(S) request")
				.option("tcp", "TCP connection")
				.selected(kind)
				.flag("data-bind:kind"))
		}
		div class="flex flex-col gap-4" "data-show"="$kind == 'http'" style=(hide(http)) {
			(typed("URL", "url")
				.kind(InputKind::Url)
				.placeholder("https://example.com/health")
				.attr("inputmode", "url")
				.help("Do not put a password or token in the address: it is shown to everyone on the team."))
			div class="ui-pair" {
				(SelectField::new(Label("Method"), "method")
					.id("check-method")
					.option("GET", "GET")
					.option("HEAD", "HEAD")
					.flag("data-bind:method"))
				(number("Expected status", "expected_status", 0, 599)
					.help("0 accepts anything below 400."))
			}
			div class="ui-pair" {
				(input("Keyword (optional)", "keyword")
					.autocomplete("off")
					.attr("maxlength", 200)
					.help("The answer must contain it. Needs GET."))
				(number("Warn before the certificate expires (days)", "tls_warn_days", 0, 90)
					.help("HTTPS only. 0 turns the warning off."))
			}
			(checkbox("Skip TLS verification", "chk-skip-tls", "tls_skip_verify")
				.help("For a service with a self-signed certificate on your own network. The check then trusts any certificate, so it cannot tell you the site was swapped. HTTPS only."))
		}
		div class="ui-pair" "data-show"="$kind == 'tcp'" style=(hide(!http)) {
			(typed("Host", "host"))
			(number("Port", "port", 1, 65535))
		}
		div class="ui-pair" {
			(number("Check every (seconds)", "interval_secs", 30, 86400)
				.required()
				.help("30 at the least."))
			(number("Give up after (seconds)", "timeout_secs", 1, 60).required())
		}
		(checkbox("Run this check", "chk-enabled", "enabled"))
		fieldset class="flex flex-col gap-3" {
			legend class="text-sm font-medium" { "Public status page" }
			(checkbox("Show this check on the status page", "chk-visible", "status_visible"))
			(input("Name on the status page", "status_name")
				.autocomplete("off")
				.placeholder("Same as the name")
				.attr("maxlength", 60)
				.help("The page shows this name, the state and the uptime, never the address."))
		}
	}
}

/// A field bound to the signal of the same name.
fn input<'a>(label: &'a str, signal: &'static str) -> Input<'a> {
	Input::new(Label(label), signal)
		.id(match signal {
			"name" => "check-name",
			"url" => "check-url",
			other => other,
		})
		.attr("data-bind", signal)
}

/// An address: nothing corrected, capitalised or suggested.
fn typed<'a>(label: &'a str, signal: &'static str) -> Input<'a> {
	input(label, signal)
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("autocapitalize", "off")
}

fn number<'a>(label: &'a str, signal: &'static str, min: u32, max: u32) -> Input<'a> {
	input(label, signal)
		.kind(InputKind::Number)
		.attr("min", min)
		.attr("max", max)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn numbers_arrive_as_numbers_or_as_text() {
		let s: Signals = serde_json::from_value(json!({
			"name": "a", "kind": "tcp", "port": "8080", "interval_secs": 45, "tls_warn_days": "0",
		}))
		.unwrap();
		let input = s.input();
		assert_eq!((input.port, input.interval_secs), (8080, 45));
		assert_eq!(input.tls_warn_days, None, "0 means no warning");
	}
}
