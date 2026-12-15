//! What the tenancy hardening of v0.1.9 keeps out: a team-scoped token at the instance's
//! settings, a stored secret sent to a destination somebody else typed, registration that
//! costs sign-in its time, and the answers that tell who has an account.
//! `cargo test -p podkit-core --lib -- tests::tenancy_hardening`.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
	app, call, db_test, project_id, seed_app_and_database, state, user_id, user_with_team,
};
use crate::error::ServerError;
use crate::ids::{TeamId, UserId};
use crate::notifications::channel::{ChannelFields, ChannelKind, open_secret};
use crate::notifications::service::{self as notifications, ChannelEdit, SmtpInput};

const SECRET_URL: &str = "https://loki.example.com/loki/api/v1/push";
const HEADER: &str = "Bearer lokiauth-1234567890";

async fn token(app: &axum::Router, session: &str, team: i64, scopes: Value) -> String {
	let (s, body) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/api-tokens"),
		Some(session),
		Some(json!({ "name": "ci", "scopes": scopes })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	body["secret"].as_str().unwrap().to_owned()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_token_of_the_instance_administrator_does_not_reach_the_instance(db: PgPool) {
	let app = app(db).await;
	let (admin, team) = user_with_team(&app, "alice").await;
	let ci = token(&app, &admin, team, json!(["write"])).await;

	let put = json!({ "limits": { "applications": 1000 } });
	let (s, _) = call(
		&app,
		"PUT",
		"/api/v1/instance/quota-defaults",
		Some(&ci),
		Some(put.clone()),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, _) = call(
		&app,
		"POST",
		"/api/v1/instance/control-plane-backup/run",
		Some(&ci),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, _) = call(
		&app,
		"PUT",
		&format!("/api/v1/teams/{team}/usage/limits"),
		Some(&ci),
		Some(json!({ "limits": { "applications": 1000 } })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);

	// The same person, signed in, still can.
	let (s, body) = call(
		&app,
		"PUT",
		"/api/v1/instance/quota-defaults",
		Some(&admin),
		Some(put),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
}

// --- B-02: a destination that a stored secret is sent to --------------------------------------

fn logs_body(url: &str, header: &str) -> Value {
	json!({
		"retention_days": 7, "max_mb": 1024, "export_kind": "loki", "export_url": url,
		"export_tenant": "", "export_authorization": header,
	})
}

async fn log_header(db: &PgPool, team: i64) -> Option<Vec<u8>> {
	sqlx::query_scalar("SELECT export_authorization FROM log_settings WHERE team_id = $1")
		.bind(team)
		.fetch_one(db)
		.await
		.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn log_export_header_is_not_sent_to_a_new_address_unless_typed_again(db: PgPool) {
	let st = state(db.clone());
	let app = crate::routes::routes(st.clone()).await.unwrap();
	let (alice, team) = user_with_team(&app, "alice").await;
	let url = format!("/api/v1/teams/{team}/logs/settings");
	let put = |body: Value| call(&app, "PUT", &url, Some(&alice), Some(body));

	let (s, _) = put(logs_body(SECRET_URL, HEADER)).await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(
		st.secrets
			.decrypt(&log_header(&db, team).await.unwrap())
			.unwrap(),
		HEADER
	);

	// The same address, written another way, keeps it.
	let (s, body) = put(logs_body(&format!("{SECRET_URL}/"), "")).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["export"]["has_authorization"], true);

	// Another address with the field left blank: the header does not go with it.
	let (s, body) = put(logs_body("https://attacker.example.net/loki", "")).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["export"]["has_authorization"], false);
	assert!(log_header(&db, team).await.is_none());

	// Typed again with the new address, it is stored for it.
	let (_, body) = put(logs_body("https://other.example.org/loki", HEADER)).await;
	assert_eq!(body["export"]["has_authorization"], true);
}

struct Chan {
	st: crate::state::AppState,
	user: UserId,
	team: TeamId,
}

async fn chan(db: PgPool) -> Chan {
	let st = state(db.clone());
	let app = crate::routes::routes(st.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, "alice").await;
	Chan {
		user: UserId(user_id(&db, "alice").await),
		team: TeamId(team),
		st,
	}
}

fn fields(f: impl FnOnce(&mut ChannelFields)) -> ChannelFields {
	let mut fields = ChannelFields::default();
	f(&mut fields);
	fields
}

async fn token_of(c: &Chan, id: crate::ids::NotificationChannelId) -> Option<String> {
	let channel = crate::notifications::delivery::load_channel(&c.st.db, id)
		.await
		.unwrap()
		.unwrap();
	open_secret(&c.st.secrets, &channel).unwrap().token
}

async fn edit(
	c: &Chan,
	id: crate::ids::NotificationChannelId,
	f: ChannelFields,
) -> Result<(), ServerError> {
	notifications::update_channel(
		&c.st,
		c.user,
		c.team,
		id,
		ChannelEdit {
			fields: Some(f),
			..ChannelEdit::default()
		},
	)
	.await
	.map(drop)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_ntfy_token_stays_with_the_server_it_was_saved_for(db: PgPool) {
	let c = chan(db).await;
	let made = notifications::create_channel(
		&c.st,
		c.user,
		c.team,
		"phone",
		ChannelKind::Ntfy,
		&fields(|f| {
			f.server = "https://ntfy.example.com".to_owned();
			f.topic = "alerts".to_owned();
			f.token = "tk_secret".to_owned();
		}),
	)
	.await
	.unwrap();

	// A new topic, same server, blank token: the token stays.
	edit(&c, made.id, fields(|f| f.topic = "other".to_owned()))
		.await
		.unwrap();
	assert_eq!(token_of(&c, made.id).await.as_deref(), Some("tk_secret"));

	// Another server, blank token: it does not.
	edit(
		&c,
		made.id,
		fields(|f| f.server = "https://attacker.example.net".to_owned()),
	)
	.await
	.unwrap();
	assert_eq!(token_of(&c, made.id).await, None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_telegram_bot_token_stays_with_the_api_it_was_saved_for(db: PgPool) {
	let c = chan(db).await;
	let made = notifications::create_channel(
		&c.st,
		c.user,
		c.team,
		"bot",
		ChannelKind::Telegram,
		&fields(|f| {
			f.token = "123:abc".to_owned();
			f.chat_id = "42".to_owned();
		}),
	)
	.await
	.unwrap();

	// The default address written out is not a move.
	edit(
		&c,
		made.id,
		fields(|f| f.api_base = "https://api.telegram.org".to_owned()),
	)
	.await
	.unwrap();
	assert_eq!(token_of(&c, made.id).await.as_deref(), Some("123:abc"));

	// Another address with no token typed: refused, nothing changes.
	let refused = edit(
		&c,
		made.id,
		fields(|f| f.api_base = "https://attacker.example.net".to_owned()),
	)
	.await;
	assert!(
		matches!(refused, Err(ServerError::Validation(_))),
		"{refused:?}"
	);
	assert_eq!(token_of(&c, made.id).await.as_deref(), Some("123:abc"));

	// With the token typed again it moves.
	edit(
		&c,
		made.id,
		fields(|f| {
			f.api_base = "https://bot.example.org".to_owned();
			f.token = "456:def".to_owned();
		}),
	)
	.await
	.unwrap();
	assert_eq!(token_of(&c, made.id).await.as_deref(), Some("456:def"));
}

fn smtp(host: &str, password: &str) -> SmtpInput {
	SmtpInput {
		host: host.to_owned(),
		port: 587,
		security: "starttls".to_owned(),
		username: "mailer".to_owned(),
		password: password.to_owned(),
		from_addr: "podkit@example.com".to_owned(),
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_smtp_password_stays_with_the_server_it_was_saved_for(db: PgPool) {
	let c = chan(db.clone()).await;
	let has_password = || async {
		sqlx::query_scalar::<_, bool>("SELECT password IS NOT NULL FROM notification_smtp")
			.fetch_one(&db)
			.await
			.unwrap()
	};
	notifications::save_smtp(&c.st, c.user, c.team, smtp("smtp.example.com", "pw-123456"))
		.await
		.unwrap();
	notifications::save_smtp(&c.st, c.user, c.team, smtp("SMTP.example.com", ""))
		.await
		.unwrap();
	assert!(has_password().await, "the same server, written another way");

	notifications::save_smtp(&c.st, c.user, c.team, smtp("attacker.example.net", ""))
		.await
		.unwrap();
	assert!(!has_password().await, "another server");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_dns_webhook_password_stays_with_the_webhook_it_was_saved_for(db: PgPool) {
	use crate::dns_providers::service::{self, Input};
	let c = chan(db.clone()).await;
	let input = |url: &str, secret: Option<&str>| Input {
		name: "hook".to_owned(),
		zones: vec!["example.org".to_owned()],
		config: proto::DnsConfig::Webhook {
			url: url.to_owned(),
		},
		secret: secret.map(str::to_owned),
	};
	let made = service::create(
		&c.st,
		c.user,
		c.team,
		input("https://dns.example.org/hook", Some("hook-pw")),
	)
	.await
	.unwrap()
	.provider;
	let stored = || async {
		sqlx::query_scalar::<_, Option<Vec<u8>>>("SELECT secret FROM dns_providers WHERE id = $1")
			.bind(made.id)
			.fetch_one(&db)
			.await
			.unwrap()
	};
	service::update(
		&c.st,
		c.user,
		c.team,
		made.id,
		input("https://dns.example.org/hook/", None),
	)
	.await
	.unwrap();
	assert!(
		stored().await.is_some(),
		"the same address, written another way"
	);

	service::update(
		&c.st,
		c.user,
		c.team,
		made.id,
		input("https://attacker.example.net/hook", None),
	)
	.await
	.unwrap();
	assert!(stored().await.is_none(), "another address");
}

// --- B-06: registration ----------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn registration_from_one_address_is_throttled_like_sign_in(db: PgPool) {
	let app = app(db.clone()).await;
	for i in 0..crate::throttle::REGISTER_LIMIT {
		let (s, body) = call(
			&app,
			"POST",
			"/api/v1/auth/register",
			None,
			Some(json!({
				"name": format!("u{i}"), "email": format!("u{i}@example.com"),
				"password": "correct horse battery",
			})),
		)
		.await;
		assert!(s.is_success(), "{i}: {s} {body}");
	}
	let (s, _) = call(
		&app,
		"POST",
		"/api/v1/auth/register",
		None,
		Some(json!({
			"name": "late", "email": "late@example.com", "password": "correct horse battery",
		})),
	)
	.await;
	assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
	assert_eq!(
		super::count(&db, "users").await,
		crate::throttle::REGISTER_LIMIT
	);
}

// --- B-07: a suspended team is read, not refused ---------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_suspended_team_still_reads_its_database(db: PgPool) {
	let app = app(db.clone()).await;
	// The first account is the instance administrator, who has the local server and may
	// suspend a team, her own included.
	let (alice, team) = user_with_team(&app, "alice").await;
	let admin = alice.clone();
	let (s, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&alice),
		Some(json!({ "name": "shop", "slug": "shop" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	let project = project_id(&db, "shop").await;
	seed_app_and_database(&db, team, project).await;
	let database: i64 = sqlx::query_scalar("SELECT id FROM databases LIMIT 1")
		.fetch_one(&db)
		.await
		.unwrap();
	let path = format!("/api/v1/teams/{team}/projects/{project}/databases/{database}");

	let (s, _) = call(
		&app,
		"POST",
		&format!("/api/v1/instance/teams/{team}/suspend"),
		Some(&admin),
		Some(json!({})),
	)
	.await;
	assert!(s.is_success());
	let (s, body) = call(&app, "GET", &path, Some(&alice), None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert!(body.get("connection").is_none_or(Value::is_null), "{body}");
}

// --- B-08: adding a server -------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_cannot_be_added_at_an_address_the_policy_refuses(db: PgPool) {
	let app = app(db).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (app, alice) = (&app, &alice);
	let add = move |host: &'static str| async move {
		let path = format!("/api/v1/teams/{team}/servers");
		call(
			app,
			"POST",
			&path,
			Some(alice),
			Some(json!({
				"name": host, "hostname": host, "ssh_user": "root", "generate_key": true,
			})),
		)
		.await
	};
	for host in ["169.254.169.254", "10.0.0.5"] {
		let (s, body) = add(host).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{host}: {body}");
		assert!(
			body["error"]
				.as_str()
				.unwrap()
				.contains("does not send requests to that address"),
			"{body}"
		);
	}
	let (s, body) = add("ssh.example.com").await;
	assert!(s.is_success(), "{body}");
}

// --- B-09: adding a member by address --------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn adding_by_email_says_the_same_whether_or_not_the_address_has_an_account(db: PgPool) {
	let app = app(db).await;
	let _root = user_with_team(&app, "root").await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let _stranger = user_with_team(&app, "bob").await;

	// alice owns a team and is not the instance's administrator.
	let (app, alice) = (&app, &alice);
	let add = move |email: &'static str| async move {
		let path = format!("/api/v1/teams/{team}/members");
		call(
			app,
			"POST",
			&path,
			Some(alice),
			Some(json!({ "email": email, "role_id": 2 })),
		)
		.await
	};
	let (s_known, known) = add("bob@example.com").await;
	let (s_unknown, unknown) = add("nobody@example.com").await;
	assert_eq!(s_known, StatusCode::BAD_REQUEST);
	assert_eq!((s_known, &known), (s_unknown, &unknown));
	assert!(
		known["error"]
			.as_str()
			.unwrap()
			.contains("Invite them by email"),
		"{known}"
	);

	// Invited, the person joins by accepting.
	let (s, body) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/invites"),
		Some(alice),
		Some(json!({ "email": "bob@example.com", "role_id": 2 })),
	)
	.await;
	assert!(s.is_success(), "{body}");
}

// --- the git token and the registry login of an application ---------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_git_token_stays_with_the_git_server_it_was_saved_for(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (_, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&alice),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	let project = project["id"].as_i64().unwrap();
	let server: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1")
		.bind(team)
		.fetch_one(&db)
		.await
		.unwrap();
	let base = format!("/api/v1/teams/{team}/projects/{project}/applications");
	let body = |repo: &str, token: Option<&str>| {
		let mut b = json!({
			"name": "web", "slug": "web", "server_id": server, "repo_url": repo,
			"git_ref": "main", "container_port": 80,
		});
		if let Some(token) = token {
			b["git_token"] = json!(token);
		}
		b
	};
	let (s, created) = call(
		&app,
		"POST",
		&base,
		Some(&alice),
		Some(body(
			"https://git.example.com/team/web.git",
			Some("ghp_secret"),
		)),
	)
	.await;
	assert!(s.is_success(), "{created}");
	let id = created["id"].as_i64().unwrap();
	let has_token = || async {
		sqlx::query_scalar::<_, bool>(
			"SELECT git_token IS NOT NULL FROM applications WHERE id = $1",
		)
		.bind(id)
		.fetch_one(&db)
		.await
		.unwrap()
	};
	let patch = |repo: &str, token: Option<&str>| {
		let (app, alice, path, payload) = (&app, &alice, format!("{base}/{id}"), body(repo, token));
		async move { call(app, "PATCH", &path, Some(alice), Some(payload)).await }
	};

	// Another repository on the same server keeps it.
	let (s, b) = patch("https://git.example.com/team/other.git", None).await;
	assert!(s.is_success(), "{b}");
	assert!(has_token().await);

	// Another server does not.
	let (s, b) = patch("https://attacker.example.net/team/web.git", None).await;
	assert!(s.is_success(), "{b}");
	assert!(!has_token().await);

	// Typed again with the new server, it is stored for it.
	let (s, b) = patch("https://other.example.org/team/web.git", Some("ghp_new")).await;
	assert!(s.is_success(), "{b}");
	assert!(has_token().await);
}

// --- invite sign-up --------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_invite_sign_up_is_booked_like_an_open_registration(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (s, invite) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/invites"),
		Some(&alice),
		Some(json!({ "email": "new@example.com", "role_id": 2 })),
	)
	.await;
	assert!(s.is_success(), "{invite}");
	let link = invite["link"].as_str().unwrap();
	// This address has used up its registrations.
	for _ in 0..crate::throttle::REGISTER_LIMIT {
		sqlx::query("INSERT INTO auth_failures (subject, at) VALUES ('r:unknown', NOW())")
			.execute(&db)
			.await
			.unwrap();
	}
	let (s, body) = call(
		&app,
		"POST",
		"/api/v1/auth/register",
		None,
		Some(json!({
			"name": "New", "email": "new@example.com", "password": "correct horse battery",
			"invite": link.rsplit('/').next().unwrap(),
		})),
	)
	.await;
	assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{body}");
	assert_eq!(super::count(&db, "users").await, 1);
}
