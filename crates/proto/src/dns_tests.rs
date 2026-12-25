use super::*;

fn ingress(dns: Vec<DnsResolver>) -> Ingress {
	Ingress {
		http_port: 80,
		https_port: 443,
		acme_email: Some("ops@example.com".to_owned()),
		proxy: Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns,
		private: None,
	}
}

#[test]
fn an_ingress_without_providers_serializes_as_it_always_did() {
	let json = serde_json::to_string(&ingress(vec![])).unwrap();
	assert!(!json.contains("dns"), "{json}");
	let back: Ingress = serde_json::from_str(&json).unwrap();
	assert!(back.dns.is_empty());
}

#[test]
fn an_ingress_names_providers_by_id_and_version_and_nothing_else() {
	let resolver = DnsResolver {
		id: 3,
		kind: DnsKind::Rfc2136,
		zones: vec!["example.com".to_owned()],
		version: 2,
	};
	assert_eq!(resolver.name(), "le-dns-3");
	let json = serde_json::to_value(ingress(vec![resolver])).unwrap();
	assert_eq!(
		json["dns"],
		serde_json::json!([{ "id": 3, "kind": "rfc2136", "zones": ["example.com"], "version": 2 }])
	);
}

#[test]
fn credentials_travel_with_their_secret_and_never_print_it() {
	let creds = DnsCredentials {
		id: 3,
		version: 1,
		zones: vec!["example.com".to_owned()],
		config: DnsConfig::Webhook {
			url: "https://dns.example.com/hook".to_owned(),
		},
		secret: Some(DnsSecret::new("s3cr3t-token".to_owned())),
	};
	let wire = serde_json::to_string(&creds).unwrap();
	assert!(
		wire.contains("s3cr3t-token"),
		"the one call that carries it: {wire}"
	);
	let back: DnsCredentials = serde_json::from_str(&wire).unwrap();
	assert_eq!(back, creds);

	let shown = format!("{creds:?} {:#?}", Some(&creds));
	assert!(!shown.contains("s3cr3t-token"), "{shown}");
	assert!(shown.contains("redacted"), "{shown}");
}
