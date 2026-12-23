use axum::http::StatusCode;
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::{certificate, dns_record};
use crate::testing::{get_html, page_main, post_signals, ui_session};
use crate::tests::{PgPool, application_id, local_server_id, project_id, state};
use podkit_core::domains::Domain;
use podkit_core::ids::{ApplicationId, DomainId};

fn domain(via_tunnel: bool) -> Domain {
	Domain {
		id: DomainId(1),
		application_id: ApplicationId(2),
		hostname: "example.com".to_owned(),
		dns_provider_id: None,
		wildcard: None,
		path_prefix: String::new(),
		strip_prefix: false,
		via_tunnel,
	}
}

#[test]
fn a_certificate_is_only_called_valid_when_something_has_read_it() {
	let now = OffsetDateTime::UNIX_EPOCH;
	let mark = |acme, end| {
		certificate(&domain(false), None, acme, false, end, now)
			.mark
			.into_string()
	};
	assert!(mark(true, None).contains("Certificate not checked"));
	assert!(mark(true, Some(now + Duration::days(3))).contains("Certificate valid"));
	assert!(mark(true, Some(now - Duration::days(3))).contains("Certificate expired"));
	assert!(mark(false, None).contains("HTTP only"));
}

#[test]
fn a_tunnel_domain_has_no_record_to_set() {
	let tunnel = dns_record(&domain(true), "203.0.113.7").into_string();
	assert!(!tunnel.contains("203.0.113.7"), "{tunnel}");
	let plain = dns_record(&domain(false), "2001:db8::1").into_string();
	assert!(plain.contains("<code>AAAA</code>"), "{plain}");
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn later_domain_page_shows_a_route_and_keeps_to_its_team(db: PgPool) {
	let app = crate::routes(state(db.clone())).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	post_signals(
		&app,
		&format!("/teams/{team}/projects"),
		Some(&alice),
		&json!({ "name": "Shop", "slug": "shop" }),
	)
	.await;
	let project = project_id(&db, "shop").await;
	let server = local_server_id(&db, team).await;
	let apps = format!("/teams/{team}/projects/{project}/apps");
	post_signals(
		&app,
		&apps,
		Some(&alice),
		&json!({
			"name": "Web", "slug": "web", "server_id": server.to_string(), "source": "image",
			"environment": "", "image": "traefik/whoami:v1.10", "registry_username": "",
			"registry_password": "", "container_port": "80", "memory_limit_mb": "", "cpu_limit": "",
		}),
	)
	.await;
	let id = application_id(&db, "web").await;
	let domains = format!("{apps}/{id}/domains");
	post_signals(
		&app,
		&domains,
		Some(&alice),
		&json!({
			"domain_hostname": "shop.example.com", "domain_provider": "", "domain_path": "",
			"domain_strip": false, "domain_tunnel": false,
		}),
	)
	.await;
	let domain: i64 = sqlx::query_scalar("SELECT id FROM custom_domains")
		.fetch_one(&db)
		.await
		.unwrap();
	let url = format!("{domains}/{domain}");

	let (_, _, list) = get_html(&app, &domains, Some(&alice)).await;
	assert!(list.contains(&format!("href=\"{url}\"")), "{list}");
	let (status, _, body) = get_html(&app, &url, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let main = page_main(&body);
	assert!(main.contains("shop.example.com"), "{main}");
	assert!(main.contains("Coming later"), "{main}");
	assert!(main.contains(&format!("{url}/remove")), "{main}");

	for (cookie, url) in [(&bob, url.clone()), (&alice, format!("{domains}/1"))] {
		let (status, _, _) = get_html(&app, &url, Some(cookie)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
	}
	post_signals(&app, &format!("{url}/remove"), Some(&bob), &json!({})).await;
	let left: i64 = sqlx::query_scalar("SELECT count(*) FROM custom_domains")
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(left, 1, "another team removed it");
	let (status, _, body) =
		post_signals(&app, &format!("{url}/remove"), Some(&alice), &json!({})).await;
	assert_eq!(status, StatusCode::OK);
	assert!(body.contains(&domains), "{body}");
	let (status, _, _) = get_html(&app, &url, Some(&alice)).await;
	assert_eq!(status, StatusCode::NOT_FOUND);
}
